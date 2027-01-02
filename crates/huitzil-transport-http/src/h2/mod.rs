// SPDX-License-Identifier: MPL-2.0
//! A single driver owns h2, TLS and all callbacks. Handles only queue commands.
pub(crate) mod pieces;
#[cfg(test)]
pub(crate) mod tests;
mod wire;

use crate::flow::Flow;
use crate::part::Line;
use ::h2::{Reason, RecvStream, SendStream, client};
use bytes::Bytes;
use http::{HeaderMap, Request, StatusCode};
use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed},
};
use std::task::{Context, Poll, Wake, Waker, ready};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) trait Sink: Send {
    /// `silence`: how long nothing at all had arrived before this answer.
    fn head(&mut self, status: StatusCode, headers: HeaderMap, silence: Duration) -> bool;
    /// Whether it takes more now. If not, `Session::wake` tells the driver when it does again, and
    /// until then the server gets no more window back for this answer.
    fn room(&mut self) -> bool {
        true
    }
    fn data(&mut self, data: Bytes) -> bool;
    fn end(&mut self, result: Result<(), StreamError>);
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum StreamError {
    GoAway,
    Refused,
    RequireHttp1,
    Reset,
    Lost,
}
impl From<::h2::Error> for StreamError {
    fn from(e: ::h2::Error) -> Self {
        Self::from(&e)
    }
}
impl From<&::h2::Error> for StreamError {
    fn from(e: &::h2::Error) -> Self {
        match e.reason() {
            Some(Reason::HTTP_1_1_REQUIRED) => Self::RequireHttp1,
            Some(Reason::REFUSED_STREAM) => Self::Refused,
            _ if e.is_go_away() && e.is_remote() => Self::GoAway,
            _ if e.is_reset() => Self::Reset,
            _ => Self::Lost,
        }
    }
}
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
}
struct Shared {
    commands: Mutex<Option<VecDeque<Command>>>,
    usable: AtomicBool,
    closed: AtomicBool,
    limit: AtomicUsize,
    last: Mutex<Instant>,
    meter: Arc<wire::Meter>,
    /// How much the server may have under way, for all answers together.
    window: AtomicU32,
    /// It allows no more than the line needs (HTTP-D123).
    follows: AtomicBool,
    line: Arc<Line>,
    ping: Mutex<Ping>,
}
#[derive(Default)]
struct Ping {
    wanted: bool,
    echo: Option<Echo>,
}
/// The answer to a ping.
#[derive(Clone, Copy)]
pub(crate) struct Echo {
    pub at: Instant,
    pub took: Duration,
}
/// How much may be under way until the reader knows better. What was allowed once cannot be taken
/// back, so this is little more than an opening needs.
pub(crate) const START: u32 = 1 << 20;
/// How much of one answer may be under way for a film, which limits the whole connection instead.
pub(crate) const STREAM_WINDOW: u32 = 16 << 20;
pub(crate) struct Session {
    shared: Arc<Shared>,
    tcp: TcpStream,
    driver: thread::Thread,
    next: AtomicUsize,
}
impl Session {
    pub fn start(
        tcp: TcpStream,
        tls: rustls::ClientConnection,
        rtt: Duration,
        stream_window: u32,
    ) -> std::io::Result<Arc<Self>> {
        let shared = Arc::new(Shared {
            commands: Mutex::new(Some(VecDeque::new())),
            usable: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            limit: AtomicUsize::new(usize::MAX),
            last: Mutex::new(Instant::now()),
            meter: Default::default(),
            window: AtomicU32::new(START),
            follows: AtomicBool::new(false),
            line: Default::default(),
            ping: Default::default(),
        });
        let state = shared.clone();
        let socket = tcp.try_clone()?;
        let driver = thread::Builder::new().name("hz-h2".into()).spawn(move || {
            let waker = Waker::from(Arc::new(Unpark(thread::current())));
            let cx = &mut Context::from_waker(&waker);
            if let Ok(wire) = wire::Wire::new(socket, tls.into(), state.meter.clone(), rtt) {
                state.run(wire, stream_window, rtt, cx);
            }
            state.usable.store(false, Relaxed);
            let rest = state.commands.lock().unwrap().take();
            for cmd in rest.into_iter().flatten() {
                if let Command::Send(mut p) = cmd {
                    p.sink.end(Err(StreamError::Lost))
                }
            }
        })?;
        Ok(Arc::new(Self {
            shared,
            tcp,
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
    /// Asynchronous. Retire the sink's token before calling. A callback may already
    /// be running or waiting for the caller's lock, so a barrier would deadlock.
    pub fn cancel(&self, id: usize) {
        self.push(Command::Cancel(id));
    }
    /// Queue cancellation before the next borrower can submit any work.
    pub fn idle(&self, until: Instant) -> bool {
        // The next film waits for its first bytes.
        self.calm(false);
        self.push(Command::Idle(until))
    }
    /// Nobody needs what comes next soon, so it may gather for longer (HTTP-D90).
    pub fn calm(&self, calm: bool) {
        self.shared.meter.calm.store(calm, Relaxed);
    }
    /// How much the server may have under way. It keeps what it was allowed before.
    pub fn window(&self, bytes: u32) {
        if self.shared.window.swap(bytes, Relaxed) != bytes {
            self.driver.unpark();
        }
    }
    /// From now on, `window` is only the most, and the speed of the line decides.
    pub fn follow(&self) {
        self.shared.follows.store(true, Relaxed);
    }
    /// A sink takes more again.
    pub fn wake(&self) {
        self.driver.unpark();
    }
    /// Measures the round trip without a request. The answer to an earlier ping no longer counts.
    pub fn ping(&self) {
        *self.shared.ping.lock().unwrap() = Ping {
            wanted: true,
            echo: None,
        };
        self.driver.unpark();
    }
    pub fn echo(&self) -> Option<Echo> {
        self.shared.ping.lock().unwrap().echo.take()
    }
    /// From now on, `pause` tells the longest pause in what the connection carries, counted from
    /// the last data before.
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
        self.shared.limit.load(Relaxed)
    }
    /// Bytes that came over this connection.
    pub fn received(&self) -> u64 {
        self.shared.meter.received.load(Relaxed)
    }
    pub fn line(&self) -> Arc<Line> {
        self.shared.line.clone()
    }
    /// The same number, for somebody who looks at it again and again.
    #[cfg(feature = "http3")]
    pub fn counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.shared.meter.received.clone()
    }
    pub fn last_activity(&self) -> Instant {
        *self.shared.last.lock().unwrap()
    }
    pub fn close(&self) {
        self.shared.usable.store(false, Relaxed);
        self.shared.closed.store(true, Relaxed);
        let _ = self.tcp.shutdown(Shutdown::Both);
        self.driver.unpark();
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.close()
    }
}

struct Stream {
    id: usize,
    send: SendStream<Bytes>,
    response: client::ResponseFuture,
    recv: Option<RecvStream>,
    sink: Box<dyn Sink>,
}
impl Stream {
    fn poll(&mut self, cx: &mut Context<'_>, silence: Duration) -> Poll<Result<bool, StreamError>> {
        if self.recv.is_none() {
            let (parts, body) = ready!(Pin::new(&mut self.response).poll(cx))?.into_parts();
            if parts.headers.len() > 128 {
                return Poll::Ready(Err(StreamError::Reset));
            }
            if !self.sink.head(parts.status, parts.headers, silence) {
                return Poll::Ready(Ok(false));
            }
            self.recv = Some(body);
        }
        if let Some(body) = &mut self.recv {
            loop {
                if !self.sink.room() {
                    return Poll::Pending;
                }
                let Some(chunk) = ready!(body.poll_data(cx)) else {
                    break;
                };
                let bytes = chunk?;
                let size = bytes.len();
                let keep = self.sink.data(bytes);
                body.flow_control().release_capacity(size)?;
                if !keep {
                    return Poll::Ready(Ok(false));
                }
            }
            ready!(body.poll_trailers(cx))?;
        }
        Poll::Ready(Ok(true))
    }
    /// Whether its answer waits for its sink, and not for the server.
    fn held(&mut self) -> bool {
        self.recv.is_some() && !self.sink.room()
    }
    /// What has arrived and waits in h2 until its sink has room.
    fn unread(&mut self) -> u32 {
        let body = self.recv.as_mut();
        body.map_or(0, |b| b.flow_control().used_capacity() as u32)
    }
    fn finish(&mut self, outcome: Result<bool, StreamError>) {
        match outcome {
            Ok(false) => self.send.send_reset(Reason::CANCEL),
            other => self.sink.end(other.map(|_| ())),
        }
    }
}
impl Shared {
    fn run(&self, wire: wire::Wire, stream_window: u32, rtt: Duration, cx: &mut Context<'_>) {
        let mut handshake = Box::pin(
            client::Builder::new()
                .enable_push(false)
                .initial_window_size(stream_window)
                .initial_connection_window_size(START)
                // Would follow the small window otherwise.
                .data_frame_budget(16 << 20)
                .max_frame_size(64 << 10)
                .max_header_list_size(64 << 10)
                .handshake::<_, Bytes>(wire),
        );
        let (mut tx, mut conn) = loop {
            match handshake.as_mut().poll(cx) {
                Poll::Ready(Ok(pair)) => break pair,
                Poll::Ready(Err(_)) => return,
                Poll::Pending if self.closed.load(Relaxed) => return,
                Poll::Pending => thread::park(),
            }
        };
        let mut active = Vec::<Stream>::new();
        let mut waiting = VecDeque::new();
        let mut idle = None;
        let mut window = START;
        let mut flow = Flow::new(rtt, Instant::now());
        let mut pings = conn.ping_pong();
        let mut pinged = None;
        let mut done = Poll::Pending;
        loop {
            if pinged.is_none() {
                let wanted = std::mem::take(&mut self.ping.lock().unwrap().wanted);
                if (wanted || flow.asks())
                    && let Some(p) = &mut pings
                    && p.send_ping(::h2::Ping::opaque()).is_ok()
                {
                    let now = Instant::now();
                    flow.asked(now);
                    pinged = Some((now, wanted));
                }
            }
            // What has arrived is still there after the end of the connection.
            if done.is_pending() {
                done = Pin::new(&mut conn).poll(cx);
            }
            self.limit
                .store(conn.max_concurrent_send_streams(), Relaxed);
            let commands = self
                .commands
                .lock()
                .unwrap()
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default();
            for cmd in commands {
                match cmd {
                    Command::Send(p) => {
                        idle = None;
                        waiting.push_back(p);
                    }
                    Command::Idle(until) => {
                        for mut s in active.drain(..) {
                            s.finish(Ok(false));
                        }
                        waiting.clear();
                        idle = Some(until);
                    }
                    Command::Cancel(id) => {
                        waiting.retain(|p| p.id != id);
                        if let Some(i) = active.iter().position(|s| s.id == id) {
                            active.swap_remove(i).finish(Ok(false))
                        }
                    }
                }
            }
            let silence = Duration::from_micros(self.meter.silence.swap(0, Relaxed));
            let mut again = false;
            if let (Some((sent, wanted)), Some(p)) = (pinged, &mut pings)
                && matches!(p.poll_pong(cx), Poll::Ready(Ok(_)))
            {
                pinged = None;
                let at = Instant::now();
                let took = at - sent;
                flow.ping(sent, took);
                let mut ping = self.ping.lock().unwrap();
                if wanted && !ping.wanted {
                    ping.echo = Some(Echo { at, took });
                }
                again = ping.wanted || flow.asks();
            }
            active.retain_mut(|s| match s.poll(cx, silence) {
                Poll::Pending => true,
                Poll::Ready(result) => {
                    s.finish(result);
                    false
                }
            });
            let mut target = self.window.load(Relaxed);
            if self.follows.load(Relaxed) {
                let unread = active.iter_mut().map(Stream::unread).sum();
                let received = self.meter.received.load(Relaxed);
                let now = Instant::now();
                flow.arrived(now, received, unread > 0);
                self.line.set(flow.busy(now));
                // The server may have the rest under way.
                target = target.min(flow.window()).saturating_add(unread);
            }
            if target != window {
                window = target;
                // Wakes this thread again if the server has to hear of it.
                conn.set_target_window_size(window.min(i32::MAX as u32));
            }
            let mut sent = again;
            loop {
                match tx.poll_ready(cx) {
                    Poll::Pending => break,
                    Poll::Ready(Err(e)) => {
                        self.usable.store(false, Relaxed);
                        let error = StreamError::from(e);
                        for mut p in waiting.drain(..) {
                            p.sink.end(Err(error))
                        }
                        break;
                    }
                    Poll::Ready(Ok(())) => {}
                }
                if done.is_ready() || active.len() >= self.limit.load(Relaxed) {
                    break;
                }
                let Some(p) = waiting.pop_front() else { break };
                let Pending {
                    id,
                    request,
                    body,
                    mut sink,
                } = *p;
                match tx.send_request(request, body.is_none()) {
                    Ok((response, mut send)) => {
                        if let Some(body) = body
                            && let Err(e) = send.send_data(body, true)
                        {
                            sink.end(Err(e.into()));
                            continue;
                        }
                        active.push(Stream {
                            id,
                            send,
                            response,
                            recv: None,
                            sink,
                        });
                        sent = true;
                    }
                    Err(e) => sink.end(Err(e.into())),
                }
            }
            let error = match &done {
                Poll::Ready(Err(e)) => Some(StreamError::from(e)),
                Poll::Ready(Ok(())) => Some(StreamError::Lost),
                // Windows doesn't wake the receiving thread when its socket is shut down here (HTTP-D97).
                Poll::Pending => self.closed.load(Relaxed).then_some(StreamError::Lost),
            };
            if let Some(error) = error {
                self.usable.store(false, Relaxed);
                if !self.closed.load(Relaxed) && active.iter_mut().any(Stream::held) {
                    thread::park();
                    continue;
                }
                for mut s in active {
                    s.sink.end(Err(error))
                }
                for mut p in waiting {
                    p.sink.end(Err(error))
                }
                return;
            }
            if !active.is_empty() || sent {
                *self.last.lock().unwrap() = Instant::now()
            }
            if let Some(until) = idle {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return;
                }
                thread::park_timeout(left);
            } else if !sent {
                thread::park()
            }
        }
    }
}
