// SPDX-License-Identifier: MPL-2.0
//! MP4-D37. Estimates only schedule I/O. The cursor still uses the decoded runs.
use super::{
    ByteSource, Error, HintPriority, IoError, StblCursor, TrackState, TransportHint,
    stbl::StblSample,
};

#[derive(Default)]
pub(super) struct Batch {
    ranges: Vec<(u64, u64)>,
    started: bool,
    primary_ranges: usize,
    landing: Option<StblSample>,
    guess: Option<StblCursor>,
    /// Composition offsets the exact landing has to wait for.
    offsets: Option<(u64, u64)>,
}

impl Batch {
    pub fn new(reuse: bool) -> Self {
        Self {
            started: reuse,
            ..Default::default()
        }
    }
    pub fn prefetch(&mut self, source: &mut impl ByteSource) {
        self.ranges[self.primary_ranges..].sort_by_key(|&(_, len)| std::cmp::Reverse(len));
        for &(offset, len) in &self.ranges {
            source.hint(TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Now,
            });
        }
    }
    pub fn add(&mut self, range: Option<(u64, u64)>) {
        if let Some(range) = range {
            self.ranges.push(range);
        }
    }

    pub fn start(&mut self, source: &mut impl ByteSource, offset: u64) {
        if self.started {
            return;
        }
        self.started = true;
        // Bypass the ordinary hint clamp, which discards empty ranges.
        source.hint(TransportHint::SeekTarget { offset, len: 0 });
        if let Some(sample) = self.landing.take() {
            announce_media(source, sample);
        }
        self.prefetch(source);
    }

    pub fn exact(&mut self, source: &mut impl ByteSource, range: Option<(u64, u64)>) {
        if let Some((offset, len)) = range {
            self.start(source, offset);
            if !self.ranges.contains(&(offset, len)) {
                source.hint(TransportHint::WillRead {
                    offset,
                    len,
                    priority: HintPriority::Now,
                });
            }
        }
    }

    pub fn prepare_primary(
        &mut self,
        source: &mut impl ByteSource,
        cursor: &mut StblCursor,
        ts: &TrackState,
    ) -> Result<(), Error> {
        cursor.prepare(source, true)?;
        if let Some(sample) = cursor.peek(&ts.sample_table, ts.edit_offset) {
            if self.started {
                // Also after a right guess. The reader may have dropped that for other reads.
                announce_media(source, sample);
            } else {
                // A resident primary needs no reset. Wait for the first actual miss.
                self.landing = Some(sample);
            }
        }
        Ok(())
    }

    pub fn plan(&mut self, ts: &mut TrackState, time: i64, primary: bool) {
        if ts.sample_table.is_empty() || !ts.stbl_cursor.paged() {
            return;
        }
        let bound = ts.decode_bound(time, primary);
        let n = ts.sample_table.sample_count;
        let offsets = ts
            .runs
            .composition
            .as_ref()
            .and_then(|run| run.estimate(bound, n, 8));
        self.add(offsets);
        let sample = if primary {
            ts.landing_guess(time)
        } else {
            bound.min(n - 1)
        };
        let chunks = ts
            .runs
            .chunks
            .as_ref()
            .and_then(|run| run.estimate(sample, n, 12));
        self.add(chunks);
        if chunks.is_some() {
            ts.stbl_cursor.plan_pages(self, sample, n);
        } else {
            let mut cursor = ts.stbl_cursor.clone();
            cursor.seek_to_sample(&ts.sample_table, sample);
            for range in cursor.missing_pages() {
                self.add(range);
            }
            if primary && cursor.sizes_within_two_pages() {
                self.guess = Some(cursor);
                self.offsets = offsets;
            }
        }
        if primary {
            self.primary_ranges = self.ranges.len();
        }
    }

    /// The guess also waits for composition offsets that the movie walk reads whole.
    pub fn wait_for(&mut self, offsets: (u64, u64)) {
        self.offsets = Some(offsets);
    }

    /// MP4-D45. Announce the likely landing from its small pages while the composition offsets
    /// are still arriving. The caller finds the exact one and corrects a wrong guess.
    pub fn announce_guess(
        &mut self,
        source: &mut impl ByteSource,
        ts: &TrackState,
    ) -> Result<(), Error> {
        let Some((offset, len)) = self.offsets else {
            return Ok(());
        };
        if source.resident(offset, len) {
            return Ok(());
        }
        let Some(mut cursor) = self.guess.take() else {
            return Ok(());
        };
        self.start(source, offset);
        match cursor.prepare(source, true) {
            Ok(()) => (),
            Err(e @ Error::Io(IoError::Aborted)) => return Err(e),
            // The exact path reads what it needs and reports what is wrong with it.
            Err(_) => return Ok(()),
        }
        if !source.resident(offset, len)
            && let Some(sample) = cursor.peek(&ts.sample_table, ts.edit_offset)
        {
            announce_media(source, sample);
        }
        self.guess = Some(cursor);
        Ok(())
    }

    /// The cursor of the guess with the pages it has loaded. The caller has to position it.
    pub fn take_guess(&mut self) -> Option<StblCursor> {
        self.guess.take()
    }
}

impl TrackState {
    /// The sync sample at or before `time`, if all have the composition offset of the first sample.
    fn landing_guess(&mut self, time: i64) -> u32 {
        let table = &mut self.sample_table;
        let target = super::us_to_ticks_floor(time, self.timescale)
            .saturating_sub(table.cto_at(0))
            .saturating_add(1);
        let ctts = table.ctts.take();
        let after = table.find_first_at_or_after(target, self.edit_offset);
        table.ctts = ctts;
        let last = table.sample_count - 1;
        let Some(syncs) = &table.stss else {
            return after.saturating_sub(1).min(last);
        };
        let i = syncs.partition_point(|&s| s <= after);
        syncs
            .get(i.saturating_sub(1))
            .map_or(after, |s| s.saturating_sub(1))
            .min(last)
    }

    pub(super) fn decode_bound(&mut self, time: i64, primary: bool) -> u32 {
        let target = if primary {
            super::us_to_ticks_floor(time, self.timescale).saturating_add(1)
        } else {
            super::us_to_ticks_ceil(time, self.timescale)
        };
        // Version 0 offsets are unsigned. DTS bounds the candidates, including sync fallback.
        let table = &mut self.sample_table;
        let ctts = table.ctts.take();
        let mut bound = table.find_first_at_or_after(target, self.edit_offset);
        table.ctts = ctts;
        if primary && let Some(syncs) = &table.stss {
            bound = bound.max(syncs.first().copied().unwrap_or(1).saturating_sub(1));
        }
        bound.min(table.sample_count)
    }
}

pub(super) fn announce_media(source: &mut impl ByteSource, sample: StblSample) {
    if let Some(len) = super::clamp_hint_range(sample.pos, sample.size.into(), source.size()) {
        source.hint(TransportHint::Landing {
            offset: sample.pos,
            len,
        });
        source.hint(TransportHint::WillRead {
            offset: sample.pos,
            len,
            priority: HintPriority::Now,
        });
    }
}
