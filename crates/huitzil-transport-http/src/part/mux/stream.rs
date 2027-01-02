// SPDX-License-Identifier: MPL-2.0
//! One answer on a shared connection, between the thread that receives and the one that reads.
use super::pool::PartSession;
use crate::HttpErrorKind;
#[cfg(feature = "http3")]
use crate::alternatives::Witness;
use crate::h2::{Sink, StreamError};
use crate::http::{CancelInner, HttpFailure, InterruptInner, StatsInner, Wait};
use crate::part::{Line, Resume};
use crate::stream::{Forward, StreamReader};
use bytes::{Buf, Bytes};
use http::{HeaderMap, Request, StatusCode};
use huitzil_core::IoError;
use std::collections::VecDeque;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg(feature = "http3")]
mod rest;
#[cfg(feature = "http3")]
pub(super) use rest::Rest;

#[derive(Default)]
struct Received {
    head: Option<(StatusCode, HeaderMap)>,
    chunks: VecDeque<Bytes>,
    /// The bytes in `chunks`.
    queued: usize,
    /// All that have been there.
    came: u64,
    /// The driver waits for room.
    full: bool,
    /// Nobody reads it any more.
    left: bool,
    done: Option<Result<(), StreamError>>,
    /// How long the head took, and what the connection received meanwhile.
    #[cfg(feature = "http3")]
    began: Option<(Duration, u64)>,
    /// The request for the rest, if the first answer is too slow (HTTP-D119).
    second: Option<Sent>,
    /// The rest is coming now, and nobody needs the first answer any more.
    over_tcp: bool,
}

#[derive(Default)]
struct Shared {
    received: Mutex<Received>,
    changed: Condvar,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Received> {
        self.received.lock().unwrap_or_else(|e| e.into_inner())
    }
}
impl Wait for Shared {
    fn wake(&self) {
        drop(self.lock());
        self.changed.notify_all();
    }
}

/// How much of an answer may wait here (HTTP-D53, HTTP-D108).
#[derive(Clone)]
struct Limit {
    cancel: Arc<CancelInner>,
    /// `stream_buffer`, unless the host changes it meanwhile.
    initial: usize,
    /// What the connection holds itself while there is no room here.
    held: usize,
    #[cfg(any(debug_assertions, feature = "outage"))]
    outage: Option<crate::outage::Request>,
}
impl Limit {
    fn room(&self, queued: usize) -> bool {
        let most = self.cancel.capacity(self.initial);
        queued < most.saturating_sub(self.held).max(1)
    }
    /// HTTP-D57. A simulated outage since the request.
    fn cut(&self) -> bool {
        #[cfg(any(debug_assertions, feature = "outage"))]
        return self.outage.as_ref().is_none_or(|r| r.check().is_err());
        #[cfg(not(any(debug_assertions, feature = "outage")))]
        false
    }
}

/// Tells the part about the line of the connection that brings it.
struct Way {
    line: Arc<Line>,
    stats: Arc<StatsInner>,
}
impl Way {
    fn used(&self) {
        *self.stats.line.lock().unwrap() = Some(self.line.clone());
    }
}
impl Drop for Way {
    fn drop(&mut self) {
        let ours = |line: &mut Arc<Line>| Arc::ptr_eq(line, &self.line);
        self.stats.line.lock().unwrap().take_if(ours);
    }
}

struct MuxSink {
    shared: Arc<Shared>,
    way: Option<Way>,
    limit: Limit,
    stats: Arc<StatsInner>,
    /// Bytes are coming since then, unless there is no room for them.
    since: Instant,
    paused: bool,
    #[cfg(feature = "http3")]
    quic: bool,
    #[cfg(feature = "http3")]
    witness: Option<Witness>,
    /// How the rest could come over TCP.
    #[cfg(feature = "http3")]
    rest: Option<Rest>,
    /// This is the rest.
    #[cfg(feature = "http3")]
    second: Option<Rest>,
    /// So much of it is here already.
    skip: u64,
}
impl MuxSink {
    fn new(shared: &Arc<Shared>, limit: &Limit, stats: &Arc<StatsInner>) -> Self {
        Self {
            shared: shared.clone(),
            way: None,
            limit: limit.clone(),
            stats: stats.clone(),
            since: Instant::now(),
            paused: false,
            #[cfg(feature = "http3")]
            quic: false,
            #[cfg(feature = "http3")]
            witness: None,
            #[cfg(feature = "http3")]
            rest: None,
            #[cfg(feature = "http3")]
            second: None,
            skip: 0,
        }
    }

    /// Whether what comes here is what the reader gets.
    fn counts(&self, r: &Received) -> bool {
        #[cfg(feature = "http3")]
        return r.over_tcp == self.second.is_some();
        #[cfg(not(feature = "http3"))]
        !r.over_tcp
    }

    /// HTTP-D52. Adds the time in which bytes were coming.
    fn received(&mut self) {
        let now = Instant::now();
        if !self.paused {
            self.stats.body_time(now.duration_since(self.since));
        }
        self.since = now;
    }

    /// Asks for the rest over TCP if that is sooner here (HTTP-D119). `came`: all that is here.
    #[cfg(feature = "http3")]
    fn arrived(&mut self, came: u64) {
        let most = self.witness.as_mut().and_then(|w| w.arrived(self.since));
        let late = |rest: &mut Rest| most.is_some_and(|most| rest.left(came) > most);
        if let Some(rest) = self.rest.take_if(late) {
            rest.fetch(came, Self::new(&self.shared, &self.limit, &self.stats));
        }
    }

    #[cfg(feature = "http3")]
    fn runs(&mut self, runs: bool) {
        if let Some(witness) = &mut self.witness {
            witness.runs(runs, self.since);
        }
    }
}

impl Sink for MuxSink {
    fn head(&mut self, status: StatusCode, headers: HeaderMap, _: Duration) -> bool {
        self.since = Instant::now();
        let comes = matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT);
        #[cfg(feature = "http3")]
        if let Some(rest) = &self.second {
            if !rest.fits(status, &headers) {
                return false;
            }
            let Some(skip) = self.shared.lock().takes_over(rest) else {
                return false;
            };
            self.skip = skip;
            self.runs(true);
            return true;
        }
        #[cfg(feature = "http3")]
        {
            let witness = self.witness.as_ref();
            self.shared.lock().began = witness.and_then(|w| w.since_asked(self.since));
            self.rest.take_if(|rest| !rest.starts(status, &headers));
            self.runs(comes);
        }
        self.shared.lock().head = Some((status, headers));
        self.shared.changed.notify_all();
        comes
    }
    fn room(&mut self) -> bool {
        let mut r = self.shared.lock();
        let full = !r.left && self.counts(&r) && !self.limit.room(r.queued);
        if self.counts(&r) {
            r.full = full;
        }
        drop(r);
        if full != self.paused {
            self.received();
            self.paused = full;
            #[cfg(feature = "http3")]
            if let Some(witness) = &mut self.witness {
                witness.room(!full, self.since);
            }
        }
        !full
    }
    fn data(&mut self, mut data: Bytes) -> bool {
        self.received();
        let all = data.len() as u64;
        let known = self.skip.min(all);
        self.skip -= known;
        data.advance(known as usize);
        let n = all - known;
        let mut r = self.shared.lock();
        if !self.counts(&r) {
            return false;
        }
        if self.limit.cut() {
            r.done.get_or_insert(Err(StreamError::Lost));
        }
        if r.left || all == 0 || r.done.is_some() {
            return !r.left;
        }
        self.stats.bytes_received.fetch_add(all, Relaxed);
        if let Some(way) = &self.way {
            way.used();
        }
        #[cfg(feature = "http3")]
        if self.quic {
            self.stats.http3_bytes.fetch_add(n, Relaxed);
        }
        self.stats.buffered_bytes.fetch_add(n, Relaxed);
        r.queued += data.len();
        r.came += n;
        #[cfg(feature = "http3")]
        let came = r.came;
        if n > 0 {
            r.chunks.push_back(data);
        }
        drop(r);
        self.shared.changed.notify_all();
        #[cfg(feature = "http3")]
        self.arrived(came);
        true
    }
    fn end(&mut self, result: Result<(), StreamError>) {
        let mut r = self.shared.lock();
        if self.counts(&r) {
            r.done.get_or_insert(result);
        }
        drop(r);
        self.shared.changed.notify_all();
    }
}

/// A request that is under way. Dropping it takes it back.
struct Sent {
    session: Arc<PartSession>,
    id: usize,
}

impl Sent {
    /// `None` if the connection takes no more requests.
    fn new(session: Arc<PartSession>, request: Request<()>, mut sink: MuxSink) -> Option<Self> {
        // The window has to be there when the answer begins.
        session.answers(1);
        sink.stats.requests.fetch_add(1, Relaxed);
        sink.way = Some(Way {
            line: session.line(),
            stats: sink.stats.clone(),
        });
        let Ok(id) = session.request(request, None, Box::new(sink)) else {
            session.answers(-1);
            return None;
        };
        Some(Self { session, id })
    }
}

impl Drop for Sent {
    fn drop(&mut self) {
        self.session.cancel(self.id);
        self.session.answers(-1);
    }
}

/// A request and its answer as far as it is here.
pub(super) struct Stream {
    sent: Sent,
    shared: Arc<Shared>,
    limit: Limit,
    interrupter: Arc<InterruptInner>,
    stats: Arc<StatsInner>,
}

impl Stream {
    /// `None` if the connection takes no more requests.
    pub fn send(
        session: Arc<PartSession>,
        request: Request<()>,
        cancel: &Arc<CancelInner>,
        interrupter: &Arc<InterruptInner>,
        stream_buffer: usize,
        stats: &Arc<StatsInner>,
        #[cfg(feature = "http3")] (witness, rest): (Option<Witness>, Option<Rest>),
    ) -> Option<Self> {
        let shared = Arc::<Shared>::default();
        let weak = Arc::downgrade(&shared);
        cancel.waits.add(weak.clone());
        interrupter.waits.add(weak);
        let limit = Limit {
            cancel: cancel.clone(),
            initial: stream_buffer,
            held: session.stream_window as usize,
            #[cfg(any(debug_assertions, feature = "outage"))]
            outage: crate::outage::Request::new(cancel),
        };
        let sink = MuxSink {
            #[cfg(feature = "http3")]
            quic: session.quic(),
            #[cfg(feature = "http3")]
            witness,
            #[cfg(feature = "http3")]
            rest,
            ..MuxSink::new(&shared, &limit, stats)
        };
        Some(Self {
            sent: Sent::new(session, request, sink)?,
            shared,
            limit,
            interrupter: interrupter.clone(),
            stats: stats.clone(),
        })
    }

    /// The connection that brings the answer now.
    pub fn session(&self) -> Arc<PartSession> {
        let r = self.shared.lock();
        let second = r.second.as_ref().filter(|_| r.over_tcp);
        second.unwrap_or(&self.sent).session.clone()
    }

    /// Waits until something has come, or until nobody wants it any more (HTTP-D114).
    fn wait(
        &self,
        limit: Duration,
        nothing: impl Fn(&Received) -> bool,
    ) -> MutexGuard<'_, Received> {
        let cancel = &self.limit.cancel;
        let stopped =
            || cancel.is_cancelled() || self.interrupter.is_interrupted() || self.limit.cut();
        // Nothing wakes a wait when an outage begins.
        #[cfg(any(debug_assertions, feature = "outage"))]
        let limit = limit.min(Duration::from_millis(25));
        let r = self.shared.lock();
        let changed = &self.shared.changed;
        let result = changed.wait_timeout_while(r, limit, |r| nothing(r) && !stopped());
        result.unwrap_or_else(|e| e.into_inner()).0
    }

    /// Waits for the head of the answer. The error means that there won't be one.
    pub fn head(&self, limit: Duration) -> Option<Result<(StatusCode, HeaderMap), StreamError>> {
        let mut r = self.wait(limit, |r| r.head.is_none() && r.done.is_none());
        if self.limit.cut() {
            return Some(Err(StreamError::Lost));
        }
        if let Some(head) = r.head.take() {
            return Some(Ok(head));
        }
        r.done
            .map(|end| Err(end.err().unwrap_or(StreamError::Lost)))
    }

    #[cfg(feature = "http3")]
    pub fn began(&self) -> Option<(Duration, u64)> {
        self.shared.lock().began
    }

    /// The next bytes, or how the answer ended. `None` if nothing came.
    fn next(&self, limit: Duration) -> Option<Result<Bytes, Result<(), StreamError>>> {
        let mut r = self.wait(limit, |r| r.chunks.is_empty() && r.done.is_none());
        let Some(chunk) = r.chunks.pop_front() else {
            let cut = self.limit.cut().then_some(Err(StreamError::Lost));
            return r.done.or(cut).map(Err);
        };
        r.queued -= chunk.len();
        self.stats
            .buffered_bytes
            .fetch_sub(chunk.len() as u64, Relaxed);
        let wake = r.full && self.limit.room(r.queued);
        drop(r);
        if wake {
            self.session().wake();
        }
        Some(Ok(chunk))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let mut r = self.shared.lock();
        r.left = true;
        let rest = std::mem::take(&mut r.chunks);
        self.stats
            .buffered_bytes
            .fetch_sub(r.queued as u64, Relaxed);
        r.queued = 0;
        let second = r.second.take();
        drop(r);
        drop((rest, second));
    }
}

pub(crate) struct MuxReader {
    pub(super) stream: Stream,
    /// What the server promised.
    pub(super) size: Option<u64>,
    pub(super) pos: u64,
    pub(super) current: Bytes,
    pub(super) cancel: Arc<CancelInner>,
    pub(super) interrupter: Arc<InterruptInner>,
    /// How long nothing may come.
    pub(super) patience: Duration,
    /// How it goes on after a cut (HTTP-D116).
    pub(super) resume: Option<Box<Resume>>,
    pub(super) cut: bool,
}

impl MuxReader {
    pub fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, IoError> {
        if out.is_empty() {
            return Ok(0);
        }
        self.check()?;
        if offset != self.pos {
            return Err(IoError::Other(format!(
                "non-sequential read at {offset} (expected {})",
                self.pos
            )));
        }
        if self.current.is_empty() && !self.receive()? {
            return Ok(0);
        }
        let n = out.len().min(self.current.len());
        out[..n].copy_from_slice(&self.current.split_to(n));
        self.pos += n as u64;
        Ok(n)
    }

    fn check(&self) -> Result<(), IoError> {
        if self.cancel.is_cancelled() {
            return Err(IoError::Aborted);
        }
        if self.interrupter.is_interrupted() {
            return Err(IoError::Interrupted);
        }
        Ok(())
    }

    /// Waits for the next bytes. False at the end of a complete answer (HTTP-D111), and if only its
    /// end mark got lost.
    fn receive(&mut self) -> Result<bool, IoError> {
        let until = Instant::now() + self.patience;
        let whole = self.size == Some(self.pos);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.stream.next(left) {
                Some(Ok(chunk)) => {
                    self.current = chunk;
                    return Ok(true);
                }
                Some(Err(end)) if whole || (end.is_ok() && self.size.is_none()) => {
                    return Ok(false);
                }
                Some(Err(_)) => return Err(self.lost()),
                None => {}
            }
            self.check()?;
            if Instant::now() >= until {
                self.stream.session().retire();
                return if whole { Ok(false) } else { Err(self.lost()) };
            }
        }
    }

    fn lost(&mut self) -> IoError {
        self.cut = true;
        let failure = HttpFailure::from_kind(HttpErrorKind::StreamLost { at: self.pos });
        match self.resume {
            Some(_) => failure.io,
            None => failure.into_io_and_record(&self.stream.stats),
        }
    }

    /// Asks for the rest of an answer that was cut.
    pub fn go_on(&mut self) -> Option<StreamReader> {
        let mut resume = self.resume.take_if(|_| self.cut)?;
        resume.progress(self.pos);
        let cfg = resume.cfg.clone();
        let from = Forward {
            reader: None,
            at: self.pos,
            size: self.size,
            resume: Some(resume),
        };
        let (stats, cancel) = (self.stream.stats.clone(), self.cancel.clone());
        StreamReader::start_forward(from, &cfg, stats, cancel, self.interrupter.clone()).ok()
    }
}
