// SPDX-License-Identifier: MPL-2.0
use super::{CacheState, Priority};
use crate::SIDE_LIMIT;

// Only the extremes matter: any start outside the stream's forward
// interval protects the granule, even when many hints share it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct HintStarts(Option<(u64, u64)>);

impl HintStarts {
    fn record(&mut self, offset: u64) {
        let (first, last) = self.0.get_or_insert((offset, offset));
        *first = (*first).min(offset);
        *last = (*last).max(offset);
    }

    fn needed(self, start: u64) -> bool {
        self.0
            .is_some_and(|(first, last)| first < start || last > start.saturating_add(SIDE_LIMIT))
    }
}

impl CacheState {
    // Record the original WillRead, before block rounding or splitting.
    pub(super) fn remember_hint(&mut self, first: u64, last: u64, offset: u64) {
        for idx in first..=last {
            if let Some(entry) = self.in_flight.get_mut(&idx) {
                entry.hints.record(offset);
            } else if let Some(item) = self.queues.iter_mut().flatten().find(|i| i.contains(idx)) {
                item.hints.entry(idx).or_default().record(offset);
            }
        }
    }

    pub(super) fn retain_side_hints(&mut self, start: u64) {
        for priority in [Priority::High, Priority::Soon, Priority::Prefetch] {
            self.queues[priority as usize]
                .retain(|item| item.pin || item.hints.values().any(|hint| hint.needed(start)));
        }
        self.abort_unneeded(|_, entry| !entry.speculative || entry.hints.needed(start));
    }
}
