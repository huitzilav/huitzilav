// SPDX-License-Identifier: MPL-2.0
//! HTTP-D51. A full Sequential buffer enables ordinary Soon work for this stream.
use super::*;
use std::ops::Range;

#[derive(Default)]
pub(super) struct Completion {
    ready: bool,
    pending: VecDeque<Range<u64>>,
}

impl Completion {
    pub(super) fn remember(&mut self, block: u64, pieces: u64) {
        let start = block * pieces;
        let end = start.saturating_add(pieces);
        self.pending.retain(|range| range.end != end);
        self.pending.push_front(start..end);
        self.pending.truncate(8);
    }

    pub(super) fn clear(&mut self) {
        self.pending.clear();
    }
}

impl CacheState {
    // Admit one gap only when the regular queues and flights are empty. Advance
    // the cursor before dispatch so eviction or failure cannot cause a loop.
    pub(super) fn queue_completion(&mut self, cfg: &HttpConfig) {
        if !self.completion.ready
            || self.completion.pending.is_empty()
            || !self.in_flight.is_empty()
            || self.queues.iter().any(|q| !q.is_empty())
        {
            return;
        }
        let limit = self
            .total_size
            .map_or(u64::MAX, |n| n.div_ceil(cfg.granule()));
        while let Some(mut range) = self.completion.pending.pop_front() {
            let end = range.end.min(limit);
            let Some(first) = (range.start..end).find(|&i| !self.has_block(i)) else {
                continue;
            };
            let next = (first + 1..end).find(|&i| self.has_block(i)).unwrap_or(end);
            if next < end {
                range.start = next;
                self.completion.pending.push_front(range);
            }
            self.enqueue_range(first, next - 1, Priority::Soon, false);
            return;
        }
    }
}

pub(crate) struct StreamSignal {
    state: Arc<(Mutex<CacheState>, Condvar)>,
    ready: bool,
}

impl BlockCache {
    pub(crate) fn stream_signal(&self) -> StreamSignal {
        StreamSignal {
            state: self.state.clone(),
            ready: false,
        }
    }
}

impl StreamSignal {
    pub(crate) fn set_ready(&mut self, ready: bool) {
        if self.ready != ready {
            self.ready = ready;
            let (lock, cv) = &*self.state;
            lock.lock()
                .unwrap_or_else(|e| e.into_inner())
                .completion
                .ready = ready;
            cv.notify_all();
        }
    }
}

#[test]
fn completion_keeps_eight_distinct_blocks_newest_first() {
    let mut work = Completion::default();
    for idx in 0..12 {
        work.remember(idx, 64);
    }
    work.remember(6, 64);
    assert_eq!(
        work.pending
            .into_iter()
            .map(|r| r.start / 64)
            .collect::<Vec<_>>(),
        [6, 11, 10, 9, 8, 7, 5, 4]
    );
}
