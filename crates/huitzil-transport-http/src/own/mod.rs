// SPDX-License-Identifier: MPL-2.0
//! Shared range storage and cursor tracking for HTTP-D62 and HTTP-D64.
use crate::HttpErrorKind;
use pauses::Guess;
use plan::*;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
mod announced;
#[cfg(any(feature = "http2", feature = "fuzzing"))]
mod backlog;
mod burst;
mod cells;
mod memory;
#[cfg(any(feature = "http2", feature = "fuzzing"))]
mod multiplex;
#[cfg(feature = "http2")]
mod streams;
#[cfg(feature = "http2")]
pub(crate) use connection::{PartDial, dial_part};
#[cfg(feature = "http2")]
pub(crate) use streams::Session;
#[cfg(feature = "http2")]
pub(crate) type Sessions = crate::idle::Store<Origin, streams::Link>;
mod pauses;
mod plan;
#[cfg(all(test, feature = "tls"))]
mod record_tests;
#[cfg(test)]
mod sim;
mod speed;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Default)]
struct Profile {
    #[cfg(feature = "http2")]
    h2: Option<bool>,
    solo: bool,
    rate: f64,
    think: Duration,
    /// How much longer than a round trip the first answer took. A server may open the file then.
    first: Duration,
    /// Every request costs much time there.
    slow: bool,
    /// Connections are left from the last film.
    kept: bool,
    /// The demuxer of the last film said where it goes on (HTTP-D68).
    guided: bool,
    /// An MP4 plays from the middle (HTTP-D101).
    middle: bool,
    /// The film plays from the middle and has its index at the end (HTTP-D100).
    at_end: bool,
    #[cfg(test)]
    fixed: Fixed,
}
/// What must not depend on how busy the machine is that runs the tests.
#[cfg(test)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Fixed {
    /// The server never counts as slow.
    pub prompt: bool,
    /// A skip takes another connection than the film, if there is one.
    pub reserve: bool,
}

impl Profile {
    /// How much the first requests ask for at the start and at the end of the file. A film that is
    /// resumed goes on at another place, and on a new connection that has to wait behind everything
    /// asked before. So a server that is known to answer at once is asked for little there. Without a
    /// demuxer that says where the index is, more of the end is the better guess. An MP4 may first need
    /// a large index from its start (HTTP-D101).
    fn opening(self) -> (u64, u64) {
        if self.prompt() {
            return (CELL, CELL);
        }
        let first = self.beginning();
        let last = (first / 2).min(4 * CELL).next_multiple_of(CELL);
        (if self.at_end { CELL } else { first }, last)
    }
    /// Whether the demuxer may say where it goes on before more of the start is asked for.
    fn waits(self) -> bool {
        self.prompt() || self.at_end
    }
    fn prompt(self) -> bool {
        self.rate > 0. && !self.slow && !self.kept && self.guided && !self.middle
    }
    /// How much may be under way before the reader knows how fast the line is.
    fn beginning(self) -> u64 {
        if self.rate == 0. {
            return 10 * CELL;
        }
        let bytes = (self.rate * (0.1 + self.think.as_secs_f64())) as u64;
        bytes.clamp(2 * CELL, 16 * CELL).next_multiple_of(CELL)
    }
}
impl State {
    fn new(size: u64, ahead: u64, profile: Profile, connect: Duration, now: Instant) -> Self {
        let mut state = Self {
            size,
            ahead,
            history: memory::HISTORY,
            shortage: Default::default(),
            cells: Default::default(),
            spare: Vec::new(),
            evict: Vec::new(),
            runs: vec![],
            lines: (0..BASE).map(|_| Line::default()).collect(),
            demand: None,
            target: None,
            announced: Default::default(),
            extra: None,
            solo: profile.solo,
            first: Duration::ZERO,
            #[cfg(test)]
            fixed: profile.fixed,
            clock: 0,
            speed: speed::Speed::new(connect, profile.think, now),
            burst: Default::default(),
            last: now,
            wake: None,
            carried: 0,
            read: 0,
            told: 0,
            waited: false,
            moved: false,
            jumped: None,
            thinks: Default::default(),
            guess: None,
            given_up: (0, 0),
            early: 0,
            closed: false,
            error: None,
        };
        state.cursor(0);
        if profile.prompt() {
            state.speed.beginning = profile.beginning();
        }
        if !profile.think.is_zero() {
            state.thinks.push_back(profile.think);
        }
        state
    }
    fn queue(&mut self, i: usize, mut a: Asked) {
        a.before = self.carried;
        if a.index.is_some() {
            self.announced.sent(&a);
        } else if !a.spare && !a.extra {
            self.reserve(
                if a.suffix {
                    a.start.next_multiple_of(CELL)
                } else {
                    a.start
                },
                a.end,
            );
        }
        self.lines[i].flying += a.end - a.start;
        self.lines[i].asked.push_back(a);
    }
}

mod answer;
mod connection;
pub(crate) use connection::direct;
#[cfg(feature = "http3")]
pub(crate) use connection::quic_config;
mod extra;
mod receive;
mod request;
use crate::{
    HttpClient, HttpConfig, PlaysFrom, Validator,
    http::{CancelInner, StatsInner},
    retry::RetryWindow,
};
use answer::{Head, Reader};
use connection::{Conn, Input, Target};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    atomic::{AtomicUsize, Ordering::Relaxed},
    mpsc,
};

const DRAIN_TIME: Duration = Duration::from_secs(1);
const DRAIN_BYTES: u64 = 4 << 20;
pub(crate) type Idle = crate::idle::Store<Origin, Conn>;
type Origin = (bool, String, u16);
#[derive(Default)]
pub(crate) struct History(Mutex<VecDeque<(Origin, Profile)>>);
impl History {
    fn get(&self, key: &Origin) -> Profile {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, p)| *p)
            .unwrap_or_default()
    }
    fn put(&self, key: Origin, mut p: Profile) {
        let mut list = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = list.iter().position(|(k, _)| k == &key)
            && let Some((_, old)) = list.remove(i)
        {
            #[cfg(feature = "http2")]
            {
                p.h2 = p.h2.or(old.h2);
            }
            p.solo |= old.solo;
            #[cfg(test)]
            {
                p.fixed = old.fixed;
            }
            if p.rate == 0. {
                (p.rate, p.slow) = (old.rate, old.slow);
                p.guided |= old.guided;
            }
            // The next file may not be at hand as quickly as this one.
            p.first = p.first.max(old.first / 2);
        }
        list.push_front((key, p));
        list.truncate(64);
    }
    /// Whether the server speaks HTTP/2 over TCP, if that is known.
    #[cfg(feature = "http2")]
    pub(crate) fn http2(&self, host: &str, port: u16) -> Option<bool> {
        self.get(&(true, host.to_owned(), port)).h2
    }
    #[cfg(feature = "http2")]
    pub(crate) fn spoke_http2(&self, host: &str, port: u16, h2: bool) {
        let key = (true, host.to_owned(), port);
        let mut p = self.get(&key);
        p.h2 = Some(h2);
        self.put(key, p);
    }
    /// A fast server that has been used before.
    #[cfg(test)]
    pub(crate) fn known(&self, key: Origin, slow: bool) {
        let rate = 1e9;
        self.put(
            key,
            Profile {
                rate,
                slow,
                guided: true,
                ..Default::default()
            },
        );
    }
    /// The server's own time for the first answer.
    #[cfg(all(test, feature = "http2"))]
    pub(crate) fn first(&self, key: &Origin) -> Duration {
        self.get(key).first
    }
    #[cfg(all(test, feature = "http2"))]
    pub(crate) fn fix(&self, key: Origin, fixed: Fixed) {
        self.put(
            key,
            Profile {
                fixed,
                ..Default::default()
            },
        );
    }
}
enum Failure {
    Lost,
    Timeout,
    Malformed,
    Status(u16, Option<Duration>),
    Fatal(HttpErrorKind),
}
impl From<HttpErrorKind> for Failure {
    fn from(e: HttpErrorKind) -> Self {
        Self::Fatal(e)
    }
}

struct File {
    target: Target,
    client: HttpClient,
    cfg: HttpConfig,
    cancel: Arc<CancelInner>,
    stats: Arc<StatsInner>,
}
pub(crate) struct Pipe {
    file: Arc<File>,
    validator: Validator,
    state: Mutex<State>,
    /// Reads sleep here until their bytes have come.
    came: Condvar,
    /// The planner of HTTP/1.1 sleeps here until there may be something to ask for.
    work: Condvar,
    #[cfg(feature = "http2")]
    dispatcher: std::sync::OnceLock<std::thread::Thread>,
    #[cfg(feature = "http2")]
    kept: Mutex<[Option<streams::Link>; 2]>,
    sockets: [Mutex<Option<Arc<Conn>>>; speed::LINKS],
    parked: Parked,
}
/// Connections that rest, and the reads that wait. Most of what arrives changes nothing for them.
#[derive(Default)]
struct Parked {
    readers: Mutex<[Option<Reader>; speed::LINKS]>,
    /// The thread of a connection sleeps here until there is something to ask or to give up.
    lines: Condvar,
    reads: AtomicUsize,
}
pub(crate) enum Open {
    Ranged(Handle, u64),
    Progressive(Box<ureq::http::Response<ureq::Body>>),
    Fallback,
}
type Dial = Result<Arc<Conn>, Failure>;
/// A connection and what was already asked on it.
type Early = (Arc<Conn>, Option<Asked>);

pub(crate) fn open(
    client: HttpClient,
    cfg: HttpConfig,
    cancel: Arc<CancelInner>,
    stats: Arc<StatsInner>,
) -> Result<Open, HttpErrorKind> {
    let Some(target) = cfg.url.parse().ok().and_then(Target::new) else {
        return Ok(Open::Fallback);
    };
    let file = Arc::new(File {
        target,
        client,
        cfg,
        cancel,
        stats,
    });
    let mut profile = file.client.history.get(&file.key());
    profile.middle = file.cfg.plays_from == PlaysFrom::Middle;
    #[cfg(feature = "http2")]
    if file.target.tls && file.cfg.http2 {
        // It may have HTTP/3 and still speak only HTTP/1.1 over TCP.
        if profile.h2 != Some(false) || file.over_quic() {
            return streams::open(file, profile);
        }
    }
    classic(file, profile)
}
fn classic(file: Arc<File>, mut profile: Profile) -> Result<Open, HttpErrorKind> {
    // Reserve the first slots for idle connections. New dials race for the rest.
    let (tx, rx) = mpsc::channel();
    let (tx_end, rx_end) = mpsc::channel();
    let (tx_spare, rx_spare) = mpsc::channel();
    let mut available = std::iter::from_fn(|| file.take()).fuse();
    let stored: [_; 3] = std::array::from_fn(|_| available.next());
    profile.kept = stored.iter().any(Option::is_some);
    // The fastest comes first. New ones are all alike, and there a large answer at the start makes one
    // faster for the film (HTTP-D100).
    profile.at_end = profile.kept
        && file.cfg.plays_from == PlaysFrom::MiddleIndexAtEnd
        && file.cfg.warm_open_connection;
    let uses = if profile.at_end { [1, 0, 2] } else { [0, 1, 2] };
    let (_, tail) = profile.opening();
    let ready = Arc::new(AtomicUsize::new(stored.iter().flatten().count()));
    for (i, socket) in stored.into_iter().enumerate() {
        let (tx, end, spare) = (tx.clone(), tx_end.clone(), tx_spare.clone());
        let (file, ready) = (file.clone(), ready.clone());
        spawn(move || match socket.map_or_else(|| file.fresh(), Ok) {
            Ok(c) => match uses[if c.reused {
                i
            } else {
                ready.fetch_add(1, Relaxed)
            }] {
                0 => drop(tx.send(Ok(c))),
                1 => drop(end.send(file.ask_early(c, Asked::end(tail)))),
                _ => {
                    // The difference to the first answer says something, see `Speed::warmed`.
                    std::thread::sleep(c.rtt);
                    drop(spare.send(file.ask_early(c, Asked::spare())))
                }
            },
            Err(e) => drop(tx.send(Err(e))),
        })?;
    }
    drop((tx, tx_end, tx_spare));
    let mut initial = Err(Failure::Lost);
    while let Ok(dial) = rx.recv() {
        initial = dial;
        if initial.is_ok() {
            break;
        }
    }
    opening(file, profile, initial, [rx_end, rx_spare])
}
fn opening(
    file: Arc<File>,
    profile: Profile,
    initial: Dial,
    early: [mpsc::Receiver<Early>; 2],
) -> Result<Open, HttpErrorKind> {
    let (first, tail) = profile.opening();
    let mut ask = Asked::new(0, first);
    let (reader, head) = match file.first(initial, &mut ask, &early[0]) {
        Ok(pair) => pair,
        Err(Failure::Malformed) => return Ok(Open::Fallback),
        Err(Failure::Fatal(e)) => return Err(e),
        Err(_) => return Err(HttpErrorKind::RetryExhausted { last_status: None }),
    };
    #[cfg(feature = "http2")]
    file.heard(&head.headers);
    if head.code == 200
        && let Some(n) = head.length
    {
        use std::io::Read;
        let mut resp = ureq::http::Response::new(ureq::Body::builder().reader(reader.take(n)));
        *resp.headers_mut() = head.headers;
        return Ok(Open::Progressive(Box::new(resp)));
    }
    let Some((0, end, size)) = head.range().filter(|_| head.code == 206) else {
        return Ok(Open::Fallback);
    };
    if end != first.min(size) {
        return Ok(Open::Fallback);
    }
    ask.end = end;
    let validator = Validator::from_headers(&head.headers);
    let ahead = file.cancel.capacity(file.cfg.stream_buffer as usize) as u64;
    let connect = reader.get_ref().conn.rtt;
    let mut state = State::new(size, ahead, profile, connect, ask.sent);
    state.keep(file.cfg.history_bytes);
    state.queue(0, ask);
    // The thread that reads the rest may start late, and this connection is not silent.
    state.answered(0, &ask, head.first_byte);
    if profile.waits() {
        state.opened(head.first_byte);
    }
    state.first = (head.first_byte.saturating_duration_since(ask.sent)).saturating_sub(connect);
    let pipe = Arc::new(Pipe {
        file,
        validator,
        state: Mutex::new(state),
        came: Condvar::new(),
        work: Condvar::new(),
        #[cfg(feature = "http2")]
        dispatcher: Default::default(),
        #[cfg(feature = "http2")]
        kept: Default::default(),
        sockets: Default::default(),
        parked: Default::default(),
    });
    let result = pipe.start(reader, head, early, tail);
    if let Err(e) = result {
        pipe.shutdown(false);
        return Err(e);
    }
    Ok(Open::Ranged(Handle(pipe), size))
}
fn spawn(f: impl FnOnce() + Send + 'static) -> Result<(), HttpErrorKind> {
    std::thread::Builder::new()
        .name("hz-http-range".into())
        .spawn(f)
        .map(|_| ())
        .map_err(|_| HttpErrorKind::InvalidInput)
}
impl Pipe {
    /// Whether the film began with the planner of HTTP/2 and HTTP/3. One that goes on over HTTP/1.1
    /// only wakes its own planner more often than it has to.
    fn streams(&self) -> bool {
        #[cfg(feature = "http2")]
        return self.dispatcher.get().is_some();
        #[cfg(not(feature = "http2"))]
        false
    }
    /// Tells the planner. Reads sleep on: most of what it has to know changes nothing for them.
    fn notify(&self) {
        #[cfg(feature = "http2")]
        if let Some(t) = self.dispatcher.get() {
            t.unpark();
        }
        self.work.notify_all();
    }
    /// The planner and the reads.
    fn notify_both(&self) {
        self.notify();
        self.came.notify_all();
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Also the connections that rest.
    fn notify_all(&self) {
        self.notify_both();
        self.parked.lines.notify_all();
    }
    fn wait_line<'a>(&self, s: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        (self.parked.lines.wait(s)).unwrap_or_else(|e| e.into_inner())
    }
    fn socket(&self, i: usize) -> MutexGuard<'_, Option<Arc<Conn>>> {
        self.sockets[i].lock().unwrap_or_else(|e| e.into_inner())
    }
    fn stop(&self, i: usize) {
        if let Some(c) = self.socket(i).take() {
            c.stop();
        }
    }
    fn parked(&self) -> MutexGuard<'_, [Option<Reader>; speed::LINKS]> {
        self.parked
            .readers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    fn recycle(&self, reader: Option<Reader>, bytes: u64) {
        if let Some(r) = reader
            && r.buffer().is_empty()
            && let Some(mut c) = r.into_inner().clean()
        {
            c.received += bytes;
            let priority = c.received;
            self.file.client.idle.insert(self.file.key(), c, priority);
        }
    }
    fn remember(&self, s: &State) {
        #[cfg(feature = "http3")]
        if let Some(rate) = s.speed.proven() {
            self.file.reached(rate);
        }
        self.file.client.history.put(
            self.file.key(),
            Profile {
                #[cfg(feature = "http2")]
                h2: None,
                solo: s.solo,
                rate: if s.speed.all.peak() == 0 {
                    0.
                } else {
                    s.flow()
                },
                think: s.think(),
                first: s.first,
                slow: s.slow(),
                kept: false,
                guided: s.announced.guided,
                middle: false,
                at_end: false,
                #[cfg(test)]
                fixed: s.fixed,
            },
        );
    }
    pub fn close(&self) {
        self.shutdown(true)
    }
    fn shutdown(&self, reuse: bool) {
        let mut s = self.lock();
        if s.closed {
            return;
        }
        self.remember(&s);
        s.closed = true;
        #[cfg(feature = "http2")]
        for link in std::mem::take(&mut *self.kept.lock().unwrap()) {
            if let Some(link) = link.filter(|_| reuse) {
                self.keep(link);
            }
        }
        let idle = std::mem::take(&mut *self.parked());
        for (i, line) in s.lines.iter().enumerate() {
            if !reuse || line.flying > DRAIN_BYTES || line.cut {
                self.stop(i);
            } else if idle[i].is_some() {
                self.socket(i).take();
            }
        }
        s.cells = Default::default();
        s.announced = Default::default();
        s.extra = None;
        self.count(&s);
        self.notify_all();
        if !reuse {
            return;
        }
        let bytes: Vec<_> = s.lines.iter().map(|l| l.received).collect();
        drop(s);
        for (reader, n) in idle.into_iter().zip(bytes) {
            self.recycle(reader, n);
        }
    }
    pub fn update_counts(&self) {
        self.count(&self.lock())
    }
    fn count(&self, s: &State) {
        let mut cache = 0;
        let mut buffered = 0;
        for (&k, c) in &s.cells {
            let n = c.data.len() as u64;
            if let Some(pos) = s
                .runs
                .iter()
                .filter(|r| r.active && r.pos / CELL <= k && k < r.front)
                .map(|r| r.pos)
                .min()
            {
                let history = pos.saturating_sub(k * CELL + c.from).min(n);
                buffered += n - history;
                cache += history;
            } else {
                cache += n;
            }
        }
        self.file.stats.cached_bytes.store(cache, Relaxed);
        self.file.stats.buffered_bytes.store(buffered, Relaxed);
    }
    pub fn resize(&self, bytes: u32) {
        let mut s = self.lock();
        s.resize(bytes.clamp(1, 256 << 20).into());
        self.notify();
    }
    pub fn hint(&self, h: huitzil_core::TransportHint) {
        let mut s = self.lock();
        if !s.closed {
            s.hint(h);
            // A read may wait for a page that is no longer announced.
            self.notify_both();
        }
    }
    pub fn resident(&self, offset: u64, len: u64) -> bool {
        let s = self.lock();
        !s.closed && s.error != Some(HttpErrorKind::SourceChanged) && s.resident(offset, len)
    }
    pub fn peek(&self, offset: u64, out: &mut [u8]) -> usize {
        let s = self.lock();
        if s.closed || s.error == Some(HttpErrorKind::SourceChanged) {
            return 0;
        }
        s.peek(offset, out)
    }
    /// One read at a time, which `SharedReader` sees to: only one place is known that a read waits for.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<usize, HttpErrorKind> {
        let mut s = self.lock();
        if offset >= s.size {
            return Ok(0);
        }
        if out.is_empty() {
            return Err(HttpErrorKind::InvalidInput);
        }
        if !s.has_cell(offset) {
            s.announced.prepare_read(offset, out.len() as u64);
        }
        let mut cursor = None;
        let stats = &self.file.stats;
        let mut wait = stats.read_wait();
        let (mut hit, mut told) = (true, false);
        loop {
            if s.closed {
                return Err(HttpErrorKind::Aborted);
            }
            if self.file.cancel.view_interrupted() {
                s.announced.waiting = None;
                s.demand = None;
                self.notify();
                return Err(HttpErrorKind::Interrupted);
            }
            if s.error == Some(HttpErrorKind::SourceChanged) {
                return Err(HttpErrorKind::SourceChanged);
            }
            let n = if cursor.is_none()
                && let Some(n) = s.announced.copy(offset, out)
            {
                n
            } else {
                cursor.get_or_insert_with(|| s.cursor(offset));
                s.copy(offset, out)
            };
            s.announced.waiting = None;
            if n > 0 {
                if hit {
                    stats.cache_hits.fetch_add(1, Relaxed);
                }
                if let Some(i) = cursor {
                    s.consumed(i, offset + n as u64, n as u64);
                }
                // The planner counts in whole cells, so most reads change nothing for it.
                let cells = offset / CELL != (offset + n as u64) / CELL;
                let moved = std::mem::take(&mut s.moved);
                if told || moved || (cells && s.worth_a_look(Instant::now())) {
                    s.told = s.read;
                    self.notify();
                }
                s.waited = !hit;
                s.demand = None;
                return Ok(n);
            }
            if let Some(e) = s.error.take() {
                self.notify_all();
                // HTTP-D106. What failed before this read began is asked for again: the network may be back.
                if !hit {
                    s.demand = None;
                    return Err(e);
                }
            }
            if hit {
                stats.cache_misses.fetch_add(1, Relaxed);
                hit = false;
            }
            wait.start();
            if cursor.is_some() {
                s.target = None;
                s.demand = Some((offset, out.len() as u64));
            } else {
                s.announced.waiting = Some(offset);
            }
            // When each read waits a little for what is on its way, the planner of HTTP/1.1 has
            // nothing to do. The one of HTTP/2 holds back what has come until a read waits.
            let known = s.waited && !s.moved && cursor.is_some() && s.urgent().is_none();
            if self.streams() || !known {
                told = true;
                self.notify();
            }
            self.parked.reads.fetch_add(1, Relaxed);
            s = self
                .came
                .wait_timeout(s, Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            self.parked.reads.fetch_sub(1, Relaxed);
        }
    }
}

// A cancelled opening may drop its result before SharedReader receives it.
pub(crate) struct Handle(Arc<Pipe>);
impl std::ops::Deref for Handle {
    type Target = Pipe;
    fn deref(&self) -> &Pipe {
        &self.0
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        self.shutdown(false);
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) mod fuzz_answer;
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzz_plan;
