// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::{MediaSegment, StartOffset};

struct Entry {
    segment: MediaSegment,
    start_us: i64,
    run: usize,
}

/// Absolute indices count from the original media sequence, including gaps.
pub(super) struct Listed {
    entries: VecDeque<Entry>,
    observed: BTreeMap<usize, i64>,
    seconds: f64,
    kept: usize,
    first: usize,
    initially_live: bool,
    stale: u8,
    first_run: usize,
    pub(super) passthrough: usize,
    pub(super) uri: String,
    pub(super) media_sequence: u64,
    pub(super) target_duration: u64,
    pub(super) end_list: bool,
    pub(super) start: Option<StartOffset>,
}

impl Listed {
    pub(super) fn new(p: MediaPlaylist) -> Result<Self, Error> {
        let mut list = Self {
            entries: VecDeque::new(),
            observed: BTreeMap::new(),
            seconds: 0.,
            first: 0,
            kept: 0,
            initially_live: !p.end_list && p.playlist_type.is_none() && p.media_sequence > 0,
            stale: 0,
            first_run: 0,
            passthrough: 0,
            uri: p.uri,
            media_sequence: p.media_sequence,
            target_duration: p.target_duration,
            end_list: p.end_list,
            start: p.start,
        };
        list.reserve(p.segments.len())?;
        for segment in p.segments {
            list.push(segment);
        }
        Ok(list)
    }

    fn reserve(&mut self, count: usize) -> Result<(), AllocError> {
        self.entries
            .try_reserve(count)
            .map_err(|_| AllocError::OutOfMemory {
                requested: count.saturating_mul(size_of::<Entry>()),
            })
    }

    fn push(&mut self, segment: MediaSegment) {
        let run = self.entries.back().map_or(self.first_run, |prev| {
            prev.run
                + usize::from(segment.discontinuity || !same_map(&prev.segment.map, &segment.map))
        });
        let start_us = self.end_us();
        self.seconds += segment.duration_secs;
        self.entries.push_back(Entry {
            segment,
            start_us,
            run,
        });
    }

    pub(super) fn sliding(&self) -> bool {
        self.initially_live || self.first > 0
    }
    pub(super) fn rolling(&self) -> bool {
        !self.end_list && (self.initially_live || self.first > 0)
    }

    // HLS-D36. Only a consecutive series of older snapshots means a restart.
    pub(super) fn merge(&mut self, mut p: MediaPlaylist, cursor: usize) -> Result<bool, Error> {
        if p.segments
            .iter()
            .any(|s| s.key.as_ref().is_some_and(|k| k.is_encrypted()))
        {
            self.stale = 0;
            return Err(Error::Unsupported("encrypted HLS stream"));
        }
        if p.segments.is_empty() {
            let changed = p.end_list && !self.end_list;
            self.end_list |= p.end_list;
            return Ok(changed);
        }
        let start = i128::from(p.media_sequence) - i128::from(self.media_sequence);
        let end = start + p.segments.len() as i128;
        let old_end = self.end();
        if end < old_end as i128 {
            self.stale = self.stale.saturating_add(1);
            return if self.stale >= 3 {
                Err(Error::Restarted)
            } else {
                Ok(false)
            };
        }
        self.stale = 0;
        let end = usize::try_from(end).map_err(|_| Error::Restarted)?;
        // Another server behind the same address can keep more. What left the list stays gone.
        let first = start.max(self.first as i128) as usize;
        p.segments.drain(..(first as i128 - start) as usize);
        self.reserve(end - old_end.max(first))?;
        let changed = end != old_end || first != self.first || p.end_list;
        if first > old_end {
            self.skip_missing(first, &p);
        }
        self.first = first;
        self.uri = p.uri;
        self.target_duration = p.target_duration;
        self.end_list = p.end_list;
        let keep = cursor
            .min(first)
            .max(first.saturating_sub(p.segments.len()));
        for (i, new) in (first..end).zip(p.segments) {
            if i < old_end {
                // Update the overlap before comparing the first addition's map (HLS-D35).
                let old = &mut self.entries[i - self.kept].segment;
                old.uri = new.uri;
                old.byte_range = new.byte_range;
                old.map = new.map;
            } else {
                self.push(new);
            }
        }
        self.forget_before(keep);
        debug_assert!(self.entries.len() <= (end - first).saturating_mul(2));
        Ok(changed)
    }

    fn skip_missing(&mut self, first: usize, p: &MediaPlaylist) {
        if let (Some(last), Some(next)) = (self.entries.back(), p.segments.first()) {
            self.first_run = last.run
                + usize::from(
                    last.segment.discontinuity_sequence != next.discontinuity_sequence
                        || !same_map(&last.segment.map, &next.map),
                );
        }
        self.seconds += (first - self.end()) as f64 * p.target_duration as f64;
        let anchor = self
            .observed
            .last_key_value()
            .map(|(&i, &us)| us.saturating_add(self.end_us().saturating_sub(self.time(i))));
        self.entries.clear();
        self.observed.clear();
        if let Some(us) = anchor {
            self.observed.insert(first, us);
        }
        self.kept = first;
    }

    fn forget_before(&mut self, keep: usize) {
        if keep <= self.kept {
            return;
        }
        if self.observed.range(..keep).next_back().is_some() {
            let anchor = self.estimate(keep, 0, false);
            self.observed = self.observed.split_off(&keep);
            self.observed.insert(keep, anchor);
        }
        self.entries.drain(..keep - self.kept);
        self.kept = keep;
    }

    pub(super) fn first(&self) -> usize {
        self.first
    }
    pub(super) fn retained(&self) -> usize {
        self.entries.len()
    }
    pub(super) fn end(&self) -> usize {
        self.kept + self.entries.len()
    }
    fn entry(&self, i: usize) -> Option<&Entry> {
        self.entries.get(i.checked_sub(self.kept)?)
    }
    pub(super) fn get(&self, i: usize) -> Option<&MediaSegment> {
        Some(&self.entry(i)?.segment)
    }
    pub(super) fn run(&self, i: usize) -> Option<usize> {
        Some(self.entry(i)?.run)
    }
    pub(super) fn end_us(&self) -> i64 {
        (self.seconds * 1_000_000.).round() as i64
    }
    pub(super) fn time(&self, i: usize) -> i64 {
        self.entry(i).map_or_else(|| self.end_us(), |e| e.start_us)
    }

    pub(super) fn observe(&mut self, i: usize, us: i64, overwrite: bool) {
        if self.get(i).is_some() {
            if overwrite {
                self.observed.insert(i, us);
            } else {
                self.observed.entry(i).or_insert(us);
            }
        }
    }

    pub(super) fn estimate(&self, i: usize, base: i64, same_run: bool) -> i64 {
        if let Some((&prev, &us)) = self.observed.range(..=i).next_back()
            && (!same_run || self.run(prev) == self.run(i))
        {
            return us.saturating_add(self.time(i).saturating_sub(self.time(prev)));
        }
        base.saturating_add(self.time(i))
    }

    pub(super) fn previous(&self, before: usize) -> Option<usize> {
        (self.first()..before)
            .rev()
            .find(|&i| self.get(i).is_some_and(|s| !s.gap))
    }

    pub(super) fn select(&self, target: i64, base: Option<i64>) -> Option<usize> {
        let mut lo = self.first();
        let mut hi = self.end();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let time = base.map_or_else(|| self.time(mid), |b| self.estimate(mid, b, false));
            if time <= target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        self.previous(lo).or_else(|| {
            base?;
            (lo..self.end()).find(|&i| !self.get(i).unwrap().gap)
        })
    }
}
