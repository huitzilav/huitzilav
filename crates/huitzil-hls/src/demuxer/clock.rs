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

pub(super) struct Clock {
    timeline: Rc<RefCell<Timeline>>,
    pub(super) follower: bool,
    pub(super) waiting: bool,
    /// The two lists number their breaks differently, so there is nothing to wait for.
    pub(super) alone: bool,
    /// How long one packet of sound is, in µs.
    pub(super) packet_us: i64,
}

impl Clock {
    pub(super) fn new(sequence: u64, offset: i64) -> Self {
        let mut timeline = Timeline::default();
        timeline.settle(sequence, offset, true);
        Self {
            timeline: Rc::new(RefCell::new(timeline)),
            follower: false,
            waiting: false,
            alone: false,
            packet_us: 0,
        }
    }
    pub(super) fn follower(&self) -> Self {
        Self {
            timeline: self.timeline.clone(),
            follower: true,
            waiting: false,
            alone: false,
            packet_us: 0,
        }
    }
    pub(super) fn finish(&self) {
        self.timeline.borrow_mut().finished = true;
    }
    pub(super) fn forget(&self, before: u64) {
        self.timeline.borrow_mut().forget(before);
    }
    pub(super) fn sequence(&self) -> u64 {
        self.timeline.borrow().leader
    }
    pub(super) fn wait(&mut self, sequence: u64) -> bool {
        self.waiting = self.follower && !self.alone && self.timeline.borrow().waits(sequence);
        self.waiting
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    pub(super) fn settle_offset(&mut self, idx: usize, raw: i64, proposed: i64, expected: i64) {
        let Some(clock) = &self.clock else {
            self.run_offset_us = proposed;
            return;
        };
        let Some(sequence) = self
            .shared
            .borrow()
            .playlist
            .get(idx)
            .map(|s| s.discontinuity_sequence)
        else {
            self.run_offset_us = proposed;
            return;
        };
        let offset = clock
            .timeline
            .borrow_mut()
            .settle(sequence, proposed, !clock.follower);
        self.run_offset_us =
            offset.saturating_add(self.epoch_delta(expected, raw.saturating_add(offset)));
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
