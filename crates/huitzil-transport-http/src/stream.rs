// SPDX-License-Identifier: MPL-2.0
use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use huitzil_core::IoError;

use crate::http::{
    AuthCoordinator, CancelInner, HttpFailure, InterruptInner, StatsInner, Validator,
    get_with_retry, parse_content_range,
};
use crate::part::Resume;
use crate::{HttpConfig, HttpErrorKind};

// HTTP-D53. Keep allocations small even when a large target is selected.
const PIECE: usize = 64 * 1024;
#[derive(Default)]
struct Pieces {
    data: VecDeque<Vec<u8>>,
    head: usize,
    len: usize,
}
impl Pieces {
    fn len(&self) -> usize {
        self.len
    }
    fn is_empty(&self) -> bool {
        self.len == 0
    }
    fn extend(&mut self, mut bytes: &[u8]) {
        self.len += bytes.len();
        while !bytes.is_empty() {
            if self.data.back().is_none_or(|p| p.len() == PIECE) {
                self.data.push_back(Vec::with_capacity(PIECE));
            }
            if let Some(piece) = self.data.back_mut() {
                let n = bytes.len().min(PIECE - piece.len());
                piece.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
            }
        }
    }
    fn truncate(&mut self, target: usize) {
        if target >= self.len {
            return;
        }
        self.len = target;
        let end = self.head + target;
        self.data.truncate(end.div_ceil(PIECE));
        if let Some(last) = self.data.back_mut() {
            last.truncate((end - 1) % PIECE + 1);
        }
    }

    fn copy_at(&self, offset: usize, out: &mut [u8]) -> usize {
        let start = self.head + offset;
        let mut skip = start % PIECE;
        let mut copied = 0;
        for piece in self.data.range(start / PIECE..) {
            let n = (piece.len() - skip).min(out.len() - copied);
            out[copied..copied + n].copy_from_slice(&piece[skip..skip + n]);
            copied += n;
            skip = 0;
            if copied == out.len() {
                break;
            }
        }
        copied
    }
    fn consume(&mut self, mut n: usize, mut out: Option<&mut [u8]>) {
        self.len -= n;
        while n > 0 {
            let Some(piece) = self.data.front() else {
                break;
            };
            let take = n.min(piece.len() - self.head);
            if let Some(dst) = out {
                dst[..take].copy_from_slice(&piece[self.head..self.head + take]);
                out = Some(&mut dst[take..]);
            }
            self.head += take;
            n -= take;
            if self.head == piece.len() {
                self.data.pop_front();
                self.head = 0;
            }
        }
    }
}
struct StreamState {
    stats: Arc<StatsInner>,
    signal: Option<crate::cache::StreamSignal>,
    /// File offset of `buf[0]`.
    pos: u64,
    /// Bounded read-ahead buffer (`len <= capacity`).
    buf: Pieces,
    history: usize,
    limited: bool,
    parked: bool,
    waiting_ahead: bool,
    eof: bool,
    error: Option<HttpFailure>,
    stop: bool,
}

impl StreamState {
    fn capacity(&self, cancel: &CancelInner, initial: usize) -> usize {
        let target = cancel.capacity(initial);
        if self.limited {
            target.min(4 << 20)
        } else {
            target
        }
    }

    fn clear(&mut self) {
        self.stats
            .buffered_bytes
            .fetch_sub(self.buf.len() as u64, Ordering::Relaxed);
        self.buf = Pieces::default();
    }

    // HTTP-D59. A parked tail can be downloaded again from the new end.
    fn resize(&mut self, target: usize) {
        if self.parked {
            let before = self.buf.len();
            self.buf.truncate(target);
            self.stats
                .buffered_bytes
                .fetch_sub((before - self.buf.len()) as u64, Ordering::Relaxed);
        } else {
            self.trim_history(target);
        }
    }

    // Only bytes before the current cursor can be reclaimed on shrink.
    fn trim_history(&mut self, target: usize) {
        let discard = self.buf.len().saturating_sub(target).min(self.history);
        if discard > 0 {
            self.buf.consume(discard, None);
            self.pos += discard as u64;
            self.history -= discard;
            self.stats
                .buffered_bytes
                .fetch_sub(discard as u64, Ordering::Relaxed);
        }
    }

    fn unread(&self) -> usize {
        self.buf.len().saturating_sub(self.history)
    }
}
pub(crate) struct StreamReader {
    pub(crate) version: Option<Box<Validator>>,
    capacity: usize,
    state: Arc<(Mutex<StreamState>, Condvar)>,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    interrupter: Arc<InterruptInner>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

type LiveStream = (Mutex<StreamState>, Condvar);

/// Close and resize must also reach a stream owned by a blocked read.
#[derive(Default)]
pub(crate) struct StreamControl {
    streams: Mutex<Vec<std::sync::Weak<LiveStream>>>,
    // HTTP-D59. Only producers wait for the prior response to close.
    writer: Mutex<()>,
}

impl StreamControl {
    fn register(&self, state: &Arc<LiveStream>) {
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        streams.retain(|s| s.strong_count() != 0);
        streams.push(Arc::downgrade(state));
    }

    fn each(&self, mut action: impl FnMut(&mut StreamState)) {
        let streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        for state in streams.iter().filter_map(std::sync::Weak::upgrade) {
            let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
            action(&mut st);
            state.1.notify_all();
        }
    }

    pub fn resize(&self, target: usize) {
        self.each(|st| st.resize(target));
    }

    pub fn close(&self) {
        self.each(|st| {
            st.stop = true;
            st.clear();
        });
    }
}

pub(crate) enum Start<'a> {
    Initial,
    Jump { limited: bool },
    Resume(&'a StreamReader),
}

impl StreamReader {
    /// Starts a forward-only (progressive) reader from an already-opened HTTP response (HTTP-D02, HTTP-D03).
    /// `resume` lets it go on after a cut (HTTP-D116).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_progressive_response(
        resp: ureq::http::Response<ureq::Body>,
        expected_size: Option<u64>,
        resume: Option<Box<Resume>>,
        cfg: &HttpConfig,
        stats: Arc<StatsInner>,
        cancel: Arc<CancelInner>,
        interrupter: Arc<InterruptInner>,
    ) -> Result<Self, IoError> {
        let version = cancel
            .shared
            .then(|| Box::new(Validator::from_headers(resp.headers())));
        let from = Forward {
            reader: Some(Box::new(resp.into_body().into_reader())),
            at: 0,
            size: expected_size,
            resume,
        };
        let mut stream = Self::start_forward(from, cfg, stats, cancel, interrupter)?;
        stream.version = version;
        Ok(stream)
    }

    /// Starts a forward-only reader at any point of an answer.
    pub(crate) fn start_forward(
        from: Forward,
        cfg: &HttpConfig,
        stats: Arc<StatsInner>,
        cancel: Arc<CancelInner>,
        interrupter: Arc<InterruptInner>,
    ) -> Result<Self, IoError> {
        let cap = cfg.stream_buffer.max(1) as usize;
        let idle = (cancel.shared && cfg.idle_close_ms > 0)
            .then(|| Duration::from_millis(cfg.idle_close_ms.into()));
        let state = Arc::new((
            Mutex::new(StreamState {
                stats: stats.clone(),
                signal: None,
                pos: from.at,
                buf: Pieces::default(),
                history: 0,
                limited: false,
                parked: false,
                waiting_ahead: false,
                eof: false,
                error: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        if cancel.shared {
            cancel.stream.register(&state);
        }
        let stop_flag = Arc::new(AtomicBool::new(false));
        let w_state = Arc::clone(&state);
        let w_stats = Arc::clone(&stats);
        let w_cancel = Arc::clone(&cancel);
        let w_stop = Arc::clone(&stop_flag);
        let handle = thread::Builder::new()
            .name("hz-http-prog".into())
            .spawn(move || {
                progressive_loop(from, cap, idle, w_state, w_stats, w_cancel, &w_stop);
            })
            .map_err(|e| {
                IoError::Other(format!("failed to spawn progressive reader thread: {e}"))
            })?;
        Ok(Self {
            capacity: cap,
            version: None,
            state,
            stats,
            cancel,
            interrupter,
            stop_flag,
            worker: Some(handle),
        })
    }

    /// Starts a `Sequential` ranged stream at `start_offset` with automatic reconnect on drop
    /// and idle close (HTTP-D09, HTTP-D21, HTTP-D25).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_sequential(
        agent: ureq::Agent,
        cfg: Arc<HttpConfig>,
        start_offset: u64,
        opening: Option<(crate::cache::BodyReader, u64)>,
        total_size: Option<u64>,
        validator: Arc<Validator>,
        auth_coord: Arc<AuthCoordinator>,
        stats: Arc<StatsInner>,
        cancel: Arc<CancelInner>,
        interrupter: Arc<InterruptInner>,
        warm_generation: Option<u64>,
        signal: crate::cache::StreamSignal,
        start: Start<'_>,
    ) -> Result<Self, IoError> {
        let version = None;
        let cap = cfg.stream_buffer.max(1) as usize;
        let state = Arc::new((
            Mutex::new(StreamState {
                stats: stats.clone(),
                signal: Some(signal),
                pos: start_offset,
                buf: Pieces::default(),
                history: 0,
                limited: false,
                parked: false,
                waiting_ahead: false,
                eof: false,
                error: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        if cancel.shared || cfg.auto_sequential {
            cancel.stream.register(&state);
        }
        let resume = matches!(start, Start::Resume(_));
        // Keep the old buffer intact if spawning the replacement fails.
        let mut initial = state.0.lock().unwrap_or_else(|e| e.into_inner());
        let stop_flag = Arc::new(AtomicBool::new(false));
        let w_state = Arc::clone(&state);
        let w_stats = Arc::clone(&stats);
        let w_cancel = Arc::clone(&cancel);
        let w_stop = Arc::clone(&stop_flag);
        let cancel_worker = cancel.clone();
        let generation = interrupter.generation();
        let interrupt = interrupter.clone();
        let warm = warm_generation.map(|generation| (interrupter.clone(), generation));
        let handle = thread::Builder::new()
            .name("hz-http-seq".into())
            .spawn(move || {
                let _writer = cfg.auto_sequential.then(|| {
                    crate::probe::watch_stop(w_stop.clone());
                    cancel_worker
                        .stream
                        .writer
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                });
                let start_offset = if resume {
                    let st = w_state.0.lock().unwrap_or_else(|e| e.into_inner());
                    st.pos + st.buf.len() as u64
                } else {
                    start_offset
                };
                sequential_loop(
                    agent,
                    cfg,
                    start_offset,
                    opening,
                    total_size,
                    cap,
                    validator,
                    auth_coord,
                    w_state,
                    w_stats,
                    w_cancel,
                    w_stop,
                    warm,
                    resume,
                    (interrupt, generation),
                );
            })
            .map_err(|e| {
                IoError::Other(format!("failed to spawn sequential reader thread: {e}"))
            })?;
        match start {
            Start::Initial => {}
            Start::Jump { limited } => initial.limited = limited,
            Start::Resume(old) => {
                let mut prev = old.state.0.lock().unwrap_or_else(|e| e.into_inner());
                initial.pos = prev.pos;
                initial.buf = std::mem::take(&mut prev.buf);
            }
        }
        drop(initial);
        Ok(Self {
            capacity: cap,
            version,
            state,
            stats,
            cancel,
            interrupter,
            stop_flag,
            worker: Some(handle),
        })
    }

    pub(crate) fn park(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(signal) = &mut st.signal {
            signal.set_ready(false);
        }
        st.stop = true;
        st.parked = true;
        st.resize(self.cancel.capacity(self.capacity));
        self.state.1.notify_all();
        self.worker.take();
    }

    pub(crate) fn promote(&self) {
        self.state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .limited = false;
        self.state.1.notify_all();
    }

    /// Stops the stream without blocking on a stalled socket read, accounting for any
    /// buffered bytes discarded due to an interrupt (HTTP-D30).
    pub(crate) fn stop_and_detach(&mut self) {
        let discarded = self.stop();
        if discarded > 0 {
            self.stats
                .interrupted_bytes
                .fetch_add(discarded, Ordering::Relaxed);
        }
        self.worker.take();
    }

    // HTTP-D59. A normal change of position is not an interrupt.
    pub(crate) fn discard(&mut self) {
        self.stop();
        self.worker.take();
    }

    fn stop(&self) -> u64 {
        self.stop_flag.store(true, Ordering::Release);
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(signal) = &mut st.signal {
            signal.set_ready(false);
        }
        st.stop = true;
        let discarded = st.buf.len() as u64;
        st.clear();
        self.state.1.notify_all();
        discarded
    }

    pub(crate) fn notify_all(&self) {
        let (lock, cv) = &*self.state;
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_all();
    }

    pub(crate) fn buffered_range(&self) -> std::ops::Range<u64> {
        let st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        st.pos..st.pos.saturating_add(st.buf.len() as u64)
    }

    // HTTP-D59. Wait only while the producer can reach this byte without
    // dropping the prefix. A resize can change that on any wakeup.
    pub(crate) fn wait_for_offset(
        &self,
        offset: u64,
        wait: &mut crate::http::ReadWait<'_>,
    ) -> Result<bool, IoError> {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(distance) = offset.checked_sub(st.pos) else {
            return Ok(false);
        };
        if distance == 0 || distance < st.buf.len() as u64 {
            return Ok(true);
        }
        if let Some(err) = &st.error {
            return Ok(err.kind == HttpErrorKind::SourceChanged);
        }
        if st.stop || st.eof || distance - st.buf.len() as u64 > crate::SIDE_LIMIT {
            return Ok(false);
        }

        // Wake a producer deferring its refill after parking or idle close.
        while distance >= st.buf.len() as u64 && st.error.is_none() && !st.eof {
            self.check_read()?;
            if st.stop || distance >= st.capacity(&self.cancel, self.capacity) as u64 {
                return Ok(false);
            }
            wait.start();
            st.waiting_ahead = true;
            cv.notify_all();
            st = cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            st.waiting_ahead = false;
        }
        // read_at reports any terminal result that arrived during this wait.
        self.check_read()?;
        Ok(true)
    }

    // HTTP-D59. Preserve the main cursor during a short forward visit.
    pub(crate) fn read_ahead(
        &self,
        offset: u64,
        out: &mut [u8],
        visit: &mut crate::sequential::Run,
    ) -> Option<usize> {
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        let distance = usize::try_from(offset.checked_sub(st.pos)?).ok()?;
        if distance == 0 || distance >= st.buf.len() {
            return None;
        }
        let n = st.buf.copy_at(distance, out);
        if visit.record(offset, n) >= 256 * 1024 {
            st.buf.consume(distance + n, None);
            st.pos = offset + n as u64;
            st.stats
                .buffered_bytes
                .fetch_sub((distance + n) as u64, Ordering::Relaxed);
            self.state.1.notify_all();
        }
        Some(n)
    }

    /// Returns `true` if `offset` is at or ahead of the current stream position within `stream_buffer`.
    pub(crate) fn in_window(&self, offset: u64) -> bool {
        let (lock, _) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        offset >= st.pos
            && offset.saturating_sub(st.pos) <= self.cancel.capacity(self.capacity) as u64
    }

    // HTTP-D56. Keep consumed bytes until the producer needs their space.
    // None requests a restart after eviction or idle close.
    pub(crate) fn read_file(
        &self,
        offset: u64,
        out: &mut [u8],
        wait: &mut crate::http::ReadWait<'_>,
    ) -> Option<Result<usize, HttpErrorKind>> {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.cancel.is_cancelled() {
                return Some(Err(HttpErrorKind::Aborted));
            }
            if self.cancel.view_interrupted() {
                return Some(Err(HttpErrorKind::Interrupted));
            }
            let distance = offset.checked_sub(st.pos)?;
            if distance < st.buf.len() as u64 {
                let n = st.buf.copy_at(distance as usize, out);
                st.history = distance as usize + n;
                st.trim_history(self.cancel.capacity(self.capacity));
                cv.notify_all();
                return Some(Ok(n));
            }
            if st.stop {
                return None;
            }
            if let Some(e) = &st.error {
                return Some(Err(e.kind));
            }
            if st.eof {
                return Some(Err(HttpErrorKind::Truncated { at: offset }));
            }
            st.history = st.buf.len();
            cv.notify_all();
            wait.start();
            st = cv
                .wait_timeout(st, Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn check_read(&self) -> Result<(), IoError> {
        if self.cancel.is_cancelled() {
            self.stats.set_error(HttpErrorKind::Aborted);
            return Err(IoError::Aborted);
        }
        if self.interrupter.is_interrupted() || self.cancel.view_interrupted() {
            return Err(IoError::Interrupted);
        }
        Ok(())
    }

    /// Reads bytes at `offset` from the stream, skipping forward if needed (HTTP-D10, HTTP-D11, HTTP-D26).
    pub(crate) fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<usize, IoError> {
        self.read_at_with_wait(offset, out, &mut self.stats.read_wait())
    }

    pub(crate) fn read_at_with_wait(
        &self,
        offset: u64,
        out: &mut [u8],
        wait: &mut crate::http::ReadWait<'_>,
    ) -> Result<usize, IoError> {
        self.check_read()?;
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());

        if offset < st.pos {
            return Err(IoError::Other(format!(
                "backwards read on forward-only stream: {offset} < {}",
                st.pos
            )));
        }

        // Skip forward to `offset` (HTTP-D11).
        while st.pos < offset {
            self.check_read()?;
            let skip = (offset - st.pos) as usize;
            if !st.buf.is_empty() {
                let drop_n = skip.min(st.buf.len());
                st.buf.consume(drop_n, None);
                st.stats
                    .buffered_bytes
                    .fetch_sub(drop_n as u64, Ordering::Relaxed);
                st.pos += drop_n as u64;
                cv.notify_all();
                continue;
            }
            if let Some(err) = st.error.clone() {
                return Err(err.into_io_and_record(&self.stats));
            }
            if st.eof {
                return Ok(0);
            }
            wait.start();
            let (new_st, _) = cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            st = new_st;
        }

        // Now `st.pos == offset`. Wait for at least 1 byte, EOF, error, cancel, or interrupt.
        // HTTP-D26: buffered bytes are always delivered before any terminal stream error.
        loop {
            self.check_read()?;
            if !st.buf.is_empty() {
                let n = out.len().min(st.buf.len());
                st.buf.consume(n, Some(out));
                st.stats
                    .buffered_bytes
                    .fetch_sub(n as u64, Ordering::Relaxed);
                st.pos += n as u64;
                cv.notify_all();
                return Ok(n);
            }
            if let Some(err) = st.error.clone() {
                return Err(err.into_io_and_record(&self.stats));
            }
            if st.eof {
                return Ok(0);
            }
            wait.start();
            let (new_st, _) = cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            st = new_st;
        }
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        if self.cancel.shared || self.worker.is_none() {
            self.stop_and_detach();
            return;
        }
        self.stop();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

enum SpaceWait {
    Ready(usize),
    Stopped,
    IdleTimeout,
}

/// Waits until the read-ahead buffer has free space, the stream stops, or `idle_limit` expires.
fn wait_for_buffer_space(
    capacity: usize,
    idle_limit: Option<Duration>,
    state: &(Mutex<StreamState>, Condvar),
    cancel: &CancelInner,
) -> SpaceWait {
    let (lock, cv) = state;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = idle_limit.map(|d| Instant::now() + d);

    while st.unread() >= st.capacity(cancel, capacity) && !st.stop && !cancel.is_cancelled() {
        let wait = if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                if let Some(signal) = &mut st.signal {
                    signal.set_ready(false);
                }
                return SpaceWait::IdleTimeout;
            }
            dl.saturating_duration_since(now)
                .min(Duration::from_millis(25))
        } else {
            Duration::from_millis(25)
        };
        let (new_st, _) = cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
        st = new_st;
    }

    if st.stop || cancel.is_cancelled() {
        SpaceWait::Stopped
    } else {
        SpaceWait::Ready(
            st.capacity(cancel, capacity)
                .saturating_sub(st.unread())
                .max(1),
        )
    }
}

// HTTP-D60. Wait with no response open. Parking limits reads, not the request.
fn next_piece(
    state: &LiveStream,
    cancel: &CancelInner,
    (interrupt, generation): &(Arc<InterruptInner>, u64),
    initial: usize,
    offset: u64,
    total: Option<u64>,
) -> Option<(u64, bool)> {
    let left = total.unwrap_or(u64::MAX).saturating_sub(offset);
    let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
    while !st.stop
        && !cancel.is_cancelled()
        && interrupt.generation() == *generation
        && !interrupt.is_interrupted()
    {
        let target = cancel.capacity(initial);
        let free = target.saturating_sub(st.unread()) as u64;
        let threshold = left.min(2 << 20).min(target.div_ceil(2) as u64);
        if left == 0
            || (free > 0
                && (!st.limited || st.unread() < 4 << 20)
                && (free >= threshold || st.waiting_ahead))
        {
            let background = !st.waiting_ahead && st.unread() >= 2 << 20;
            return Some((offset + free.min(left), background));
        }
        st = state
            .1
            .wait_timeout(st, Duration::from_millis(25))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    None
}

/// HTTP-D25. Hinted streams wait for drain after idle close.
fn wait_until_buffer_drained(state: &(Mutex<StreamState>, Condvar), cancel: &CancelInner) -> bool {
    let (lock, cv) = state;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !st.buf.is_empty() && !st.stop && !cancel.is_cancelled() {
        let (new_st, _) = cv
            .wait_timeout(st, Duration::from_millis(25))
            .unwrap_or_else(|e| e.into_inner());
        st = new_st;
    }
    !st.stop && !cancel.is_cancelled()
}

fn push_bytes(
    data: &[u8],
    capacity: usize,
    state: &(Mutex<StreamState>, Condvar),
    cancel: &CancelInner,
) -> bool {
    let (lock, cv) = state;
    let mut offset = 0;
    while offset < data.len() {
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        while st.unread() >= st.capacity(cancel, capacity) && !st.stop && !cancel.is_cancelled() {
            let (new_st, _) = cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            st = new_st;
        }
        if st.stop || cancel.is_cancelled() {
            return false;
        }
        let capacity = st.capacity(cancel, capacity);
        let avail = capacity.saturating_sub(st.unread());
        let take = avail.min(data.len() - offset);
        st.trim_history(capacity - take);
        st.buf.extend(&data[offset..offset + take]);
        st.stats
            .buffered_bytes
            .fetch_add(take as u64, Ordering::Relaxed);
        if st.buf.len() == capacity
            && let Some(signal) = &mut st.signal
        {
            signal.set_ready(true);
        }
        offset += take;
        cv.notify_all();
    }
    true
}

fn finish_stream(state: &(Mutex<StreamState>, Condvar), result: Result<(), HttpFailure>) {
    let (lock, cv) = state;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Ok(()) => st.eof = true,
        Err(e) => st.error = Some(e),
    }
    cv.notify_all();
}

fn is_stopped(state: &(Mutex<StreamState>, Condvar), cancel: &CancelInner) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    let (lock, _) = state;
    lock.lock().unwrap_or_else(|e| e.into_inner()).stop
}

/// What comes on a forward-only stream.
pub(crate) struct Forward {
    /// `None` if the answer was cut and nobody has asked for the rest yet.
    pub reader: Option<crate::cache::BodyReader>,
    /// Where the next byte is in the file.
    pub at: u64,
    pub size: Option<u64>,
    /// Without it, a cut ends the stream.
    pub resume: Option<Box<Resume>>,
}

impl Forward {
    /// Whether an answer that ends here was the last one. HTTP-D20, HTTP-D26: a short body is never
    /// EOF.
    fn complete(&self) -> bool {
        match self.size {
            Some(size) => self.at >= size,
            None => self.resume.as_ref().is_none_or(|r| r.end.is_none()),
        }
    }

    /// Asks for the rest after a cut. False if there is none.
    fn go_on(&mut self, stop: &AtomicBool) -> Result<bool, HttpFailure> {
        if self.size.is_some() && self.complete() {
            return Ok(false);
        }
        let Some(resume) = &mut self.resume else {
            // HTTP-D11, HTTP-D20, HTTP-D26, HTTP-D27: the host has to reopen.
            let kind = HttpErrorKind::StreamLost { at: self.at };
            return Err(HttpFailure::from_kind(kind));
        };
        self.reader = resume.go_on(self.at, stop)?;
        self.size = resume.size();
        Ok(self.reader.is_some())
    }
}

fn progressive_loop(
    mut from: Forward,
    capacity: usize,
    idle: Option<Duration>,
    state: Arc<(Mutex<StreamState>, Condvar)>,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    stop_flag: &AtomicBool,
) {
    let mut chunk = vec![0u8; 64 * 1024];

    loop {
        let Some(reader) = &mut from.reader else {
            match from.go_on(stop_flag) {
                Ok(true) => continue,
                end => return finish_stream(&state, end.map(|_| ())),
            }
        };
        let avail = match wait_for_buffer_space(capacity, idle, &state, &cancel) {
            SpaceWait::Ready(n) => n,
            SpaceWait::Stopped => return,
            SpaceWait::IdleTimeout => {
                let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
                st.stop = true;
                stats.idle_closes.fetch_add(1, Ordering::Relaxed);
                state.1.notify_all();
                return;
            }
        };
        let max_read = avail.min(chunk.len());
        match stats.download(|| reader.read(&mut chunk[..max_read])) {
            Ok(0) if from.complete() => return finish_stream(&state, Ok(())),
            Ok(0) | Err(_) => from.reader = None,
            Ok(n) => {
                from.at += n as u64;
                stats.bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                if let Some(resume) = &mut from.resume {
                    resume.progress(n as u64);
                }
                if !push_bytes(&chunk[..n], capacity, &state, &cancel) {
                    return;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn sequential_loop(
    agent: ureq::Agent,
    cfg: Arc<HttpConfig>,
    start_offset: u64,
    mut opening: Option<(crate::cache::BodyReader, u64)>,
    mut total_size: Option<u64>,
    capacity: usize,
    validator: Arc<Validator>,
    auth_coord: Arc<AuthCoordinator>,
    state: Arc<(Mutex<StreamState>, Condvar)>,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    stop_flag: Arc<AtomicBool>,
    mut warm: Option<(Arc<InterruptInner>, u64)>,
    mut resume: bool,
    interrupt: (Arc<InterruptInner>, u64),
) {
    let mut cur_offset = start_offset;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut window = crate::retry::RetryWindow::default();
    let mut continuation_start = cur_offset;
    let mut continuations = 0;
    let mut continuing = false;
    let mut retry_body = false;
    let idle_limit =
        (cfg.idle_close_ms > 0).then(|| Duration::from_millis(u64::from(cfg.idle_close_ms)));

    loop {
        if is_stopped(&state, &cancel) {
            return;
        }
        if let Some(total) = total_size
            && cur_offset >= total
        {
            finish_stream(&state, Ok(()));
            return;
        }

        let mut piece_end = None;
        // HTTP-D42: consume the probe remainder as a capped first response.
        let (mut reader, expected_remaining): (crate::cache::BodyReader, Option<u64>) =
            if let Some((reader, left)) = opening.take() {
                if cfg.auto_sequential {
                    piece_end = Some(cur_offset.saturating_add(left));
                }
                (reader, Some(left))
            } else {
                let mut background = false;
                let range_hdr = if cfg.auto_sequential {
                    let Some((end, buffered)) = next_piece(
                        &state, &cancel, &interrupt, capacity, cur_offset, total_size,
                    ) else {
                        return;
                    };
                    if end == cur_offset {
                        finish_stream(&state, Ok(()));
                        return;
                    }
                    if resume {
                        stats.reconnects.fetch_add(1, Ordering::Relaxed);
                        resume = false;
                    }
                    background = buffered && !retry_body;
                    retry_body = false;
                    piece_end = Some(end);
                    format!("bytes={cur_offset}-{}", end - 1)
                } else {
                    format!("bytes={cur_offset}-")
                };
                let resp = match get_with_retry(
                    &agent,
                    &cfg,
                    Some(&range_hdr),
                    validator.if_range.as_deref(),
                    &auth_coord,
                    &stats,
                    &cancel,
                    Some(&stop_flag),
                    &mut window,
                    background,
                ) {
                    Ok(r) => r,
                    Err(e) if validator.eof_total(&e, cur_offset).is_some() => {
                        finish_stream(&state, Ok(()));
                        return;
                    }
                    Err(e) => {
                        finish_stream(&state, Err(e));
                        return;
                    }
                };

                let status = resp.status().as_u16();
                // HTTP-D21: check validator (200 on Range or changed strong ETag => SourceChanged).
                if !validator.matches_range_response(status, resp.headers()) {
                    finish_stream(
                        &state,
                        Err(HttpFailure::from_kind(HttpErrorKind::SourceChanged)),
                    );
                    return;
                }

                let mut expected_remaining: Option<u64> = resp
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse().ok());

                if status == 206
                    && let Some(cr) = resp
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range)
                {
                    // HTTP-D31: reject a 206 whose Content-Range starts at a different offset.
                    if cr.0 != cur_offset {
                        finish_stream(
                            &state,
                            Err(HttpFailure::from_kind(if continuing {
                                HttpErrorKind::Truncated { at: cur_offset }
                            } else {
                                HttpErrorKind::UnexpectedRange
                            })),
                        );
                        return;
                    }
                    if let Some(total) = cr.2 {
                        // Another worker may have learned the length since HTTP-D21 validation.
                        if *validator.total_size.get_or_init(|| total) != total {
                            finish_stream(
                                &state,
                                Err(HttpFailure::from_kind(HttpErrorKind::SourceChanged)),
                            );
                            return;
                        }
                        total_size = Some(total);
                    }
                    let range_len = cr.1.saturating_sub(cr.0).saturating_add(1);
                    expected_remaining =
                        Some(expected_remaining.map_or(range_len, |cl| cl.min(range_len)));
                }

                // HTTP-D43: the first stream request owns its connection
                // before the spare can borrow from the same pool.
                if let Some((interrupt, generation)) = warm.take() {
                    crate::http::warm_connection(
                        agent.clone(),
                        (*cfg).clone(),
                        stats.clone(),
                        cancel.clone(),
                        interrupt,
                        generation,
                    );
                }
                (Box::new(resp.into_body().into_reader()), expected_remaining)
            };
        let mut got_this_conn = 0u64;
        let mut dropped = false;
        let mut idle_closed = false;

        loop {
            // HTTP-D25: wait for buffer space before reading; if full for `idle_close_ms`,
            // close the streaming socket on purpose while keeping buffered bytes.
            let avail = match wait_for_buffer_space(capacity, idle_limit, &state, &cancel) {
                SpaceWait::Stopped => return,
                SpaceWait::IdleTimeout => {
                    idle_closed = true;
                    break;
                }
                SpaceWait::Ready(n) => n,
            };

            let mut max_read = avail.min(chunk.len());
            if let Some(end) = piece_end {
                max_read = max_read.min((end - cur_offset) as usize);
            }
            match stats.download(|| reader.read(&mut chunk[..max_read])) {
                Ok(0) => {
                    if let Some(exp) = expected_remaining
                        && got_this_conn < exp
                    {
                        dropped = true;
                    }
                    break;
                }
                Ok(n) => {
                    got_this_conn += n as u64;
                    cur_offset += n as u64;
                    stats.bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                    stats.delivered.store(true, Ordering::Release);
                    window.progress(&cfg.retry, n as u64);
                    // HTTP-D60. Return the connection before publishing a full buffer.
                    let complete = piece_end.is_some()
                        && (piece_end == Some(cur_offset)
                            || expected_remaining == Some(got_this_conn));
                    if complete {
                        dropped = !matches!(stats.download(|| reader.read(&mut [0])), Ok(0));
                    }
                    if !push_bytes(&chunk[..n], capacity, &state, &cancel) {
                        return;
                    }
                    if complete {
                        break;
                    }
                }
                Err(_) => {
                    dropped = true;
                    break;
                }
            }
        }

        // Explicitly drop the HTTP response/reader before sleeping or waiting for drain.
        drop(reader);

        if idle_closed {
            // HTTP-D25: keep the buffered bytes until the next demand needs a reopen.
            stats.idle_closes.fetch_add(1, Ordering::Relaxed);
            if !cfg.auto_sequential && !wait_until_buffer_drained(&state, &cancel) {
                return;
            }
            continue;
        }

        if !dropped && piece_end == Some(cur_offset) {
            continuing = false;
            continue;
        }

        // HTTP-D33: a completed response may cover only a prefix of the stream.
        let needs_more = !dropped
            && total_size
                .or(piece_end)
                .is_some_and(|total| cur_offset < total);
        if cur_offset - continuation_start >= u64::from(cfg.block_size) {
            continuation_start = cur_offset;
            continuations = 0;
        }
        if (got_this_conn == 0 && (continuing || needs_more))
            || (needs_more && continuations >= crate::http::CONTINUATIONS_PER_BLOCK)
        {
            finish_stream(
                &state,
                Err(HttpFailure::from_kind(HttpErrorKind::Truncated {
                    at: cur_offset,
                })),
            );
            return;
        }
        continuing = needs_more;
        if continuing {
            continuations += 1;
            stats.reconnects.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if !dropped {
            finish_stream(&state, Ok(()));
            return;
        }

        retry_body = true;
        // HTTP-D09, HTTP-D20, HTTP-D24, HTTP-D27: stream broke/stalled mid-body; reconnect at `cur_offset`.
        if let Err(e) = window.wait(&cfg.retry, &stats, &cancel, Some(&stop_flag), None, None) {
            finish_stream(&state, Err(e));
            return;
        }
        stats.reconnects.fetch_add(1, Ordering::Relaxed);
    }
}
