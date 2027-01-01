// SPDX-License-Identifier: MPL-2.0
//! MP4-D64. A fragment often keeps all its sound behind all its pictures. Whoever can read the sound from elsewhere
//! hands the bytes over here, and the packets come in the order of time.
use super::*;
use std::ops::Range;

#[derive(Default)]
pub(super) struct Beside {
    /// Where the other tracks' samples lie.
    behind: Option<Range<u64>>,
    told: bool,
    bytes: ReorderBuffer,
    /// The source still stands before something that was read from `bytes`.
    used: bool,
}

impl Beside {
    pub(super) fn take(&mut self, sample: &PlannedSample) -> Option<&[u8]> {
        let bytes = self.bytes.get_slice(sample.pos, sample.size)?;
        self.used = true;
        Some(bytes)
    }
}

impl<S: ByteSource, A: Allocator> Mp4Demuxer<S, A> {
    /// Where the fragment that was read last keeps the samples of its other tracks, if all of them lie behind those of
    /// the primary track. Says so once for each fragment, and only for a source that can't seek.
    pub fn sound_behind(&mut self) -> Option<Range<u64>> {
        if std::mem::replace(&mut self.beside.told, true) {
            return None;
        }
        self.beside.behind.clone()
    }

    /// Bytes from that range, in order. What isn't here in time is read from the source as usual. False if no more are
    /// needed.
    pub fn add_beside(&mut self, at: u64, bytes: &[u8]) -> Result<bool, Error> {
        let here = self.reader.pos();
        let wanted = |r: &Range<u64>| r.contains(&at) && here < r.start;
        if !self.beside.behind.as_ref().is_some_and(wanted) {
            return Ok(false);
        }
        let have = &mut self.beside.bytes;
        if have.is_empty() {
            have.base_offset = at;
        } else if have.end_offset() != at {
            return Ok(false);
        }
        let requested = bytes.len();
        have.data
            .try_reserve(requested)
            .map_err(|_| AllocError::OutOfMemory { requested })?;
        have.data.extend_from_slice(bytes);
        Ok(true)
    }

    pub(super) fn plan_beside(&mut self) {
        self.beside = Beside::default();
        if self.reader.seekable() || self.current_mdat_end.is_none() {
            return;
        }
        let Some(primary) = self.primary_track_id() else {
            return;
        };
        let (mut pictures, mut first, mut last) = (0, u64::MAX, 0);
        for (n, queue) in self.track_queues.iter().enumerate() {
            let id = queue[0].track_id;
            if self.track_queues[..n].iter().any(|q| q[0].track_id == id) {
                return;
            }
            for sample in queue {
                let end = sample.pos.saturating_add(sample.size as u64);
                if id == primary {
                    pictures = end.max(pictures);
                } else {
                    first = first.min(sample.pos);
                    last = end.max(last);
                }
            }
        }
        if pictures > 0 && first >= pictures && first < last {
            self.beside.behind = Some(first..last);
        }
    }

    /// The next sample that is here already, unless the pictures aren't that far yet.
    pub(super) fn pop_beside(&mut self) -> Option<PlannedSample> {
        if self.beside.bytes.is_empty() {
            return None;
        }
        let primary = self.primary_track_id()?;
        let time = |s: &PlannedSample| {
            let scale = self
                .track_states
                .get(&s.track_id)
                .map_or(1, |t| t.timescale);
            ticks_to_us(s.dts, scale)
        };
        let fronts = || {
            self.track_queues
                .iter()
                .enumerate()
                .filter_map(|(n, q)| Some((n, q.front()?)))
        };
        let pictures = fronts()
            .find(|(_, s)| s.track_id == primary)
            .map(|(_, s)| time(s));
        let (n, _) = fronts()
            .filter(|(_, s)| {
                s.track_id != primary && self.beside.bytes.get_slice(s.pos, s.size).is_some()
            })
            .filter(|(_, s)| pictures.is_none_or(|p| time(s) <= p))
            .min_by_key(|(_, s)| time(s))?;
        self.track_queues[n].pop_front()
    }

    /// Before the next fragment: passes over what was read here. False at the end of the source.
    pub(super) fn leave_beside(&mut self) -> Result<bool, Error> {
        if self.beside.used
            && let Some(behind) = &self.beside.behind
            && let Some(left) = behind.end.checked_sub(self.reader.pos())
            && !self.reader.skip_forward(left)?
        {
            return Ok(false);
        }
        self.beside = Beside::default();
        Ok(true)
    }
}
