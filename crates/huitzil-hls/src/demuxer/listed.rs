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
    first: usize,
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
        let run = self.entries.back().map_or(0, |prev| {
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

    pub(super) fn append(&mut self, mut p: MediaPlaylist) -> Result<(), IoError> {
        let old_end = self.end();
        self.reserve(p.segments.len() - old_end)
            .map_err(|_| IoError::Other("allocation failed extending playlist".into()))?;
        if self.uri != p.uri {
            for (entry, new) in self.entries.iter_mut().zip(&mut p.segments) {
                entry.segment.uri = std::mem::take(&mut new.uri);
                entry.segment.map = new.map.take();
            }
            self.uri = p.uri;
        }
        self.target_duration = p.target_duration;
        self.end_list = p.end_list;
        for seg in p.segments.into_iter().skip(old_end) {
            self.push(seg);
        }
        Ok(())
    }

    pub(super) fn first(&self) -> usize {
        self.first
    }
    pub(super) fn end(&self) -> usize {
        self.first + self.entries.len()
    }
    fn entry(&self, i: usize) -> Option<&Entry> {
        self.entries.get(i.checked_sub(self.first)?)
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
