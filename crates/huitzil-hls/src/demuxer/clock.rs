// SPDX-License-Identifier: MPL-2.0
//! HLS-D41. Matching discontinuity numbers share a timestamp origin.
use super::*;

#[derive(Default)]
pub(super) struct Timeline {
    offsets: BTreeMap<u64, i64>,
    leader: u64,
    finished: bool,
}

impl Timeline {
    fn settle(&mut self, sequence: u64, proposed: i64, leader: bool) -> i64 {
        if leader {
            self.leader = sequence;
            self.finished = false;
            *self.offsets.entry(sequence).or_insert(proposed)
        } else {
            self.offsets.get(&sequence).copied().unwrap_or(proposed)
        }
    }
    fn waits(&self, sequence: u64) -> bool {
        !self.finished && sequence >= self.leader && !self.offsets.contains_key(&sequence)
    }
    fn forget(&mut self, before: u64) {
        while self
            .offsets
            .first_key_value()
            .is_some_and(|(&seq, _)| seq < before)
        {
            self.offsets.pop_first();
        }
    }
}

#[test]
fn shared_epochs() {
    let mut timeline = Timeline::default();
    assert_eq!(timeline.settle(2, 0, true), 0);
    assert!(timeline.waits(3));
    assert_eq!(timeline.settle(3, 100, true), 100);
    assert_eq!(timeline.settle(3, 130, false), 100);
    assert_eq!(timeline.settle(2, 77, true), 0);
    assert_eq!(timeline.settle(3, 99, true), 100);
    timeline.forget(3);
    assert_eq!(timeline.offsets.len(), 1);
    assert!(!timeline.waits(2));
    timeline.finished = true;
    assert!(!timeline.waits(4));
}
