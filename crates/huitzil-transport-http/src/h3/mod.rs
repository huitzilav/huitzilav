// SPDX-License-Identifier: MPL-2.0
//! HTTP/3 trial session over `quinn-proto` and `h3`.
mod burst;
mod connect;
mod datagrams;
mod driver;
mod frames;
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzz_answer;
mod nap;
mod quic;
mod stream;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use connect::{Handshaken, connect};

use crate::h2::{Echo, Sink, StreamError};
use crate::http::StatsInner;
use crate::part::Line;
use bytes::Bytes;
use datagrams::{Batch, Datagrams};
use driver::Driver;
use http::Request;
use std::collections::VecDeque;
use std::io;
use std::net::Shutdown;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed},
};
use std::task::{Context, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

/// How much may be under way until the reader knows better.
const START: u32 = 1 << 20;
const MAX_STREAMS: usize = 100;
/// So much may wait for the driver before the system has to keep it.
const BATCHES: usize = 16;
/// A read that waits for so long looks whether the session is still wanted.
const CHECK: Duration = Duration::from_millis(if cfg!(unix) { 10_000 } else { 250 });

struct Unpark(thread::Thread);
impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark()
    }
}

struct Pending {
    id: usize,
    request: Request<()>,
    body: Option<Bytes>,
    sink: Box<dyn Sink>,
}

enum Command {
    Send(Box<Pending>),
    Cancel(usize),
    Idle(Instant),
    /// The datagrams count for this film from now on.
    Count(Arc<StatsInner>),
}

#[derive(Default)]
struct Meter {
    received: Arc<AtomicU64>,
    silence: AtomicU64,
    gap: AtomicU64,
}

#[derive(Default)]
struct Ping {
    wanted: bool,
    echo: Option<Echo>,
    answered: Option<Answered>,
}

/// The last ping that the server has answered.
#[derive(Clone, Copy)]
pub(crate) struct Answered {
    pub sent: Instant,
    pub at: Instant,
    /// What had been received by then.
    pub received: u64,
}

struct Shared {
    commands: Mutex<Option<VecDeque<Command>>>,
    /// Takes requests.
    usable: AtomicBool,
    /// Nobody wants it any more.
    closed: AtomicBool,
    /// The reader waits for the first bytes of an answer.
    eager: AtomicBool,
    last: Mutex<Instant>,
    meter: Meter,
    window: AtomicU32,
    /// It allows no more than the line needs (HTTP-D123).
    follows: AtomicBool,
    line: Arc<Line>,
    ping: Mutex<Ping>,
}
impl Shared {
    fn new() -> Self {
        Self {
            commands: Mutex::new(Some(VecDeque::new())),
            usable: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            eager: AtomicBool::new(true),
            last: Mutex::new(Instant::now()),
            meter: Default::default(),
            window: AtomicU32::new(START),
            follows: AtomicBool::new(false),
            line: Default::default(),
            ping: Default::default(),
        }
    }
}

pub(crate) struct Session {
    shared: Arc<Shared>,
    driver: thread::Thread,
    next: AtomicUsize,
}

impl Session {
    pub fn start(h: Handshaken) -> io::Result<Arc<Self>> {
        let shared = Arc::new(Shared::new());
        let state = shared.clone();
        let rtt = h.rtt;
        let h = h.into_parts();
        let udp = h.udp.clone();
        udp.set_read_timeout(Some(CHECK))?;
        let input = Datagrams::new(udp.clone(), rtt)?;
        let driver = thread::Builder::new().name("hz-h3".into()).spawn(move || {
            let (tx, batches) = mpsc::sync_channel(BATCHES);
            let (owner, driver) = (state.clone(), thread::current());
            let reader = thread::Builder::new()
                .name("hz-h3-read".into())
                .spawn(move || {
                    read(input, &owner, tx, &driver);
                    driver.unpark();
                });
            let waker = Waker::from(Arc::new(Unpark(thread::current())));
            if reader.is_ok() {
                Driver::new(&state, h, batches).run(&mut Context::from_waker(&waker));
            }
            state.usable.store(false, Relaxed);
            // Lets the other thread go.
            state.closed.store(true, Relaxed);
            let _ = socket2::SockRef::from(&*udp).shutdown(Shutdown::Both);
            let rest = state.commands.lock().unwrap().take();
            for cmd in rest.into_iter().flatten() {
                if let Command::Send(mut p) = cmd {
                    p.sink.end(Err(StreamError::Lost));
                }
            }
        })?;
        Ok(Arc::new(Self {
            shared,
            driver: driver.thread().clone(),
            next: AtomicUsize::new(1),
        }))
    }

    fn push(&self, cmd: Command) -> bool {
        let mut lock = self.shared.commands.lock().unwrap();
        let Some(q) = lock.as_mut() else { return false };
        q.push_back(cmd);
        drop(lock);
        self.driver.unpark();
        true
    }

    pub fn request(
        &self,
        request: Request<()>,
        body: Option<Bytes>,
        sink: Box<dyn Sink>,
    ) -> Result<usize, StreamError> {
        let id = self.next.fetch_add(1, Relaxed);
        self.push(Command::Send(Box::new(Pending {
            id,
            request,
            body,
            sink,
        })))
        .then_some(id)
        .ok_or(StreamError::Lost)
    }

    pub fn cancel(&self, id: usize) {
        self.push(Command::Cancel(id));
    }

    pub fn idle(&self, until: Instant) -> bool {
        self.push(Command::Idle(until))
    }

    pub fn count_for(&self, stats: &Arc<StatsInner>) {
        self.push(Command::Count(stats.clone()));
    }

    pub fn window(&self, bytes: u32) {
        if self.shared.window.swap(bytes, Relaxed) != bytes {
            self.driver.unpark();
        }
    }

    pub fn follow(&self) {
        self.shared.follows.store(true, Relaxed);
    }

    pub fn wake(&self) {
        self.driver.unpark();
    }

    pub fn ping(&self) {
        let mut ping = self.shared.ping.lock().unwrap();
        (ping.wanted, ping.echo) = (true, None);
        drop(ping);
        self.driver.unpark();
    }

    pub fn echo(&self) -> Option<Echo> {
        self.shared.ping.lock().unwrap().echo.take()
    }

    pub fn last_ping(&self) -> Option<Answered> {
        self.shared.ping.lock().unwrap().answered
    }

    pub fn watch(&self) {
        self.shared.meter.gap.store(0, Relaxed);
    }

    pub fn pause(&self) -> Duration {
        Duration::from_micros(self.shared.meter.gap.load(Relaxed))
            .max(self.last_activity().elapsed())
    }

    pub fn usable(&self) -> bool {
        self.shared.usable.load(Relaxed)
    }

    pub fn max_streams(&self) -> usize {
        MAX_STREAMS
    }

    pub fn received(&self) -> u64 {
        self.shared.meter.received.load(Relaxed)
    }

    pub fn line(&self) -> Arc<Line> {
        self.shared.line.clone()
    }

    /// The same number, for somebody who looks at it again and again.
    pub fn counter(&self) -> Arc<AtomicU64> {
        self.shared.meter.received.clone()
    }

    pub fn last_activity(&self) -> Instant {
        *self.shared.last.lock().unwrap()
    }

    pub fn close(&self) {
        self.shared.usable.store(false, Relaxed);
        self.shared.closed.store(true, Relaxed);
        self.driver.unpark();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

/// Runs in a thread of its own, so that the system never has to keep much.
fn read(mut input: Datagrams, owner: &Shared, out: SyncSender<Batch>, driver: &thread::Thread) {
    while let Ok(batch) = input.next(owner.eager.load(Relaxed)) {
        if owner.closed.load(Relaxed) {
            return;
        }
        if !batch.datagrams.is_empty() {
            if out.send(batch).is_err() {
                return;
            }
            driver.unpark();
        }
    }
}
