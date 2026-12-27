// SPDX-License-Identifier: MPL-2.0
mod completion;
pub(crate) use completion::StreamSignal;
mod geometry;
mod handoff;
use handoff::HintStarts;
pub(crate) mod tail;
mod workers;
use workers::Workers;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use huitzil_core::{HintPriority, IoError};

use crate::http::{
    AuthCoordinator, CancelInner, HttpFailure, InterruptInner, StatsInner, Validator,
    get_with_retry, parse_content_range,
};
use crate::{HttpConfig, HttpErrorKind};

/// Maximum total bytes held in the pinned `IndexAt` cache outside the LRU budget (HTTP-D07).
pub(crate) const MAX_PINNED_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Priority {
    Demand = 0,
    High = 1,
    Soon = 2,
    Prefetch = 3,
}

#[derive(Debug)]
struct QueueItem {
    hints: HashMap<u64, HintStarts>,
    block_idx: u64,
    /// Number of contiguous blocks to fetch in one HTTP Range request (HTTP-D32).
    /// Adjacent granules can share one request (HTTP-D37).
    block_count: u64,
    pin: bool,
    speculative: bool,
    // HTTP-D18: absolute indices demanded within a speculative request.
    demanded: HashSet<u64>,
}

impl QueueItem {
    fn contains(&self, idx: u64) -> bool {
        idx >= self.block_idx && idx < self.block_idx.saturating_add(self.block_count)
    }
}

struct InFlightEntry {
    hints: HintStarts,
    urgent: bool,
    pin: bool,
    speculative: bool,
    /// Part of a multi-block Demand span fetch (HTTP-D32).
    span: bool,
    abort: Arc<AtomicBool>,
}

struct LruEntry {
    data: Arc<[u8]>,
    last_used: u64,
}

struct PinnedEntry {
    data: Arc<[u8]>,
    pinned_at_seek: u64,
}

pub(crate) type BodyReader = Box<dyn Read + Send>;
pub(crate) struct Opening {
    pub reader: Option<BodyReader>,
    pub pos: u64,
    pub end: u64,
    pub idle_since: Instant,
    pub generation: u64,
    pub interrupt: Arc<InterruptInner>,
}

struct CacheState {
    completion: completion::Completion,
    opening: Option<Opening>,
    tail: Option<tail::Flight>,
    tail_worker: Option<JoinHandle<()>>,
    /// Last, incomplete granule of the open probe (HTTP-D01, HTTP-D36).
    probe_idx: u64,
    steady: bool,
    cold_width: u64,
    probe_prefix: Option<Arc<[u8]>>,
    lru: HashMap<u64, LruEntry>,
    pinned: HashMap<u64, PinnedEntry>,
    pinned_bytes: usize,
    /// Blocks currently being fetched by a worker thread (coalescing, HTTP-D04).
    in_flight: HashMap<u64, InFlightEntry>,
    /// Last error for a block that failed to fetch, cleared on next demand.
    errors: HashMap<u64, HttpFailure>,
    /// 4-level priority queues.
    queues: [VecDeque<QueueItem>; 4],
    /// Monotonic counter for LRU ordering.
    clock: u64,
    /// Last demand-missed block index, for detecting sequential vs random access (HTTP-D18).
    last_demand_block: Option<u64>,
    /// Number of `SeekTarget` hints received (for `IndexAt` pin expiration, HTTP-D07).
    seek_count: u64,
    /// Known total file size, if any.
    total_size: Option<u64>,
    /// Set to true when the cache is shutting down.
    shutdown: bool,
}

impl CacheState {
    fn expire_opening(&mut self, cfg: &HttpConfig, stats: &StatsInner) {
        self.expire_tail();
        if let Some(o) = &self.opening {
            let idle = o.reader.is_some()
                && cfg.idle_close_ms > 0
                && o.idle_since.elapsed() >= Duration::from_millis(cfg.idle_close_ms.into());
            if idle || o.interrupt.generation() != o.generation {
                if idle {
                    stats.idle_closes.fetch_add(1, Ordering::Relaxed);
                }
                self.opening = None;
            }
        }
    }

    fn total_cached_bytes(&self) -> u64 {
        let lru_bytes: usize = self.lru.values().map(|e| e.data.len()).sum();
        let probe_bytes = self.probe_prefix.as_ref().map_or(0, |p| p.len());
        (lru_bytes + self.pinned_bytes + probe_bytes) as u64
    }

    fn update_cached_bytes_stat(&self, stats: &StatsInner) {
        stats
            .cached_bytes
            .store(self.total_cached_bytes(), Ordering::Relaxed);
    }

    fn has_block(&self, idx: u64) -> bool {
        self.lru.contains_key(&idx) || self.pinned.contains_key(&idx)
    }

    fn insert_lru(&mut self, idx: u64, data: Arc<[u8]>, max_blocks: usize, stats: &StatsInner) {
        if idx == self.probe_idx {
            self.probe_prefix = None;
        }
        self.clock += 1;
        let ts = self.clock;
        self.lru.insert(
            idx,
            LruEntry {
                data,
                last_used: ts,
            },
        );
        while self.lru.len() > max_blocks {
            if let Some((&evict_idx, _)) = self.lru.iter().min_by_key(|(_, e)| e.last_used) {
                self.lru.remove(&evict_idx);
            } else {
                break;
            }
        }
        self.update_cached_bytes_stat(stats);
    }

    fn insert_pinned(&mut self, idx: u64, data: Arc<[u8]>, max_blocks: usize, stats: &StatsInner) {
        if self.pinned.contains_key(&idx) {
            return;
        }
        if idx == self.probe_idx {
            self.probe_prefix = None;
        }
        if self.pinned_bytes + data.len() <= MAX_PINNED_BYTES {
            self.pinned_bytes += data.len();
            self.pinned.insert(
                idx,
                PinnedEntry {
                    data,
                    pinned_at_seek: self.seek_count,
                },
            );
            self.update_cached_bytes_stat(stats);
        } else {
            // Over pinned cap: fall back to normal LRU cache (HTTP-D07).
            self.insert_lru(idx, data, max_blocks, stats);
        }
    }

    fn clear_cached_blocks(&mut self, stats: &StatsInner) {
        self.opening = None;
        self.probe_prefix = None;
        self.completion.clear();
        self.discard_tail();
        self.lru.clear();
        self.pinned.clear();
        self.pinned_bytes = 0;
        self.update_cached_bytes_stat(stats);
    }

    // Granules in one response share an abort flag. Preserve the request if
    // any remaining granule is still needed (HTTP-D08, D28, D30).
    fn abort_unneeded(&self, keep: impl Fn(u64, &InFlightEntry) -> bool) {
        let protected: HashSet<_> = self
            .in_flight
            .iter()
            .filter(|&(idx, entry)| keep(*idx, entry))
            .map(|(_, entry)| Arc::as_ptr(&entry.abort))
            .collect();
        for entry in self.in_flight.values() {
            if !protected.contains(&Arc::as_ptr(&entry.abort)) {
                entry.abort.store(true, Ordering::Release);
            }
        }
    }

    fn pending(&self, idx: u64) -> bool {
        self.in_flight.contains_key(&idx)
            || self.queues.iter().flatten().any(|item| item.contains(idx))
    }

    fn is_queued_in_span(&self, idx: u64) -> bool {
        self.queues
            .iter()
            .flatten()
            .any(|item| item.block_count > 1 && item.contains(idx))
    }

    fn is_queued_pinned(&self, idx: u64) -> bool {
        self.queues
            .iter()
            .any(|q| q.iter().any(|item| item.pin && item.contains(idx)))
    }

    fn enqueue(&mut self, idx: u64, prio: Priority, pin: bool) {
        let speculative = prio != Priority::Demand && !pin;
        if self.has_block(idx) {
            return;
        }
        if let Some(existing) = self.in_flight.get_mut(&idx) {
            if let Some(tail) = &mut self.tail {
                tail.join(idx, prio, pin);
            }
            existing.urgent |= matches!(prio, Priority::Demand | Priority::High);
            if pin {
                existing.pin = true;
            }
            if !speculative {
                existing.speculative = false;
                existing.abort.store(false, Ordering::Release);
            }
            return;
        }
        // Check if already queued at a lower or equal priority (including Demand spans, HTTP-D32).
        for (p, q) in self.queues.iter_mut().enumerate() {
            if let Some(pos) = q.iter().position(|item| item.contains(idx)) {
                let item = &mut q[pos];
                if item.block_count > 1 && p == Priority::Demand as usize && !item.speculative {
                    return;
                }
                if pin || (prio == Priority::Demand && item.block_count == 1) {
                    item.pin |= pin;
                    item.speculative = false;
                } else if prio == Priority::Demand && item.speculative {
                    item.demanded.insert(idx);
                }
                if p > prio as usize
                    && let Some(item) = q.remove(pos)
                {
                    self.queues[prio as usize].push_back(item);
                }
                return;
            }
        }
        self.queues[prio as usize].push_back(QueueItem {
            block_idx: idx,
            block_count: 1,
            pin,
            speculative,
            demanded: HashSet::new(),
            hints: HashMap::new(),
        });
    }

    /// HTTP-D37: combine adjacent uncovered granules, preserving queue
    /// priority and splitting at cache hits or previously scheduled work.
    fn enqueue_range(&mut self, first: u64, last: u64, prio: Priority, pin: bool) {
        if self.total_size == Some(0) {
            return;
        }
        let mut idx = first;
        while idx <= last {
            if self.has_block(idx)
                || self.in_flight.contains_key(&idx)
                || self.queues.iter().flatten().any(|item| item.contains(idx))
            {
                self.enqueue(idx, prio, pin);
            } else {
                let start = idx;
                while idx < last
                    && !(idx + 1 == self.probe_idx && self.probe_prefix.is_some())
                    && !self.has_block(idx + 1)
                    && !self.in_flight.contains_key(&(idx + 1))
                    && !self
                        .queues
                        .iter()
                        .flatten()
                        .any(|item| item.contains(idx + 1))
                {
                    idx += 1;
                }
                self.queues[prio as usize].push_back(QueueItem {
                    block_idx: start,
                    block_count: idx - start + 1,
                    pin,
                    speculative: prio != Priority::Demand && !pin,
                    demanded: HashSet::new(),
                    hints: HashMap::new(),
                });
            }
            if idx == last {
                break;
            }
            idx += 1;
        }
    }

    /// Queues a contiguous multi-block Demand span fetch (HTTP-D32).
    fn enqueue_span(&mut self, start_block: u64, count: u64) {
        let end_block = start_block.saturating_add(count);
        for q in &mut self.queues {
            q.retain(|item| {
                item.block_count > 1
                    || item.pin
                    || item.block_idx < start_block
                    || item.block_idx >= end_block
            });
        }
        self.queues[Priority::Demand as usize].push_back(QueueItem {
            block_idx: start_block,
            block_count: count,
            pin: false,
            speculative: false,
            demanded: HashSet::new(),
            hints: HashMap::new(),
        });
    }

    fn pop_next(&mut self, urgent_only: bool) -> Option<(QueueItem, Arc<AtomicBool>)> {
        for p in 0..self.queues.len() {
            // HTTP-D38: an idle worker must not start read-ahead alongside
            // outstanding demand, Now, SeekTarget or IndexAt requests.
            if p >= Priority::Soon as usize
                && (urgent_only || self.in_flight.values().any(|e| e.urgent))
            {
                return None;
            }
            while let Some(item) = self.queues[p].pop_front() {
                if item.block_count <= 1 {
                    if self.has_block(item.block_idx)
                        || self.in_flight.contains_key(&item.block_idx)
                    {
                        continue;
                    }
                    let abort = Arc::new(AtomicBool::new(false));
                    self.in_flight.insert(
                        item.block_idx,
                        InFlightEntry {
                            hints: item.hints.get(&item.block_idx).copied().unwrap_or_default(),
                            urgent: p <= Priority::High as usize,
                            pin: item.pin,
                            speculative: item.speculative,
                            span: false,
                            abort: Arc::clone(&abort),
                        },
                    );
                    return Some((item, abort));
                }

                // HTTP-D32: trim any blocks that became cached or in-flight while queued.
                let orig_end = item.block_idx.saturating_add(item.block_count);
                let mut start = item.block_idx;
                while start < orig_end
                    && (self.has_block(start) || self.in_flight.contains_key(&start))
                {
                    start += 1;
                }
                let mut end = start;
                while end < orig_end && !self.has_block(end) && !self.in_flight.contains_key(&end) {
                    end += 1;
                }
                // HTTP-D18: transfer demands outside the trimmed run to their current owner.
                for &idx in &item.demanded {
                    if !(start..end).contains(&idx) {
                        self.enqueue(idx, Priority::Demand, false);
                    }
                }
                let count = end - start;
                if count == 0 {
                    continue;
                }
                let abort = Arc::new(AtomicBool::new(false));
                for idx in start..end {
                    self.in_flight.insert(
                        idx,
                        InFlightEntry {
                            hints: item.hints.get(&idx).copied().unwrap_or_default(),
                            urgent: p <= Priority::High as usize,
                            pin: item.pin,
                            speculative: item.speculative && !item.demanded.contains(&idx),
                            span: true,
                            abort: Arc::clone(&abort),
                        },
                    );
                }
                return Some((
                    QueueItem {
                        block_idx: start,
                        block_count: count,
                        ..item
                    },
                    abort,
                ));
            }
        }
        None
    }
}

// HTTP-D60. Only automatic readers use the final block instead of streaming.
pub(crate) fn in_tail(offset: u64, total: u64) -> bool {
    total.saturating_sub(offset) <= 2 << 20
}

enum Demand {
    Normal,
    Side,
    Covered,
}

pub(crate) struct BlockCache {
    cfg: Arc<HttpConfig>,
    state: Arc<(Mutex<CacheState>, Condvar)>,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    interrupter: Arc<InterruptInner>,
    workers: Workers,
}

impl BlockCache {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        agent: ureq::Agent,
        cfg: Arc<HttpConfig>,
        total_size: Option<u64>,
        initial_probe: Option<Vec<u8>>,
        opening: Option<Opening>,
        validator: Arc<Validator>,
        auth_coord: Arc<AuthCoordinator>,
        stats: Arc<StatsInner>,
        cancel: Arc<CancelInner>,
        interrupter: Arc<InterruptInner>,
    ) -> Result<Self, IoError> {
        let block_size = cfg.granule() as usize;
        let mut init_state = CacheState {
            opening,
            completion: Default::default(),
            probe_idx: 0,
            steady: false,
            cold_width: 1,
            probe_prefix: None,
            lru: HashMap::new(),
            pinned: HashMap::new(),
            pinned_bytes: 0,
            in_flight: HashMap::new(),
            tail: None,
            tail_worker: None,
            errors: HashMap::new(),
            queues: [
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
            ],
            clock: 0,
            last_demand_block: None,
            seek_count: 0,
            total_size,
            shutdown: false,
        };
        if let Some(probe) = initial_probe {
            for (idx, chunk) in probe.chunks(block_size).enumerate() {
                if chunk.len() == block_size || total_size == Some(probe.len() as u64) {
                    init_state.insert_lru(idx as u64, Arc::from(chunk), cfg.slots(), &stats);
                } else {
                    init_state.probe_idx = idx as u64;
                    init_state.probe_prefix = Some(Arc::from(chunk));
                    init_state.update_cached_bytes_stat(&stats);
                }
            }
        }
        let state = Arc::new((Mutex::new(init_state), Condvar::new()));
        if cancel.shared {
            let weak = Arc::downgrade(&state);
            let stats = stats.clone();
            *cancel
                .release_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
                if let Some(state) = weak.upgrade() {
                    let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
                    st.shutdown = true;
                    st.clear_cached_blocks(&stats);
                    state.1.notify_all();
                }
            }));
        }
        let num_threads = cfg.fetch_threads.max(1);
        let workers = {
            let cfg = cfg.clone();
            let state = state.clone();
            let stats = stats.clone();
            let cancel = cancel.clone();
            Workers::new(move |i| {
                let agent = agent.clone();
                let cfg = cfg.clone();
                let state = state.clone();
                let validator = validator.clone();
                let auth_coord = auth_coord.clone();
                let stats = stats.clone();
                let cancel = cancel.clone();
                // Linux keeps 15 bytes. Leave room for the full u32 worker index.
                let name = if i < 10 {
                    format!("hz-http-fetch-{i}")
                } else {
                    format!("hz-f-{i}")
                };
                thread::Builder::new().name(name).spawn(move || {
                    worker_loop(
                        agent,
                        cfg,
                        state,
                        validator,
                        auth_coord,
                        stats,
                        cancel,
                        i >= num_threads as usize,
                    );
                })
            })
        };
        let cache = Self {
            cfg,
            state,
            stats,
            cancel,
            interrupter,
            workers,
        };
        // Drop shuts down and joins any workers already started on failure.
        cache.workers.grow(num_threads as usize)?;
        Ok(cache)
    }

    pub(crate) fn take_opening(&self, start: u64) -> Option<(BodyReader, u64)> {
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        st.expire_opening(&self.cfg, &self.stats);
        let o = st.opening.take()?;
        if o.pos != start {
            return None;
        }
        Some((o.reader?, o.end - start))
    }

    pub(crate) fn notify_all(&self) {
        let (lock, cv) = &*self.state;
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_all();
    }

    /// Drops all cached blocks (called when `SourceChanged` is detected, HTTP-D21).
    pub(crate) fn clear(&self) {
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.clear_cached_blocks(&self.stats);
    }

    /// Cancels queued non-pinned fetches and aborts in-flight non-pinned fetches (HTTP-D30).
    pub(crate) fn cancel_obsolete_fetches(&self) {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        cancel_obsolete_in_state(&mut st);
        cv.notify_all();
    }

    pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.read_demand(offset, buf, Demand::Normal)
    }

    pub(crate) fn read_side(&self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.read_demand(offset, buf, Demand::Side)
    }

    fn read_demand(&self, offset: u64, buf: &mut [u8], demand: Demand) -> Result<usize, IoError> {
        if self.cancel.is_cancelled() {
            self.stats.set_error(HttpErrorKind::Aborted);
            return Err(IoError::Aborted);
        }
        if self.interrupter.is_interrupted() {
            self.cancel_obsolete_fetches();
            return Err(IoError::Interrupted);
        }
        let block_size = self.cfg.granule();
        let block_idx = offset / block_size;
        let rel = (offset % block_size) as usize;

        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());

        st.expire_tail();
        let tail = st
            .total_size
            .filter(|&total| self.cfg.auto_sequential && in_tail(offset, total));
        if let Some(o) = &st.opening
            && block_idx > o.pos / block_size
        {
            if !(matches!(demand, Demand::Covered) || tail.is_some() && offset < o.end) {
                st.opening = None;
            } else if offset < o.end && o.reader.is_some() && !st.has_block(block_idx) {
                // HTTP-D48. Read through the gap using the retained response.
                let first = o.pos / block_size;
                st.enqueue_range(first, block_idx, Priority::Demand, false);
            }
        }
        if let Some(total) = st.total_size
            && offset >= total
        {
            return Ok(0);
        }

        if let Some(n) = self.cached(&mut st, block_idx, rel, buf) {
            return Ok(n);
        }

        self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
        st.errors.remove(&block_idx);
        if matches!(demand, Demand::Side) {
            self.queue_side(&mut st, block_idx, offset, buf.len());
        } else if let Some(total) = tail {
            // HTTP-D60. Join existing work or fetch the remaining granules together.
            if st.pending(block_idx) {
                st.enqueue(block_idx, Priority::Demand, false);
            } else {
                st.enqueue_range(block_idx, (total - 1) / block_size, Priority::Demand, false);
            }
        } else {
            self.queue_demand(&mut st, block_idx, offset, buf.len());
        }
        self.scale_workers(&st);
        cv.notify_all();

        // Wait until the block arrives, fails, is cancelled, or is interrupted.
        let mut wait = self.stats.read_wait();
        loop {
            if self.cancel.is_cancelled() {
                self.stats.set_error(HttpErrorKind::Aborted);
                return Err(IoError::Aborted);
            }
            if self.cancel.view_interrupted() {
                return Err(IoError::Interrupted);
            }
            if self.interrupter.is_interrupted() {
                cancel_obsolete_in_state(&mut st);
                cv.notify_all();
                return Err(IoError::Interrupted);
            }
            if let Some(data) = self.take_from_cache(&mut st, block_idx) {
                return Ok(self.copy_cached(&mut st, block_idx, data, rel, buf));
            }
            if let Some(err) = st.errors.remove(&block_idx) {
                return Err(err.into_io_and_record(&self.stats));
            }
            if let Some(total) = st.total_size
                && offset >= total
            {
                return Ok(0);
            }
            // A long hint can outlive the LRU residency of its first
            // granule. Requeue if it was evicted before this reader woke.
            if !st.pending(block_idx) {
                st.enqueue(block_idx, Priority::Demand, false);
                cv.notify_all();
            }
            wait.start();
            let (new_st, _) = cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            st = new_st;
        }
    }

    fn span_cap(&self) -> u64 {
        self.cfg.pieces()
            * u64::from(
                self.cfg
                    .max_prefetch_blocks
                    .min(self.cfg.cache_blocks / 2)
                    .max(1),
            )
    }

    // HTTP-D47: join outstanding hints, but leave the block-mode detector alone.
    fn queue_side(&self, st: &mut CacheState, first: u64, offset: u64, len: usize) {
        let end = offset.saturating_add(len as u64 - 1);
        let end = st
            .total_size
            .map_or(end, |size| end.min(size.saturating_sub(1)));
        let last = (end / self.cfg.granule()).min(first.saturating_add(self.span_cap() - 1));
        st.enqueue_range(first, last, Priority::Demand, false);
    }

    fn queue_demand(&self, st: &mut CacheState, block_idx: u64, offset: u64, len: usize) {
        let block_size = self.cfg.granule();
        let pending = st.pending(block_idx);

        // Cache miss: queue demand fetch (HTTP-D04, HTTP-D32).
        // HTTP-D18: only queue speculative prefetch when reads are sequential
        // (at least the second consecutive block in order), not on random jumps/seeks.
        let pieces = self.cfg.pieces();

        // Waiting for more of an existing response is not a new miss
        // for the sequential detector, regardless of worker scheduling.
        let width = self.cfg.demand_width();
        let joining_span = st.in_flight.get(&block_idx).is_some_and(|e| e.span)
            || st.is_queued_in_span(block_idx)
            || (pieces > 1 && (st.seek_count > 0 || width > 1) && pending);
        // Round backward only through uncovered pieces of the demand unit.
        let mut first = block_idx;
        while !pending && !first.is_multiple_of(width) {
            let prev = first - 1;
            if (first == st.probe_idx && st.probe_prefix.is_some())
                || st.has_block(prev)
                || st.in_flight.contains_key(&prev)
                || st.queues.iter().flatten().any(|q| q.contains(prev))
            {
                break;
            }
            first = prev;
        }
        let sequential = st
            .last_demand_block
            .is_some_and(|prev| prev.checked_add(1) == Some(first));
        if !joining_span && !st.steady && st.opening.is_none() {
            // HTTP-D39: cover a short forward scan in two fills after
            // the probe, then double up to one logical block.
            if !sequential {
                st.cold_width = 1;
            } else if st.cold_width == pieces / width {
                st.steady = true;
            } else if st.cold_width == 1 {
                st.cold_width = (pieces / width / 2).clamp(2, 4);
            } else {
                st.cold_width = (st.cold_width * 2).min(pieces / width);
            }
        }
        let span_count = if joining_span {
            1
        } else {
            self.plan_demand_span(st, first, offset, len)
        };
        let logical = block_idx / pieces;
        let last = st
            .total_size
            .map_or(u64::MAX, |n| n.saturating_sub(1) / block_size);
        let mut demand_end = block_idx;
        if st.seek_count > 0
            && !sequential
            && !joining_span
            && pieces > 1
            && !st.in_flight.contains_key(&block_idx)
        {
            // Plan through the first gap only, including across a block boundary.
            let width =
                self.plan_demand_span(st, first, first * block_size, self.cfg.block_size as usize);
            demand_end = first + width.max(span_count) - 1;
            st.enqueue_range(first, demand_end, Priority::Demand, false);
        } else if st.steady
            && pieces > 1
            && span_count <= pieces - first % pieces
            && !joining_span
            && !st.in_flight.contains_key(&first)
        {
            demand_end = (logical * pieces).saturating_add(pieces - 1).min(last);
            let start = if st.seek_count > 0 {
                first
            } else {
                logical * pieces
            };
            st.enqueue_range(start, demand_end, Priority::Demand, false);
        } else if span_count >= 2 {
            demand_end = first + span_count - 1;
            for idx in first..=demand_end {
                st.errors.remove(&idx);
            }
            st.enqueue_span(first, span_count);
        } else {
            st.enqueue(first, Priority::Demand, false);
        }
        if !joining_span {
            st.last_demand_block = Some(demand_end);
        }
        // HTTP-D32: a multi-block read has already requested its own read-ahead.
        let in_span = joining_span || demand_end / pieces != logical;
        if sequential && st.steady && !in_span {
            for p in 1..=u64::from(self.cfg.prefetch_blocks) {
                let first = logical.saturating_add(p).saturating_mul(pieces);
                if first > last {
                    break;
                }
                st.enqueue_range(
                    first,
                    first.saturating_add(pieces - 1).min(last),
                    Priority::Prefetch,
                    false,
                );
            }
        }
    }

    /// Computes how many contiguous uncached, non-in-flight blocks starting at `block_idx`
    /// can be fetched in a single Demand span request (HTTP-D32).
    fn plan_demand_span(
        &self,
        st: &CacheState,
        block_idx: u64,
        offset: u64,
        buf_len: usize,
    ) -> u64 {
        if buf_len == 0 {
            return 1;
        }
        let block_size = self.cfg.granule();
        let width = self.cfg.demand_width();
        let mut read_end = offset.saturating_add(buf_len as u64 - 1);
        if !st.steady && st.opening.is_none() {
            let growth_end = (block_idx / width)
                .saturating_add(st.cold_width)
                .saturating_mul(width)
                .saturating_mul(block_size)
                .saturating_sub(1);
            read_end = read_end.max(growth_end);
        }
        if let Some(total) = st.total_size {
            if total == 0 {
                return 1;
            }
            read_end = read_end.min(total - 1);
        }
        let last_read_block = (read_end / block_size / width * width).saturating_add(width - 1);
        if last_read_block <= block_idx {
            return 1;
        }
        if st.in_flight.contains_key(&block_idx)
            || st.is_queued_in_span(block_idx)
            || st.is_queued_pinned(block_idx)
        {
            return 1;
        }
        let span_cap = self.span_cap();
        let max_last_block = last_read_block.min(block_idx.saturating_add(span_cap - 1));
        let mut count = 1u64;
        for idx in (block_idx + 1)..=max_last_block {
            if let Some(total) = st.total_size
                && idx * block_size >= total
            {
                break;
            }
            if (idx == st.probe_idx && st.probe_prefix.is_some())
                || st.has_block(idx)
                || st.in_flight.contains_key(&idx)
                || st.is_queued_in_span(idx)
                || st.is_queued_pinned(idx)
                || (width > 1 && st.queues.iter().flatten().any(|item| item.contains(idx)))
            {
                break;
            }
            count += 1;
        }
        count
    }

    // HTTP-D59. A miss here must not queue a request.
    pub(crate) fn read_cached(&self, offset: u64, buf: &mut [u8]) -> Option<usize> {
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        let size = self.cfg.granule();
        self.cached(&mut st, offset / size, (offset % size) as usize, buf)
    }

    fn cached(&self, st: &mut CacheState, idx: u64, rel: usize, buf: &mut [u8]) -> Option<usize> {
        let data = if idx == st.probe_idx
            && let Some(prefix) = &st.probe_prefix
            && rel < prefix.len()
        {
            Arc::clone(prefix)
        } else {
            self.take_from_cache(st, idx)?
        };
        self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
        Some(self.copy_cached(st, idx, data, rel, buf))
    }

    // HTTP-D45: return contiguous data up to the original demand boundary.
    // Never expand an urgent hint just to fill the caller's buffer.
    fn copy_cached(
        &self,
        st: &mut CacheState,
        mut idx: u64,
        mut data: Arc<[u8]>,
        mut rel: usize,
        buf: &mut [u8],
    ) -> usize {
        let mut copied = 0;
        let width = self.cfg.demand_width();
        loop {
            copied += copy_from_block(&data, rel, &mut buf[copied..]);
            if copied == buf.len()
                || idx % width == width - 1
                || data.len() < self.cfg.granule() as usize
            {
                return copied;
            }
            idx += 1;
            rel = 0;
            let Some(next) = self.take_from_cache(st, idx) else {
                return copied;
            };
            data = next;
        }
    }

    fn take_from_cache(&self, st: &mut CacheState, block_idx: u64) -> Option<Arc<[u8]>> {
        if let Some(entry) = st.pinned.get(&block_idx) {
            let data = Arc::clone(&entry.data);
            // HTTP-D07: if a seek has occurred since this block was pinned, unpin it
            // into the normal LRU cache now that the seek has used it.
            if st.seek_count > entry.pinned_at_seek
                && let Some(removed) = st.pinned.remove(&block_idx)
            {
                st.pinned_bytes = st.pinned_bytes.saturating_sub(removed.data.len());
                st.insert_lru(block_idx, removed.data, self.cfg.slots(), &self.stats);
            }
            return Some(data);
        }
        if let Some(entry) = st.lru.get_mut(&block_idx) {
            st.clock += 1;
            entry.last_used = st.clock;
            return Some(Arc::clone(&entry.data));
        }
        None
    }

    /// Handles `TransportHint::WillRead` (HTTP-D06).
    pub(crate) fn hint_will_read(&self, offset: u64, len: u64, priority: HintPriority) {
        if len == 0 || self.cancel.is_cancelled() {
            return;
        }
        let block_size = self.cfg.granule();
        let pieces = self.cfg.pieces();
        let first_block = offset / block_size / pieces;
        let last_block = offset.saturating_add(len - 1) / block_size / pieces;
        let max_blocks = u64::from(self.cfg.max_prefetch_blocks.max(1));
        let first_prio = match priority {
            HintPriority::Now => Priority::High,
            HintPriority::Soon => Priority::Soon,
        };
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.expire_tail();
        let last = st
            .total_size
            .map_or(u64::MAX, |n| n.saturating_sub(1) / block_size);
        if pieces > 1 && (priority == HintPriority::Now || len <= 256 * 1024) {
            let first = offset / block_size;
            let end = (offset.saturating_add(len - 1) / block_size)
                .min(last)
                .min(first.saturating_add(max_blocks * pieces - 1));
            if priority == HintPriority::Soon && first <= end {
                for block in first / pieces..=end / pieces {
                    st.completion.remember(block, pieces);
                }
            }
            st.enqueue_range(first, end, first_prio, false);
            if len <= crate::SIDE_LIMIT {
                st.remember_hint(first, end, offset);
            }
            self.scale_workers(&st);
            cv.notify_all();
            return;
        }
        for (queued, idx) in (first_block..=last_block).enumerate() {
            if queued as u64 >= max_blocks {
                break;
            }
            if let Some(total) = st.total_size
                && idx * pieces * block_size >= total
            {
                break;
            }
            let prio = if queued == 0 {
                first_prio
            } else {
                Priority::Soon
            };
            st.enqueue_range(
                idx * pieces,
                (idx * pieces).saturating_add(pieces - 1).min(last),
                prio,
                false,
            );
            if len <= crate::SIDE_LIMIT {
                let first = (idx * pieces).max(offset / block_size);
                let end = (idx * pieces)
                    .saturating_add(pieces - 1)
                    .min(last)
                    .min(offset.saturating_add(len - 1) / block_size);
                st.remember_hint(first, end, offset);
            }
        }
        self.scale_workers(&st);
        cv.notify_all();
    }

    /// Handles `TransportHint::IndexAt` (HTTP-D07).
    pub(crate) fn hint_index_at(&self, offset: u64, len: u64) {
        if len == 0 || self.cancel.is_cancelled() {
            return;
        }
        let block_size = self.cfg.granule();
        let pieces = self.cfg.pieces();
        let width = self.cfg.demand_width();
        let index_first = offset / block_size / width * width;
        let index_last =
            (offset.saturating_add(len - 1) / block_size / width * width).saturating_add(width - 1);
        let first_block = offset / block_size / pieces;
        let last_block = offset.saturating_add(len - 1) / block_size / pieces;
        let max_pin_blocks = (MAX_PINNED_BYTES as u64 / u64::from(self.cfg.block_size)).max(1);
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.expire_tail();
        // A small cold index can straddle a logical boundary. Pin it in
        // one response so a demand for its footer joins the same flight.
        if !st.steady
            && pieces > 1
            && len <= u64::from(self.cfg.block_size)
            && last_block - first_block < max_pin_blocks
        {
            let first = index_first;
            let mut last = index_last;
            if let Some(total) = st.total_size {
                last = last.min(total.saturating_sub(1) / block_size);
            }
            st.enqueue_range(first, last, Priority::High, true);
            self.scale_workers(&st);
            cv.notify_all();
            return;
        }
        for (count, idx) in (first_block..=last_block).enumerate() {
            if count as u64 >= max_pin_blocks {
                break;
            }
            if let Some(total) = st.total_size
                && idx * pieces * block_size >= total
            {
                break;
            }
            let mut first = idx * pieces;
            let mut last = first.saturating_add(pieces - 1);
            if !st.steady {
                first = first.max(index_first);
                last = last.min(index_last);
            }
            if let Some(total) = st.total_size {
                last = last.min(total.saturating_sub(1) / block_size);
            }
            st.enqueue_range(first, last, Priority::High, true);
        }
        self.scale_workers(&st);
        cv.notify_all();
    }

    /// Handles `TransportHint::SeekTarget` (HTTP-D08, HTTP-D18).
    pub(crate) fn hint_seek_target(&self, offset: u64, len: u64) {
        let block_size = self.cfg.granule();
        let pieces = self.cfg.pieces();
        let target_range = if len > 0 {
            let first = offset / block_size;
            let last = offset.saturating_add(len - 1) / block_size;
            Some((first, last))
        } else {
            None
        };

        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.opening = None;

        st.completion.clear();
        // HTTP-D18: reset sequential detector and cancel all queued non-demand fetches
        // (including stale WillRead(Now) from before the seek).
        st.steady = true;
        st.last_demand_block = None;
        st.queues[Priority::High as usize].retain(|item| item.pin);
        st.queues[Priority::Prefetch as usize].clear();
        st.queues[Priority::Soon as usize].clear();

        // HTTP-D18: only unfinished granules count toward target overlap.
        st.abort_unneeded(|idx, entry| {
            !entry.speculative || target_range.is_some_and(|(a, b)| (a..=b).contains(&idx))
        });

        // Age pinned IndexAt entries: evict any that have survived 2 seeks (HTTP-D07).
        st.seek_count += 1;
        let current_seek = st.seek_count;
        let mut freed = 0usize;
        st.pinned.retain(|_, entry| {
            if current_seek.saturating_sub(entry.pinned_at_seek) >= 2 {
                freed += entry.data.len();
                false
            } else {
                true
            }
        });
        st.pinned_bytes = st.pinned_bytes.saturating_sub(freed);
        st.update_cached_bytes_stat(&self.stats);

        if let Some((first, end)) = target_range
            && !self.cancel.is_cancelled()
        {
            let max_blocks = u64::from(self.cfg.max_prefetch_blocks.max(1));
            // HTTP-D08: a bounded sample window can straddle a logical block.
            // Queue it atomically so demand joins one response across the boundary.
            if pieces > 1 {
                let last = st
                    .total_size
                    .map_or(end, |n| end.min(n.saturating_sub(1) / block_size));
                st.enqueue_range(
                    first,
                    last.min(first.saturating_add(max_blocks * pieces - 1)),
                    Priority::High,
                    false,
                );
                self.scale_workers(&st);
                cv.notify_all();
                return;
            }
            for (i, idx) in (first..=end).enumerate() {
                if i as u64 >= max_blocks {
                    break;
                }
                if let Some(total) = st.total_size
                    && idx * pieces * block_size >= total
                {
                    break;
                }
                let last = st
                    .total_size
                    .map_or(u64::MAX, |n| n.saturating_sub(1) / block_size);
                st.enqueue_range(
                    idx * pieces,
                    (idx * pieces).saturating_add(pieces - 1).min(last),
                    Priority::High,
                    false,
                );
            }
        }
        self.scale_workers(&st);
        cv.notify_all();
    }

    // HTTP-D48. Check coverage and cancel obsolete work under one lock.
    pub(crate) fn read_or_start(
        &self,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<Option<usize>, IoError> {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.expire_opening(&self.cfg, &self.stats);
        let size = self.cfg.granule();
        let idx = offset / size;
        if let Some(n) = self.cached(&mut st, idx, (offset % size) as usize, buf) {
            return Ok(Some(n));
        }
        if st
            .opening
            .as_ref()
            .is_some_and(|o| (o.pos..o.end).contains(&offset))
            || st
                .in_flight
                .get(&idx)
                .is_some_and(|e| !e.abort.load(Ordering::Acquire))
            || st
                .queues
                .iter()
                .flatten()
                .any(|q| q.contains(idx) && (!q.speculative || q.demanded.contains(&idx)))
        {
            drop(st);
            return self.read_demand(offset, buf, Demand::Covered).map(Some);
        }
        st.steady = true;
        cancel_obsolete_in_state(&mut st);
        cv.notify_all();
        Ok(None)
    }

    /// Keeps side hints and returns the first byte offset
    /// `>= handoff_start` that is not already cached (HTTP-D28).
    pub(crate) fn prepare_sequential(&self, handoff_start: u64) -> u64 {
        let block_size = self.cfg.granule();
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());

        let start = Self::stream_start(&st, handoff_start, block_size);
        // HTTP-D60. Leave a pending response that covers the suffix in charge.
        if self.cfg.auto_sequential
            && let Some(total) = st.total_size
            && (start / block_size..total.div_ceil(block_size)).all(|idx| {
                st.has_block(idx)
                    || st
                        .in_flight
                        .get(&idx)
                        .is_some_and(|e| !e.abort.load(Ordering::Acquire))
            })
        {
            return total;
        }
        st.steady = true;
        st.retain_side_hints(start);
        start
    }

    fn stream_start(st: &CacheState, handoff_start: u64, block_size: u64) -> u64 {
        if let Some(total) = st.total_size
            && handoff_start >= total
        {
            return total;
        }

        let mut block_idx = handoff_start / block_size;
        let mut end = handoff_start;
        while st.has_block(block_idx) {
            block_idx = block_idx.saturating_add(1);
            let next_end = block_idx.saturating_mul(block_size);
            if let Some(total) = st.total_size
                && next_end >= total
            {
                return total;
            }
            end = next_end;
        }
        if block_idx == st.probe_idx
            && let Some(prefix) = &st.probe_prefix
        {
            end = end.max(block_idx * block_size + prefix.len() as u64);
        }
        end
    }
}

impl Drop for BlockCache {
    fn drop(&mut self) {
        let tail_worker = {
            let (lock, cv) = &*self.state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            if self.cancel.shared {
                st.clear_cached_blocks(&self.stats);
            }
            for q in &mut st.queues {
                q.clear();
            }
            for entry in st.in_flight.values() {
                entry.abort.store(true, Ordering::Release);
            }
            cv.notify_all();
            st.tail_worker.take()
        };
        if self.cancel.shared {
            return;
        }
        self.workers.join();
        if let Some(worker) = tail_worker {
            let _ = worker.join();
        }
    }
}

fn cancel_obsolete_in_state(st: &mut CacheState) {
    st.completion.clear();
    st.opening = None;
    st.last_demand_block = None;
    st.queues[Priority::Demand as usize].retain(|item| item.pin);
    st.queues[Priority::High as usize].retain(|item| item.pin);
    st.queues[Priority::Soon as usize].clear();
    st.queues[Priority::Prefetch as usize].clear();
    st.abort_unneeded(|_, entry| entry.pin);
}

fn copy_from_block(data: &[u8], rel: usize, buf: &mut [u8]) -> usize {
    if rel >= data.len() {
        return 0;
    }
    let n = buf.len().min(data.len() - rel);
    buf[..n].copy_from_slice(&data[rel..rel + n]);
    n
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    agent: ureq::Agent,
    cfg: Arc<HttpConfig>,
    state: Arc<(Mutex<CacheState>, Condvar)>,
    validator: Arc<Validator>,
    auth_coord: Arc<AuthCoordinator>,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    urgent_only: bool,
) {
    let (lock, cv) = &*state;
    let block_size = cfg.granule();
    let max_blocks = cfg.slots();

    loop {
        let (item, block_abort, total_size) = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                st.expire_opening(&cfg, &stats);
                if st.shutdown || cancel.is_cancelled() {
                    st.opening = None;
                    return;
                }
                if !urgent_only {
                    st.queue_completion(&cfg);
                }
                if let Some((item, abort)) = st.pop_next(urgent_only) {
                    break (item, abort, st.total_size);
                }
                let (new_st, _) = cv
                    .wait_timeout(st, Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                st = new_st;
            }
        };

        let first_block = item.block_idx;
        let block_count = item.block_count.max(1);
        let end_block = first_block.saturating_add(block_count);
        let start = first_block * block_size;
        let span_end_excl = end_block.saturating_mul(block_size);
        let end = match total_size {
            Some(total) if start >= total => {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                for idx in first_block..end_block {
                    st.in_flight.remove(&idx);
                }
                st.insert_lru(first_block, Arc::from(Vec::new()), max_blocks, &stats);
                cv.notify_all();
                continue;
            }
            Some(total) => span_end_excl.min(total) - 1,
            None => span_end_excl - 1,
        };

        if cfg.auto_sequential {
            crate::probe::watch_stop(block_abort.clone());
        }
        let (next_block, res) = fetch_span_with_short_retry(
            &agent,
            &cfg,
            first_block,
            block_count,
            start,
            end,
            total_size,
            block_size as usize,
            max_blocks,
            &state,
            &validator,
            &auth_coord,
            &stats,
            &cancel,
            &block_abort,
        );

        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return;
        }
        let mut undelivered: Vec<(u64, bool)> = Vec::new();
        for idx in next_block..end_block {
            let entry = st.in_flight.remove(&idx);
            let pin = entry.as_ref().map_or(item.pin, |e| e.pin);
            undelivered.push((idx, pin));
        }
        let aborted = block_abort.load(Ordering::Acquire);
        match res {
            Ok(new_total) => {
                if let Some(t) = new_total {
                    st.total_size = Some(t);
                }
                // HTTP-D33: after continuations, only EOF leaves blocks undelivered. Store the
                // undelivered blocks as empty so readers waiting on them see `Ok(0)` instead of
                // waiting forever (HTTP-D32; same as a short single block at EOF).
                for (idx, pin) in undelivered {
                    let arc_data: Arc<[u8]> = Arc::from(Vec::new());
                    if pin {
                        st.insert_pinned(idx, arc_data, max_blocks, &stats);
                    } else {
                        st.insert_lru(idx, arc_data, max_blocks, &stats);
                    }
                }
            }
            Err(_) if aborted => {
                // Fetch was aborted by a SeekTarget or Interrupter; do not record an error.
            }
            Err(err) if err.kind == HttpErrorKind::Aborted && !cancel.is_cancelled() => {
                // The fetch stopped on its abort flag (SeekTarget, Sequential handoff or an
                // interrupt, HTTP-D28/HTTP-D30), but a reader re-demanded a block before this
                // result was recorded and `enqueue` cleared the flag. That is not a transfer
                // failure: never hand `Aborted` to the new reader; fetch undelivered blocks again.
                for (idx, pin) in undelivered {
                    st.enqueue(idx, Priority::Demand, pin);
                }
            }
            Err(err) => {
                if err.kind == HttpErrorKind::SourceChanged {
                    // HTTP-D21: never mix bytes from two versions; drop old cached blocks.
                    st.clear_cached_blocks(&stats);
                }
                for (idx, _) in undelivered {
                    st.errors.insert(idx, err.clone());
                }
            }
        }
        cv.notify_all();
    }
}

/// Inserts a completed block into the cache and wakes waiting readers (HTTP-D32).
fn deliver_block(
    state: &(Mutex<CacheState>, Condvar),
    block_idx: u64,
    data: &[u8],
    granule: usize,
    known_total: Option<u64>,
    max_blocks: usize,
    stats: &StatsInner,
) {
    let (lock, cv) = state;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    if st.shutdown {
        return;
    }
    if let Some(t) = known_total {
        st.total_size = Some(t);
    }
    for (i, chunk) in data.chunks(granule).enumerate() {
        let idx = block_idx + i as u64;
        if st.in_flight.remove(&idx).is_some_and(|entry| entry.pin) {
            st.insert_pinned(idx, Arc::from(chunk), max_blocks, stats);
        } else {
            st.insert_lru(idx, Arc::from(chunk), max_blocks, stats);
        }
    }
    cv.notify_all();
}

/// Fetches `[start, end]` inclusive covering `block_count` contiguous blocks starting at
/// `first_block`, delivering each block into the cache as soon as its bytes complete, and
/// retrying on short/truncated body at the next missing byte (HTTP-D14, HTTP-D20, HTTP-D21,
/// HTTP-D31, HTTP-D32).
///
/// Returns `(next_undelivered_block, result)`.
#[allow(clippy::too_many_arguments)]
fn fetch_span_with_short_retry(
    agent: &ureq::Agent,
    cfg: &HttpConfig,
    first_block: u64,
    block_count: u64,
    start: u64,
    end: u64,
    mut known_total: Option<u64>,
    block_size: usize,
    max_blocks: usize,
    state: &(Mutex<CacheState>, Condvar),
    validator: &Validator,
    auth_coord: &AuthCoordinator,
    stats: &Arc<StatsInner>,
    cancel: &Arc<CancelInner>,
    block_abort: &AtomicBool,
) -> (u64, Result<Option<u64>, HttpFailure>) {
    let mut window = crate::retry::RetryWindow::default();
    let end_block = first_block.saturating_add(block_count);
    // Publish complete demand units atomically, or the shorter remainder
    // at either edge of a bounded urgent response (HTTP-D45).
    let width = cfg.demand_width();
    let mut next_block = first_block;
    let mut block_buf = Vec::with_capacity(block_size.min((end - start + 1) as usize));
    // HTTP-D36: preserve a non-aligned probe suffix across retries. The
    // worker publishes the assembled granule only after validating its fill.
    {
        let st = state.0.lock().unwrap_or_else(|e| e.into_inner());
        if first_block == st.probe_idx
            && let Some(prefix) = &st.probe_prefix
        {
            block_buf.extend_from_slice(prefix);
        }
    }
    let mut prefix_len = block_buf.len();
    let mut cur_start = start + prefix_len as u64;
    let mut continuing = false;
    let mut continuations = 0;

    let truncated = |block, at| {
        (
            block,
            Err(HttpFailure::from_kind(HttpErrorKind::Truncated { at })),
        )
    };

    loop {
        if cancel.is_cancelled() || block_abort.load(Ordering::Acquire) {
            if block_abort.load(Ordering::Acquire) && !block_buf.is_empty() {
                stats
                    .interrupted_bytes
                    .fetch_add((block_buf.len() - prefix_len) as u64, Ordering::Relaxed);
            }
            return (
                next_block,
                Err(HttpFailure::from_kind(HttpErrorKind::Aborted)),
            );
        }
        // HTTP-D41: lend the reader without holding the cache lock during I/O.
        let borrowed = if cfg.reuse_open_response {
            let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
            st.expire_opening(cfg, stats);
            st.opening
                .as_mut()
                .filter(|o| o.pos == cur_start)
                .and_then(|o| {
                    let reader = o.reader.take()?;
                    // A demand joining this span is still adjacent.
                    o.pos = end.min(o.end - 1);
                    Some((reader, o.end - cur_start))
                })
        } else {
            None
        };
        let reused = borrowed.is_some();
        let (reader, expected_len): (BodyReader, Option<u64>) =
            if let Some((reader, left)) = borrowed {
                (reader, Some(left))
            } else {
                let range_hdr = format!("bytes={cur_start}-{end}");
                let resp = match get_with_retry(
                    agent,
                    cfg,
                    Some(&range_hdr),
                    validator.if_range.as_deref(),
                    auth_coord,
                    stats,
                    cancel,
                    Some(block_abort),
                    &mut window,
                    false,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        let Some(total) = validator.eof_total(&e, cur_start) else {
                            return (next_block, Err(e));
                        };
                        known_total = Some(total);
                        break;
                    }
                };
                let status = resp.status().as_u16();

                // HTTP-D21: check validator (200 on Range or changed strong ETag => SourceChanged).
                if !validator.matches_range_response(status, resp.headers()) {
                    return (
                        next_block,
                        Err(HttpFailure::from_kind(HttpErrorKind::SourceChanged)),
                    );
                }

                let mut expected_len: Option<u64> = resp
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
                    if cr.0 != cur_start {
                        return (
                            next_block,
                            Err(HttpFailure::from_kind(if continuing {
                                HttpErrorKind::Truncated { at: cur_start }
                            } else {
                                HttpErrorKind::UnexpectedRange
                            })),
                        );
                    }
                    if let Some(total) = cr.2 {
                        // Another worker may have learned the length since HTTP-D21 validation.
                        if *validator.total_size.get_or_init(|| total) != total {
                            return (
                                next_block,
                                Err(HttpFailure::from_kind(HttpErrorKind::SourceChanged)),
                            );
                        }
                        known_total = Some(total);
                    }
                    let range_len = cr.1.saturating_sub(cr.0).saturating_add(1);
                    expected_len = Some(expected_len.map_or(range_len, |cl| cl.min(range_len)));
                }

                (Box::new(resp.into_body().into_reader()), expected_len)
            };
        let mut reader = Some(reader);
        let max_want = (end - cur_start + 1) as usize;
        let mut chunk = [0u8; 32 * 1024];
        let mut got_this_req = 0u64;
        let mut io_failed = false;

        while (got_this_req as usize) < max_want {
            if cancel.is_cancelled() || block_abort.load(Ordering::Acquire) {
                if block_abort.load(Ordering::Acquire) && !block_buf.is_empty() {
                    stats
                        .interrupted_bytes
                        .fetch_add((block_buf.len() - prefix_len) as u64, Ordering::Relaxed);
                }
                return (
                    next_block,
                    Err(HttpFailure::from_kind(HttpErrorKind::Aborted)),
                );
            }
            let want = (max_want - got_this_req as usize).min(chunk.len());
            match reader
                .as_mut()
                .map_or(Ok(0), |r| stats.download(|| r.read(&mut chunk[..want])))
            {
                Ok(0) => break,
                Ok(n) => {
                    got_this_req += n as u64;
                    stats.bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                    stats.delivered.store(true, Ordering::Release);
                    window.progress(&cfg.retry, n as u64);
                    // Publish the cursor before waking a waiter on the final granule.
                    if reused && got_this_req as usize == max_want {
                        let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(o) = &mut st.opening {
                            o.pos = cur_start + got_this_req;
                            if o.pos < o.end {
                                o.reader = reader.take();
                                o.idle_since = Instant::now();
                            } else {
                                st.opening = None;
                            }
                        }
                    }
                    // HTTP-D60. Release a completed tail before waking a resume read.
                    if cfg.auto_sequential && known_total == Some(cur_start + got_this_req) {
                        drop(reader.take());
                    }
                    let mut rem = &chunk[..n];
                    while !rem.is_empty() && next_block < end_block {
                        let pieces = (width - next_block % width).min(end_block - next_block);
                        let batch = pieces as usize * block_size;
                        let need = batch - block_buf.len();
                        let take = rem.len().min(need);
                        block_buf.extend_from_slice(&rem[..take]);
                        rem = &rem[take..];
                        if block_buf.len() == batch {
                            if cancel.is_cancelled() || block_abort.load(Ordering::Acquire) {
                                if block_abort.load(Ordering::Acquire) {
                                    stats.interrupted_bytes.fetch_add(
                                        (block_buf.len() - prefix_len + rem.len()) as u64,
                                        Ordering::Relaxed,
                                    );
                                }
                                return (
                                    next_block,
                                    Err(HttpFailure::from_kind(HttpErrorKind::Aborted)),
                                );
                            }
                            prefix_len = 0;

                            deliver_block(
                                state,
                                next_block,
                                &block_buf,
                                block_size,
                                known_total,
                                max_blocks,
                                stats,
                            );
                            next_block += pieces;
                            block_buf.clear();
                        }
                    }
                }
                Err(_) => {
                    io_failed = true;
                    break;
                }
            }
        }

        if reused && reader.is_some() {
            state.0.lock().unwrap_or_else(|e| e.into_inner()).opening = None;
        }
        cur_start += got_this_req;

        let short = match expected_len {
            Some(exp) => got_this_req < exp && (cur_start <= end),
            None => io_failed && (cur_start <= end),
        };

        // HTTP-D33: keep the partial block across clean, capped responses.
        if continuing && got_this_req == 0 {
            return truncated(next_block, cur_start);
        }
        if !short && !io_failed {
            if cur_start <= end && known_total.is_some_and(|total| cur_start < total) {
                if got_this_req == 0
                    || continuations
                        >= (end / u64::from(cfg.block_size) - start / u64::from(cfg.block_size) + 1)
                            .saturating_mul(crate::http::CONTINUATIONS_PER_BLOCK)
                {
                    return truncated(next_block, cur_start);
                }
                continuing = true;
                continuations += 1;
                continue;
            }
            break;
        }

        // HTTP-D14, HTTP-D20: short/truncated body or mid-body error is transient; retry at offset.
        continuing = false;
        if let Err(e) = window.wait(&cfg.retry, stats, cancel, Some(block_abort), None, None) {
            if block_abort.load(Ordering::Acquire) && !block_buf.is_empty() {
                stats
                    .interrupted_bytes
                    .fetch_add((block_buf.len() - prefix_len) as u64, Ordering::Relaxed);
            }
            return (next_block, Err(e));
        }
    }

    if !block_buf.is_empty() && next_block < end_block {
        if cancel.is_cancelled() || block_abort.load(Ordering::Acquire) {
            if block_abort.load(Ordering::Acquire) {
                stats
                    .interrupted_bytes
                    .fetch_add((block_buf.len() - prefix_len) as u64, Ordering::Relaxed);
            }
            return (
                next_block,
                Err(HttpFailure::from_kind(HttpErrorKind::Aborted)),
            );
        }

        let pieces = block_buf.len().div_ceil(block_size);
        deliver_block(
            state,
            next_block,
            &block_buf,
            block_size,
            known_total,
            max_blocks,
            stats,
        );
        next_block += pieces as u64;
    }
    (next_block, Ok(known_total))
}

#[cfg(test)]
mod tests {
    //! Crate-internal tests for queue and span bookkeeping that the public `HttpSource` API
    //! cannot reach: a read holds `&mut` access while its span is queued (HTTP-D32). The
    //! caches here have no worker threads; the test itself plays the worker.

    use super::*;

    const BS: u32 = 100;

    fn cfg() -> HttpConfig {
        let mut cfg = HttpConfig::new("http://unused.invalid/");
        cfg.block_size = BS;
        cfg.cache_blocks = 16;
        cfg.max_prefetch_blocks = 8;
        cfg.prefetch_blocks = 2;
        cfg
    }

    fn state(total_size: Option<u64>) -> CacheState {
        CacheState {
            opening: None,
            completion: Default::default(),
            probe_idx: 0,
            steady: false,
            cold_width: 1,
            probe_prefix: None,
            lru: HashMap::new(),
            pinned: HashMap::new(),
            pinned_bytes: 0,
            in_flight: HashMap::new(),
            tail: None,
            tail_worker: None,
            errors: HashMap::new(),
            queues: [
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
            ],
            clock: 0,
            last_demand_block: None,
            seek_count: 0,
            total_size,
            shutdown: false,
        }
    }

    /// A `BlockCache` without fetch workers, so tests drive its state by hand.
    fn bare_cache(cfg: HttpConfig, st: CacheState) -> BlockCache {
        BlockCache {
            cfg: Arc::new(cfg),
            state: Arc::new((Mutex::new(st), Condvar::new())),
            stats: Arc::new(StatsInner::default()),
            cancel: Arc::new(CancelInner::new()),
            interrupter: Arc::new(InterruptInner::new()),
            workers: Workers::default(),
        }
    }

    fn block(len: usize) -> Arc<[u8]> {
        Arc::from(vec![7u8; len])
    }

    fn cache_block(st: &mut CacheState, idx: u64) {
        st.insert_lru(idx, block(BS as usize), 64, &StatsInner::default());
    }

    fn mark_in_flight(st: &mut CacheState, idx: u64) {
        st.in_flight.insert(
            idx,
            InFlightEntry {
                hints: HintStarts::default(),
                urgent: false,
                pin: false,
                speculative: false,
                span: false,
                abort: Arc::new(AtomicBool::new(false)),
            },
        );
    }

    fn queued(st: &CacheState, prio: Priority) -> Vec<(u64, u64, bool, bool)> {
        st.queues[prio as usize]
            .iter()
            .map(|i| (i.block_idx, i.block_count, i.pin, i.speculative))
            .collect()
    }

    fn popped(st: &mut CacheState) -> Option<(u64, u64)> {
        st.pop_next(false)
            .map(|(i, _)| (i.block_idx, i.block_count))
    }

    #[test]
    fn seek_keeps_shared_now_response_covering_target() {
        let mut st = state(None);
        st.enqueue_range(1, 3, Priority::High, false);
        let (_, shared) = st.pop_next(false).unwrap();
        st.enqueue(4, Priority::High, false);
        let (_, other) = st.pop_next(false).unwrap();
        let cache = bare_cache(cfg(), st);
        cache.hint_seek_target(2 * u64::from(BS), 1);
        assert!(!shared.load(Ordering::Acquire));
        assert!(other.load(Ordering::Acquire));
    }

    #[test]
    fn seek_matches_only_unfinished_granules() {
        let mut cfg = cfg();
        cfg.open_granule_bytes = 10;
        let mut st = state(None);
        st.enqueue_range(1, 3, Priority::High, false);
        let (_, shared) = st.pop_next(false).unwrap();
        st.enqueue(1, Priority::Demand, false);
        let cache = bare_cache(cfg, st);

        // HTTP-D18: a pending demand protects the entire response.
        cache.hint_seek_target(40, 1);
        assert!(!shared.load(Ordering::Acquire));
        deliver_block(&cache.state, 1, &[7; 10], 10, None, 64, &cache.stats);

        // HTTP-D08: one byte in granule 2 keeps both remaining granules.
        cache.hint_seek_target(19, 2);
        assert!(!shared.load(Ordering::Acquire));
        assert!(
            cache
                .state
                .0
                .lock()
                .unwrap()
                .queues
                .iter()
                .all(VecDeque::is_empty)
        );

        // Only the delivered granule overlaps now, in the same logical block.
        cache.hint_seek_target(19, 1);
        assert!(shared.load(Ordering::Acquire));
        let mut st = cache.state.0.lock().unwrap();
        st.enqueue(3, Priority::Demand, false);
        assert!(!shared.load(Ordering::Acquire));
        assert!(!st.in_flight[&3].speculative);
    }

    #[test]
    fn seek_releases_tail_after_queued_or_in_flight_demand() {
        for queued in [true, false] {
            let mut cfg = cfg();
            cfg.open_granule_bytes = 10;
            let cache = bare_cache(cfg, state(None));
            cache.hint_seek_target(10, 30);
            let shared = {
                let mut st = cache.state.0.lock().unwrap();
                if queued {
                    st.enqueue(1, Priority::Demand, false);
                }
                let (_, shared) = st.pop_next(false).unwrap();
                if !queued {
                    st.enqueue(1, Priority::Demand, false);
                }
                shared
            };
            cache.hint_seek_target(40, 1);
            assert!(!shared.load(Ordering::Acquire));
            deliver_block(&cache.state, 1, &[7; 10], 10, None, 64, &cache.stats);
            cache.hint_seek_target(40, 1);
            assert!(shared.load(Ordering::Acquire), "queued={queued}");
        }
    }

    #[test]
    fn seek_keeps_each_queued_demand_until_delivery() {
        let mut cfg = cfg();
        cfg.open_granule_bytes = 10;
        let cache = bare_cache(cfg, state(None));
        cache.hint_seek_target(0, 40);
        {
            let mut st = cache.state.0.lock().unwrap();
            st.enqueue(1, Priority::Demand, false);
            st.enqueue(2, Priority::Demand, false);
            cache_block(&mut st, 0);
        }
        cache.hint_seek_target(40, 1);
        cache.prepare_sequential(40);
        let shared = {
            let mut st = cache.state.0.lock().unwrap();
            let (item, shared) = st.pop_next(false).unwrap();
            assert_eq!((item.block_idx, item.block_count), (1, 3));
            assert!(!st.in_flight[&1].speculative);
            assert!(!st.in_flight[&2].speculative);
            assert!(st.in_flight[&3].speculative);
            shared
        };
        deliver_block(&cache.state, 1, &[7; 10], 10, None, 64, &cache.stats);
        cache.hint_seek_target(40, 1);
        assert!(!shared.load(Ordering::Acquire));
        deliver_block(&cache.state, 2, &[7; 10], 10, None, 64, &cache.stats);
        cache.hint_seek_target(40, 1);
        assert!(shared.load(Ordering::Acquire));
    }

    #[test]
    fn empty_seek_only_keeps_required_flights() {
        let mut cfg = cfg();
        cfg.open_granule_bytes = 10;
        let mut st = state(None);
        st.enqueue_range(1, 3, Priority::High, false);
        let (_, pinned) = st.pop_next(false).unwrap();
        st.enqueue(2, Priority::High, true);
        st.enqueue(4, Priority::High, false);
        let (_, stale) = st.pop_next(false).unwrap();
        let cache = bare_cache(cfg, st);
        cache.hint_seek_target(40, 0);
        assert!(!pinned.load(Ordering::Acquire));
        assert!(stale.load(Ordering::Acquire));
        assert!(
            cache
                .state
                .0
                .lock()
                .unwrap()
                .queues
                .iter()
                .all(VecDeque::is_empty)
        );
    }

    #[test]
    fn interrupt_preserves_a_shared_response_with_a_pin() {
        let mut st = state(None);
        st.enqueue_range(1, 3, Priority::Soon, false);
        let (_, shared) = st.pop_next(false).unwrap();
        st.enqueue(2, Priority::High, true);
        st.enqueue(4, Priority::Demand, false);
        let (_, other) = st.pop_next(false).unwrap();
        cancel_obsolete_in_state(&mut st);
        assert!(!shared.load(Ordering::Acquire));
        assert!(other.load(Ordering::Acquire));
    }

    #[test]
    fn urgent_flights_hold_back_both_speculative_queues() {
        for (priority, pin) in [
            (Priority::Demand, false),
            (Priority::High, false),
            (Priority::High, true),
        ] {
            let mut st = state(None);
            st.enqueue(5, Priority::Soon, false);
            st.enqueue(6, Priority::Prefetch, false);
            st.enqueue_range(1, 3, priority, pin);
            assert_eq!(popped(&mut st), Some((1, 3)));
            st.in_flight.remove(&1);
            assert_eq!(popped(&mut st), None);
            st.enqueue(9, Priority::Demand, false);
            assert_eq!(popped(&mut st), Some((9, 1)));
            st.in_flight.clear();
            assert_eq!(popped(&mut st), Some((5, 1)));
            assert_eq!(popped(&mut st), Some((6, 1)));
        }
    }

    #[test]
    fn enqueue_inside_queued_span_leaves_span_alone() {
        let mut st = state(None);
        st.enqueue_span(2, 3);
        // A pinned High request for a block inside a Demand span must not mark the span
        // pinned nor queue a second fetch of the block.
        st.enqueue(3, Priority::High, true);
        st.enqueue(4, Priority::Prefetch, false);
        assert_eq!(queued(&st, Priority::Demand), vec![(2, 3, false, false)]);
        assert!(queued(&st, Priority::High).is_empty());
        assert!(queued(&st, Priority::Prefetch).is_empty());
        assert!(st.is_queued_in_span(2) && st.is_queued_in_span(4));
        assert!(!st.is_queued_in_span(1) && !st.is_queued_in_span(5));
    }

    #[test]
    fn enqueue_lower_priority_updates_single_queued_block() {
        let mut st = state(None);
        st.enqueue(5, Priority::High, false);
        assert_eq!(queued(&st, Priority::High), vec![(5, 1, false, true)]);
        // Same block at a lower priority with a pin: stays at High, gains the pin and loses
        // its speculative flag.
        st.enqueue(5, Priority::Prefetch, true);
        assert_eq!(queued(&st, Priority::High), vec![(5, 1, true, false)]);
        assert!(queued(&st, Priority::Prefetch).is_empty());
    }

    #[test]
    fn single_block_queue_does_not_count_as_span() {
        let mut st = state(None);
        st.enqueue(1, Priority::Demand, false);
        assert!(!st.is_queued_in_span(1));
    }

    #[test]
    fn enqueue_span_drops_covered_single_blocks_only() {
        let mut st = state(None);
        st.enqueue(0, Priority::Soon, false);
        st.enqueue(1, Priority::Soon, false);
        st.enqueue(3, Priority::Soon, false);
        st.enqueue(4, Priority::Soon, false);
        st.enqueue(2, Priority::High, true);
        st.enqueue_span(1, 3);
        // 1 and 3 are covered and dropped; 0 and 4 lie outside; pinned 2 stays queued.
        assert_eq!(
            queued(&st, Priority::Soon),
            vec![(0, 1, false, true), (4, 1, false, true)]
        );
        assert_eq!(queued(&st, Priority::High), vec![(2, 1, true, false)]);
        assert_eq!(queued(&st, Priority::Demand), vec![(1, 3, false, false)]);
        // A new span whose range covers the start of a queued span keeps that span.
        st.enqueue_span(0, 2);
        assert_eq!(
            queued(&st, Priority::Demand),
            vec![(1, 3, false, false), (0, 2, false, false)]
        );
    }

    #[test]
    fn pop_single_block_skips_cached_and_in_flight() {
        let mut st = state(None);
        st.enqueue(1, Priority::Demand, false);
        st.enqueue(2, Priority::Demand, false);
        st.enqueue(3, Priority::Demand, false);
        mark_in_flight(&mut st, 1);
        cache_block(&mut st, 2);
        let (item, _) = st.pop_next(false).expect("block 3");
        assert_eq!((item.block_idx, item.block_count), (3, 1));
        // A single block is never recorded as part of a span.
        assert!(!st.in_flight[&3].span);
        assert_eq!(popped(&mut st), None);
    }

    #[test]
    fn pop_span_trims_cached_and_in_flight_front() {
        let mut st = state(None);
        st.enqueue_span(0, 5);
        cache_block(&mut st, 0);
        mark_in_flight(&mut st, 1);
        assert_eq!(popped(&mut st), Some((2, 3)));
        for idx in 2..5 {
            assert!(st.in_flight[&idx].span, "block {idx} marked as span");
        }
        assert!(!st.in_flight[&1].span);
        assert!(!st.in_flight.contains_key(&5));
    }

    #[test]
    fn trimmed_queued_demands_join_existing_or_new_flights() {
        let mut st = state(None);
        st.enqueue_range(0, 4, Priority::High, false);
        st.enqueue(2, Priority::Demand, false);
        st.enqueue(4, Priority::Demand, false);
        mark_in_flight(&mut st, 2);
        st.in_flight.get_mut(&2).unwrap().speculative = true;
        assert_eq!(popped(&mut st), Some((0, 2)));
        assert!(!st.in_flight[&2].speculative);
        assert_eq!(popped(&mut st), Some((4, 1)));
        assert!(!st.in_flight[&4].speculative);
    }

    #[test]
    fn pop_span_trims_in_flight_and_cached_back() {
        let mut st = state(None);
        st.enqueue_span(0, 6);
        mark_in_flight(&mut st, 2);
        cache_block(&mut st, 4);
        // Only the uncached prefix [0, 2) is taken; the rest of the span is dropped.
        assert_eq!(popped(&mut st), Some((0, 2)));
        assert_eq!(popped(&mut st), None);

        let mut st = state(None);
        st.enqueue_span(0, 3);
        cache_block(&mut st, 2);
        assert_eq!(popped(&mut st), Some((0, 2)));
    }

    #[test]
    fn pop_span_fully_covered_is_skipped() {
        let mut st = state(None);
        st.enqueue_span(0, 2);
        st.enqueue_span(4, 2);
        cache_block(&mut st, 0);
        mark_in_flight(&mut st, 1);
        // Blocks past a fully covered span must not leak into it.
        assert_eq!(popped(&mut st), Some((4, 2)));
        assert_eq!(popped(&mut st), None);
    }

    #[test]
    fn pop_span_untouched_takes_whole_range() {
        let mut st = state(None);
        st.enqueue_span(3, 4);
        assert_eq!(popped(&mut st), Some((3, 4)));
        assert_eq!(st.in_flight.len(), 4);
    }

    #[test]
    fn plan_demand_span_stops_at_queued_pin() {
        let cache = bare_cache(cfg(), state(Some(10 * u64::from(BS))));
        let (lock, _) = &*cache.state;
        let mut st = lock.lock().expect("lock");
        let bs = u64::from(BS);
        assert_eq!(cache.plan_demand_span(&st, 0, 0, 4 * bs as usize), 4);
        st.enqueue(2, Priority::High, true);
        assert_eq!(cache.plan_demand_span(&st, 0, 0, 4 * bs as usize), 2);
        // A queued but unpinned block does not stop the span (enqueue_span drops it).
        st.queues[Priority::High as usize].clear();
        st.enqueue(2, Priority::Soon, false);
        assert_eq!(cache.plan_demand_span(&st, 0, 0, 4 * bs as usize), 4);
    }

    #[test]
    fn plan_demand_span_stops_at_eof() {
        let bs = u64::from(BS);
        // Total size exactly two blocks: a long read spans two blocks, not three.
        let cache = bare_cache(cfg(), state(Some(2 * bs)));
        let (lock, _) = &*cache.state;
        let st = lock.lock().expect("lock");
        assert_eq!(cache.plan_demand_span(&st, 0, 0, 5 * bs as usize), 2);
        assert_eq!(cache.plan_demand_span(&st, 1, bs, 5 * bs as usize), 1);
    }

    #[test]
    fn handoff_keeps_small_side_hints_only() {
        const M: u64 = 1024 * 1024;
        for flying in [false, true] {
            let mut cfg = cfg();
            cfg.block_size = M as u32;
            cfg.open_granule_bytes = M as u32;
            let cache = bare_cache(cfg, state(None));
            cache.hint_will_read(M, 128 * 1024, HintPriority::Soon);
            cache.hint_will_read(4 * M, 4 * M, HintPriority::Soon);
            let mut flights = Vec::new();
            {
                let mut st = cache.state.0.lock().unwrap();
                st.enqueue(0, Priority::Prefetch, false);
                if flying {
                    while let Some((item, abort)) = st.pop_next(false) {
                        flights.push((item.block_idx, abort));
                    }
                }
            }
            cache.hint_will_read(9 * M, 1, HintPriority::Now);
            if flying {
                let (item, abort) = cache.state.0.lock().unwrap().pop_next(false).unwrap();
                flights.push((item.block_idx, abort));
                assert_eq!(flights.len(), 7);
            }
            cache.prepare_sequential(4 * M);
            let mut st = cache.state.0.lock().unwrap();
            if flying {
                for (first, abort) in flights {
                    assert_eq!(
                        abort.load(Ordering::Acquire),
                        ![64, 576].contains(&first),
                        "{first}"
                    );
                }
            } else {
                assert_eq!(popped(&mut st), Some((576, 1)));
                st.in_flight.remove(&576);
                assert_eq!(popped(&mut st), Some((64, 8)));
                assert_eq!(popped(&mut st), None);
            }
        }
    }

    #[test]
    fn handoff_keeps_a_shared_flight_until_side_granule_arrives() {
        let mut cfg = cfg();
        cfg.open_granule_bytes = 10;
        let cache = bare_cache(cfg, state(None));
        cache.hint_will_read(100, 3_000_000, HintPriority::Now);
        let abort = cache.state.0.lock().unwrap().pop_next(false).unwrap().1;
        cache.hint_will_read(100, 1, HintPriority::Soon);
        cache.prepare_sequential(110);
        assert!(!abort.load(Ordering::Acquire));
        deliver_block(&cache.state, 10, &[7; 10], 10, None, 64, &cache.stats);
        cache.prepare_sequential(110);
        assert!(abort.load(Ordering::Acquire));
    }

    #[test]
    fn prepare_sequential_probe_prefix_edges() {
        let mut st = state(Some(1000));
        st.probe_prefix = Some(block(40));
        let cache = bare_cache(cfg(), st);
        // Inside the prefix the handoff starts after it; at its end, the stream starts there.
        assert_eq!(cache.prepare_sequential(0), 40);
        assert_eq!(cache.prepare_sequential(39), 40);
        assert_eq!(cache.prepare_sequential(40), 40);
        assert_eq!(cache.prepare_sequential(41), 41);
    }

    #[test]
    fn prepare_sequential_block_boundaries() {
        let bs = u64::from(BS);
        let mut st = state(Some(3 * bs));
        cache_block(&mut st, 1);
        let cache = bare_cache(cfg(), st);
        assert_eq!(cache.prepare_sequential(bs), 2 * bs);
        assert_eq!(cache.prepare_sequential(bs - 1), bs - 1);
        assert_eq!(cache.prepare_sequential(2 * bs), 2 * bs);
        assert_eq!(cache.prepare_sequential(3 * bs - 1), 3 * bs - 1);
        assert_eq!(cache.prepare_sequential(3 * bs), 3 * bs);
        {
            let (lock, _) = &*cache.state;
            cache_block(&mut lock.lock().expect("lock"), 2);
        }
        // Cached through the last block: the handoff lands exactly at the total.
        assert_eq!(cache.prepare_sequential(bs + 5), 3 * bs);
    }

    #[test]
    fn adjacent_side_demand_leaves_prefetch_and_detector_alone() {
        let mut st = state(None);
        st.steady = true;
        st.last_demand_block = Some(4);
        let cache = bare_cache(cfg(), state(None));
        cache.queue_side(&mut st, 5, 5 * u64::from(BS), 1);
        assert_eq!(popped(&mut st), Some((5, 1)));
        assert_eq!(popped(&mut st), None);
        assert_eq!(st.last_demand_block, Some(4));
    }

    #[test]
    fn read_at_sequential_miss_queues_prefetch_random_does_not() {
        let bs = u64::from(BS);
        let cache = Arc::new(bare_cache(cfg(), state(Some(20 * bs))));
        let read = |cache: &Arc<BlockCache>, block: u64| {
            let c = Arc::clone(cache);
            let h = thread::spawn(move || {
                let mut buf = [0u8; 1];
                c.read_at(block * bs, &mut buf)
            });
            // Play the worker: wait for the demand, then deliver it.
            let (lock, cv) = &*cache.state;
            let mut st = lock.lock().expect("lock");
            while !st.queues[Priority::Demand as usize]
                .iter()
                .any(|i| i.block_idx == block)
            {
                st = cv.wait(st).expect("wait");
            }
            st.queues[Priority::Demand as usize].retain(|i| i.block_idx != block);
            let prefetched: Vec<u64> = st.queues[Priority::Prefetch as usize]
                .iter()
                .map(|i| i.block_idx)
                .collect();
            st.queues[Priority::Prefetch as usize].clear();
            st.insert_lru(block, block_data(), 64, &cache.stats);
            cv.notify_all();
            drop(st);
            assert_eq!(h.join().expect("join").expect("read"), 1);
            prefetched
        };
        fn block_data() -> Arc<[u8]> {
            block(BS as usize)
        }
        assert_eq!(read(&cache, 5), Vec::<u64>::new());
        assert_eq!(read(&cache, 9), Vec::<u64>::new());
        assert_eq!(read(&cache, 10), vec![11, 12]);
    }

    #[test]
    fn read_at_span_clears_stale_errors_of_every_block() {
        let bs = u64::from(BS);
        let cache = Arc::new(bare_cache(cfg(), state(Some(20 * bs))));
        {
            let (lock, _) = &*cache.state;
            let mut st = lock.lock().expect("lock");
            for idx in 2..6 {
                st.errors
                    .insert(idx, HttpFailure::from_kind(HttpErrorKind::Aborted));
            }
        }
        let c = Arc::clone(&cache);
        let h = thread::spawn(move || {
            let mut buf = vec![0u8; 3 * BS as usize];
            c.read_at(2 * bs, &mut buf)
        });
        let (lock, cv) = &*cache.state;
        let mut st = lock.lock().expect("lock");
        while st.queues[Priority::Demand as usize].is_empty() {
            st = cv.wait(st).expect("wait");
        }
        assert_eq!(queued(&st, Priority::Demand), vec![(2, 3, false, false)]);
        let mut left: Vec<u64> = st.errors.keys().copied().collect();
        left.sort_unstable();
        assert_eq!(left, vec![5]);
        st.queues[Priority::Demand as usize].clear();
        st.insert_lru(2, block(BS as usize), 64, &cache.stats);
        cv.notify_all();
        drop(st);
        assert_eq!(h.join().expect("join").expect("read"), BS as usize);
    }

    // ---- Fetch worker paths, driven against a scripted local HTTP server ----

    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    use crate::HttpClientConfig;
    use crate::http::build_agent;

    const WAIT: Duration = Duration::from_secs(10);

    type Handler = Box<dyn FnOnce(&mut TcpStream) + Send>;

    /// Serves one connection per handler, in order, then closes the listener so any further
    /// request fails. Sends each request's `Range` header on the returned channel before its
    /// handler runs.
    fn scripted_server(handlers: Vec<Handler>) -> (String, mpsc::Receiver<String>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/file", listener.local_addr().expect("addr"));
        let (tx, rx) = mpsc::channel();
        let server = thread::spawn(move || {
            for handler in handlers {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                let range = head
                    .lines()
                    .find_map(|l| l.strip_prefix("range:"))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let _ = tx.send(range);
                handler(&mut stream);
            }
        });
        (url, rx, server)
    }

    fn closed_port_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        format!("http://{}/file", listener.local_addr().expect("addr"))
    }

    fn head_206(first: u64, last: u64, total: u64) -> String {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{last}/{total}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            last - first + 1
        )
    }

    fn fetch_cfg(url: &str, block_size: u32) -> HttpConfig {
        let mut cfg = HttpConfig::new(url);
        cfg.block_size = block_size;
        cfg.cache_blocks = 16;
        cfg.fetch_threads = 1;
        cfg.retry.max_attempts = 1;
        cfg
    }

    fn live_cache(cfg: HttpConfig, total: Option<u64>) -> BlockCache {
        BlockCache::new(
            build_agent(&HttpClientConfig::default(), None).expect("agent"),
            Arc::new(cfg),
            total,
            None,
            None,
            Arc::new(Validator::from_headers(&ureq::http::HeaderMap::new())),
            Arc::new(AuthCoordinator::new()),
            Arc::new(StatsInner::default()),
            Arc::new(CancelInner::new()),
            Arc::new(InterruptInner::new()),
        )
        .expect("cache")
    }

    /// Waits on the cache condvar until `done` holds; `false` after [`WAIT`].
    fn wait_state(cache: &BlockCache, mut done: impl FnMut(&CacheState) -> bool) -> bool {
        let deadline = Instant::now() + WAIT;
        let (lock, cv) = &*cache.state;
        let mut st = lock.lock().expect("lock");
        while !done(&st) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = cv.wait_timeout(st, deadline - now).expect("wait").0;
        }
        true
    }

    #[test]
    fn sequential_reads_keep_base_workers() {
        let handlers: Vec<Handler> = (0..6)
            .map(|i| {
                Box::new(move |stream: &mut TcpStream| {
                    stream
                        .write_all(head_206(i * 64, i * 64 + 63, 384).as_bytes())
                        .unwrap();
                    stream.write_all(&[7; 64]).unwrap();
                }) as Handler
            })
            .collect();
        let (url, ranges, server) = scripted_server(handlers);
        let mut cfg = fetch_cfg(&url, 64);
        cfg.fetch_threads = 2;
        cfg.prefetch_blocks = 1;
        let cache = live_cache(cfg, Some(384));
        for i in 0..6 {
            assert_eq!(cache.read_at(i * 64, &mut [0; 64]).unwrap(), 64);
        }
        assert_eq!(cache.workers.count(), 2);
        server.join().unwrap();
        assert_eq!(ranges.try_iter().count(), 6);
    }

    #[test]
    fn worker_exits_on_cancel_before_shutdown() {
        let cache = live_cache(fetch_cfg(&closed_port_url(), BS), Some(1000));
        cache.cancel.cancel();
        cache.notify_all();
        // The worker re-checks every 50 ms; it must leave on cancel alone, before `Drop`
        // sets `shutdown`.
        let deadline = Instant::now() + WAIT;
        while !cache.workers.finished() {
            assert!(
                Instant::now() < deadline,
                "worker kept running after cancel"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn worker_stores_empty_block_past_known_eof() {
        let cache = live_cache(fetch_cfg(&closed_port_url(), BS), Some(150));
        {
            let (lock, cv) = &*cache.state;
            lock.lock()
                .expect("lock")
                .enqueue(2, Priority::Demand, false);
            cv.notify_all();
        }
        assert!(wait_state(&cache, |st| st.has_block(2) && st.in_flight.is_empty()));
        let (lock, _) = &*cache.state;
        assert!(lock.lock().expect("lock").lru[&2].data.is_empty());
        assert_eq!(cache.stats.requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn worker_refetches_block_redemanded_after_abort() {
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (closed_tx, closed_rx) = mpsc::channel::<()>();
        let first: Handler = Box::new(move |s| {
            go_rx.recv().expect("go");
            let _ = s.write_all(head_206(0, 99, 1000).as_bytes());
            let _ = s.write_all(&[1u8; 40]);
            let _ = s.flush();
            // Wait until the worker gives up on the aborted body and drops the connection.
            s.set_read_timeout(Some(WAIT)).expect("timeout");
            let mut rest = [0u8; 64];
            while matches!(s.read(&mut rest), Ok(n) if n > 0) {}
            let _ = closed_tx.send(());
        });
        let second: Handler = Box::new(|s| {
            let _ = s.write_all(head_206(0, 99, 1000).as_bytes());
            let _ = s.write_all(&[2u8; 100]);
        });
        let (url, ranges, server) = scripted_server(vec![first, second]);
        let cache = live_cache(fetch_cfg(&url, BS), Some(1000));
        let (lock, cv) = &*cache.state;
        {
            lock.lock()
                .expect("lock")
                .enqueue(0, Priority::Demand, false);
            cv.notify_all();
        }
        assert_eq!(ranges.recv_timeout(WAIT).expect("request"), "bytes=0-99");
        {
            // Hold the state lock from the abort until the re-demand, so the worker can only
            // record its result after `enqueue` has cleared the abort flag.
            let mut st = lock.lock().expect("lock");
            st.in_flight[&0].abort.store(true, Ordering::Release);
            go_tx.send(()).expect("go");
            closed_rx
                .recv_timeout(WAIT)
                .expect("worker dropped the aborted body");
            st.enqueue(0, Priority::Demand, false);
            assert!(!st.in_flight[&0].abort.load(Ordering::Acquire));
        }
        assert!(wait_state(&cache, |st| st.has_block(0) || st.errors.contains_key(&0)));
        {
            let st = lock.lock().expect("lock");
            assert!(
                !st.errors.contains_key(&0),
                "aborted fetch recorded as an error"
            );
            assert_eq!(&st.lru[&0].data[..], &[2u8; 100][..]);
        }
        assert_eq!(ranges.recv_timeout(WAIT).expect("refetch"), "bytes=0-99");
        drop(cache);
        server.join().expect("server");
    }

    struct FetchEnv {
        agent: ureq::Agent,
        cfg: HttpConfig,
        state: (Mutex<CacheState>, Condvar),
        validator: Validator,
        auth: AuthCoordinator,
        stats: Arc<StatsInner>,
        cancel: Arc<CancelInner>,
        abort: AtomicBool,
    }

    impl FetchEnv {
        fn new(url: &str, block_size: u32, total: Option<u64>) -> Self {
            Self {
                agent: build_agent(&HttpClientConfig::default(), None).expect("agent"),
                cfg: fetch_cfg(url, block_size),
                state: (Mutex::new(state(total)), Condvar::new()),
                validator: Validator::from_headers(&ureq::http::HeaderMap::new()),
                auth: AuthCoordinator::new(),
                stats: Arc::new(StatsInner::default()),
                cancel: Arc::new(CancelInner::new()),
                abort: AtomicBool::new(false),
            }
        }

        fn fetch(
            &self,
            first_block: u64,
            block_count: u64,
            end: u64,
            known_total: Option<u64>,
        ) -> (u64, Result<Option<u64>, HttpFailure>) {
            let bs = u64::from(self.cfg.block_size);
            fetch_span_with_short_retry(
                &self.agent,
                &self.cfg,
                first_block,
                block_count,
                first_block * bs,
                end,
                known_total,
                bs as usize,
                16,
                &self.state,
                &self.validator,
                &self.auth,
                &self.stats,
                &self.cancel,
                &self.abort,
            )
        }

        fn block_len(&self, idx: u64) -> Option<usize> {
            let st = self.state.0.lock().expect("lock");
            st.lru.get(&idx).map(|e| e.data.len())
        }
    }

    #[test]
    fn fetch_stops_at_total_learned_from_response() {
        // The span was planned for an unknown size; the 206 reports a total that ends inside
        // the second block. That is EOF: no continuation request past the total.
        let only: Handler = Box::new(|s| {
            let _ = s.write_all(head_206(0, 149, 150).as_bytes());
            let _ = s.write_all(&[3u8; 150]);
        });
        let (url, ranges, server) = scripted_server(vec![only]);
        let env = FetchEnv::new(&url, BS, None);
        let (next, res) = env.fetch(0, 2, 199, None);
        server.join().expect("server");
        assert_eq!(next, 2);
        assert_eq!(res.map_err(|e| e.kind), Ok(Some(150)));
        assert_eq!(env.block_len(0), Some(100));
        assert_eq!(env.block_len(1), Some(50));
        assert_eq!(ranges.try_iter().collect::<Vec<_>>(), vec!["bytes=0-199"]);
    }

    #[test]
    fn fetch_stops_reading_body_on_cancel() {
        const BIG: u32 = 100_000;
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let only: Handler = Box::new(move |s| {
            let _ = s.write_all(head_206(0, u64::from(BIG) - 1, 1_000_000).as_bytes());
            let _ = s.write_all(&[4u8; 40]);
            let _ = s.flush();
            go_rx.recv().expect("go");
            // More than one 32 KiB read: a cancelled fetch must stop before the end.
            let _ = s.write_all(&vec![4u8; BIG as usize - 40]);
        });
        let (url, ranges, server) = scripted_server(vec![only]);
        let env = Arc::new(FetchEnv::new(&url, BIG, Some(1_000_000)));
        let fetcher = {
            let env = Arc::clone(&env);
            thread::spawn(move || env.fetch(0, 1, u64::from(BIG) - 1, Some(1_000_000)))
        };
        assert_eq!(ranges.recv_timeout(WAIT).expect("request"), "bytes=0-99999");
        env.cancel.cancel();
        go_tx.send(()).expect("go");
        let (next, res) = fetcher.join().expect("fetch");
        server.join().expect("server");
        assert_eq!(next, 0);
        assert_eq!(res.map_err(|e| e.kind), Err(HttpErrorKind::Aborted));
        assert!(env.stats.bytes_received.load(Ordering::Relaxed) < u64::from(BIG));
        assert_eq!(env.block_len(0), None);
        // Cancel is not an abort: nothing is counted as interrupted.
        assert_eq!(env.stats.interrupted_bytes.load(Ordering::Relaxed), 0);
    }
}
