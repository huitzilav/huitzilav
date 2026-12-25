// SPDX-License-Identifier: MPL-2.0
//! MP4-D36: speculative ranges only. Parse each visited fragment in index walk order.
use super::*;

#[derive(Default)]
pub(super) struct History {
    pub(super) moof_size: u64,
    pub(super) key_extent: u64,
    last: Option<i64>,
    spacing: u64,
}

impl History {
    pub(super) fn observe(&mut self, time: i64) {
        if let Some(last) = self.last {
            let gap = time.abs_diff(last);
            if gap == 0 {
                return;
            }
            if self.spacing == 0 || !gap.is_multiple_of(self.spacing) {
                self.spacing = gap;
            }
        }
        self.last = Some(time);
    }

    fn window(&self, key_cap: u64) -> u64 {
        self.moof_size
            .saturating_add(64)
            .saturating_add(self.key_extent.min(key_cap))
    }

    fn predict(&self, index: &TfraBox, chosen: usize, target: i64, edit: i64) -> Option<usize> {
        if self.spacing == 0 {
            return None;
        }
        let target = i128::from(target);
        let delta = target - i128::from(self.last?);
        let key_time = target - delta.rem_euclid(i128::from(self.spacing));
        (chosen.saturating_sub(4)..=chosen).rev().find(|&i| {
            let pts = (index.entries[i].time as i64).saturating_add(edit);
            i128::from(pts) <= key_time
        })
    }
}

const PREDICTED_CAP: u64 = 512 * 1024;
const BATCH_CAP: u64 = 192 * 1024;

impl<S: ByteSource, A: Allocator> Mp4Demuxer<S, A> {
    fn announce_batch(
        &mut self,
        index: &TfraBox,
        landing: usize,
        others: std::ops::Range<usize>,
        predicted: bool,
    ) {
        let (landing_cap, other_cap) = if predicted {
            (PREDICTED_CAP, 0)
        } else {
            (BATCH_CAP, BATCH_CAP)
        };
        let range = |i: usize, cap| {
            let offset = index.entries[i].moof_offset;
            let extent = index
                .entries
                .get(i + 1)
                .map_or(u64::MAX, |next| next.moof_offset.saturating_sub(offset));
            (offset, self.seek_history.window(cap).min(extent))
        };
        let (offset, len) = range(landing, landing_cap);
        self.reader
            .emit_hint(TransportHint::SeekTarget { offset, len });
        for i in others.rev() {
            let (offset, len) = range(i, other_cap);
            self.reader.emit_hint(TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Now,
            });
        }
    }

    pub(super) fn seek_tfra(
        &mut self,
        index: &TfraBox,
        mut idx: usize,
        primary_id: u32,
        target: i64,
        edit: i64,
    ) -> Result<SeekOutcome, Error> {
        let prediction = self.seek_history.predict(index, idx, target, edit);
        let mut first = prediction.unwrap_or(idx);
        if first == idx {
            self.announce_landing(index.entries[idx].moof_offset);
        } else {
            self.announce_batch(index, first, first + 1..idx + 1, true);
        }
        loop {
            let outcome = self.read_landing(index.entries[idx].moof_offset, primary_id)?;
            let has_key = self.track_queues.iter().any(|q| {
                q.front().is_some_and(|s| s.track_id == primary_id) && q.iter().any(|s| s.keyframe)
            });
            if prediction.is_some_and(|p| (idx == p) != has_key) {
                self.seek_history.last = None;
                self.seek_history.spacing = 0;
            }
            if has_key || idx == 0 {
                self.finish_fragment_seek();
                return Ok(outcome);
            }
            if idx == first {
                first = idx.saturating_sub(4);
                self.announce_batch(index, idx - 1, first..idx - 1, false);
            }
            idx -= 1;
        }
    }
}

#[test]
fn close_keyframes_replace_seek_gap() {
    let mut history = History::default();
    history.observe(0);
    history.observe(44_000);
    assert_eq!(history.spacing, 44_000);
    history.observe(46_000);
    assert_eq!(history.spacing, 2_000);
}

#[test]
fn speculative_windows_cap_only_key_bytes() {
    let history = History {
        moof_size: 96,
        key_extent: 2_000_000,
        ..Default::default()
    };
    assert_eq!(history.window(0), 160);
    assert_eq!(history.window(BATCH_CAP), 196_768);
    assert_eq!(history.window(PREDICTED_CAP), 524_448);
}
