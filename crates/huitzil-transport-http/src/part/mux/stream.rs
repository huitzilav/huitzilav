// SPDX-License-Identifier: MPL-2.0
//! One answer on a shared connection, between the thread that receives and the one that reads.
use super::pool::PartSession;
use crate::HttpErrorKind;
use crate::h2::{Sink, StreamError};
use crate::http::{CancelInner, HttpFailure, InterruptInner, StatsInner, Wait};
use crate::part::Resume;
use crate::stream::{Forward, StreamReader};
use bytes::Bytes;
use http::{HeaderMap, Request, StatusCode};
use huitzil_core::IoError;
use std::collections::VecDeque;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Received {
    head: Option<(StatusCode, HeaderMap)>,
    chunks: VecDeque<Bytes>,
    /// The bytes in `chunks`.
    queued: usize,
    /// The driver waits for room.
    full: bool,
    /// Nobody reads it any more.
    left: bool,
    done: Option<Result<(), StreamError>>,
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

struct MuxSink {
    shared: Arc<Shared>,
    limit: Limit,
    stats: Arc<StatsInner>,
    /// Bytes are coming since then, unless there is no room for them.
    since: Instant,
    paused: bool,
    #[cfg(feature = "http3")]
    quic: bool,
}
impl MuxSink {
    /// HTTP-D52. Adds the time in which bytes were coming.
    fn received(&mut self) {
        let now = Instant::now();
        if !self.paused {
            self.stats.body_time(now.duration_since(self.since));
        }
        self.since = now;
    }
}

impl Sink for MuxSink {
    fn head(&mut self, status: StatusCode, headers: HeaderMap, _: Duration) -> bool {
        self.since = Instant::now();
        self.shared.lock().head = Some((status, headers));
        self.shared.changed.notify_all();
        matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT)
    }
    fn room(&mut self) -> bool {
        let mut r = self.shared.lock();
        r.full = !r.left && !self.limit.room(r.queued);
        let full = r.full;
        drop(r);
        if full != self.paused {
            self.received();
            self.paused = full;
        }
        !full
    }
    fn data(&mut self, data: Bytes) -> bool {
        self.received();
        let mut r = self.shared.lock();
        if self.limit.cut() {
            r.done.get_or_insert(Err(StreamError::Lost));
        }
        if r.left || data.is_empty() || r.done.is_some() {
            return !r.left;
        }
        let n = data.len() as u64;
        self.stats.bytes_received.fetch_add(n, Relaxed);
        #[cfg(feature = "http3")]
        if self.quic {
            self.stats.http3_bytes.fetch_add(n, Relaxed);
        }
        self.stats.buffered_bytes.fetch_add(n, Relaxed);
        r.queued += data.len();
        r.chunks.push_back(data);
        drop(r);
        self.shared.changed.notify_all();
        true
    }
    fn end(&mut self, result: Result<(), StreamError>) {
        self.shared.lock().done.get_or_insert(result);
        self.shared.changed.notify_all();
    }
}

/// A request that was sent, and its answer as far as it is here. Dropping it takes it back.
pub(super) struct Stream {
    pub session: Arc<PartSession>,
    id: usize,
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
            shared: shared.clone(),
            limit: limit.clone(),
            stats: stats.clone(),
            since: Instant::now(),
            paused: false,
            #[cfg(feature = "http3")]
            quic: session.quic(),
        };
        // The window has to be there when the answer begins.
        session.answers(1);
        stats.requests.fetch_add(1, Relaxed);
        let Ok(id) = session.request(request, None, Box::new(sink)) else {
            session.answers(-1);
            return None;
        };
        Some(Self {
            session,
            id,
            shared,
            limit,
            interrupter: interrupter.clone(),
            stats: stats.clone(),
        })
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
            self.session.wake();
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
        let done = r.done.is_some();
        drop(r);
        drop(rest);
        if !done {
            self.session.cancel(self.id);
        }
        self.session.answers(-1);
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
                self.stream.session.retire();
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
