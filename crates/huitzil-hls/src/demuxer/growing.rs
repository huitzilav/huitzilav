// SPDX-License-Identifier: MPL-2.0
use super::*;

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    fn beyond_growing_list(&self, target_us: i64) -> bool {
        let st = self.shared.borrow();
        // Estimate the boundary as the start of the next segment (HLS-D13).
        !st.playlist.end_list
            && target_us
                >= st
                    .playlist
                    .estimate(st.playlist.end(), self.base_offset_us, false)
    }

    /// HLS-D22: refresh once before discarding any queued packets or reader state.
    pub(super) fn prepare_seek(&mut self, target_us: i64) -> Result<(), Error> {
        if self.shared.borrow().playlist.rolling() || self.beyond_growing_list(target_us) {
            self.refresh()?;
            if self.beyond_growing_list(target_us) {
                return Err(Error::NotReady);
            }
        }
        Ok(())
    }
}

// HLS-D26: all lookups use the current snapshot without requesting a reload.
impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// Listed start on the packet clock. Fixed for this handle and estimated from EXTINF after a hinted open.
    #[must_use]
    pub fn start_us(&self) -> i64 {
        self.base_offset_us
    }

    /// Sum of listed EXTINF durations, in microseconds.
    #[must_use]
    pub fn listed_duration_us(&self) -> i64 {
        let st = self.shared.borrow();
        st.playlist
            .end_us()
            .saturating_sub(st.playlist.time(st.playlist.first()))
    }

    /// Whether the latest playlist contains EXT-X-ENDLIST.
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.shared.borrow().playlist.end_list
            && self.sound.as_ref().is_none_or(|s| s.reader.is_ended())
    }

    /// Latest EXT-X-TARGETDURATION in microseconds, or zero if absent.
    #[must_use]
    pub fn target_duration_us(&self) -> u64 {
        self.shared
            .borrow()
            .playlist
            .target_duration
            .saturating_mul(1_000_000)
    }

    /// Number of listed media segments, including gaps.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        let st = self.shared.borrow();
        st.playlist.end() - st.playlist.first()
    }
}

/// Available interval and recommended join point on the packet clock (HLS-D38).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// Start of the first listed segment.
    pub oldest_us: i64,
    /// Segments that left the front of the list since open.
    pub dropped: usize,
    /// Estimated end of the last listed segment.
    pub newest_us: i64,
    /// Recommended join point.
    pub live_us: i64,
    /// The list is open and may discard segments.
    pub rolling: bool,
    /// The last snapshot contained ENDLIST.
    pub ended: bool,
}

impl Listed {
    fn live_point(&self, oldest: i64, newest: i64) -> i64 {
        let offset = self.start.filter(|s| s.time_offset < 0.).map_or_else(
            || -i64::try_from(self.target_duration.saturating_mul(3_000_000)).unwrap_or(i64::MAX),
            |s| (s.time_offset * 1_000_000.) as i64,
        );
        newest.saturating_add(offset).max(oldest)
    }

    pub(super) fn join(&self, hint: Option<i64>) -> Option<i64> {
        if !self.rolling() {
            return None;
        }
        hint.filter(|&h| h >= 0)
            .or_else(|| {
                self.start
                    .filter(|s| s.time_offset >= 0.)
                    .map(|s| (s.time_offset * 1_000_000.) as i64)
                    .filter(|&us| us < self.end_us())
            })
            .or_else(|| Some(self.live_point(0, self.end_us())))
    }

    /// HLS-D15. Where the EXT-X-START of a list that doesn't roll asks to begin, counted from the first
    /// segment. None without the tag and at the start, where the open is already.
    pub(super) fn tagged_start_us(&self) -> Option<i64> {
        let offset = self.start.filter(|_| !self.rolling())?.time_offset;
        let us = (offset * 1_000_000.).round() as i64;
        let us = if offset < 0. {
            self.end_us().saturating_add(us)
        } else {
            us
        };
        (us > 0).then_some(us)
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// Look up the current window without I/O. Unlike start_us, its bounds can move.
    #[must_use]
    pub fn window(&self) -> Window {
        let st = self.shared.borrow();
        let p = &st.playlist;
        let oldest_us = p.estimate(p.first(), self.base_offset_us, false);
        let newest_us = p
            .estimate(p.end(), self.base_offset_us, false)
            .max(oldest_us);
        let mut w = Window {
            oldest_us,
            dropped: p.first(),
            newest_us,
            live_us: p.live_point(oldest_us, newest_us),
            rolling: p.rolling(),
            ended: p.end_list,
        };
        if let Some(sound) = &self.sound {
            let a = sound.reader.window();
            w.oldest_us = w.oldest_us.max(a.oldest_us);
            w.newest_us = w.newest_us.min(a.newest_us).max(w.oldest_us);
            w.live_us = w.live_us.clamp(w.oldest_us, w.newest_us);
            w.rolling |= a.rolling;
            w.ended &= a.ended;
        }
        w
    }

    /// Ask for one reload, preserving playback. False means too early, unchanged or already ended.
    pub fn refresh(&mut self) -> Result<bool, Error> {
        let changed = self.shared.borrow_mut().refresh()?;
        if changed && self.shared.borrow().playlist.first() > 0 {
            self.hinted_landing = None;
        }
        if let Some(sound) = &mut self.sound {
            return Ok(sound.reader.refresh()? || changed);
        }
        Ok(changed)
    }

    /// Number of segments retained for playback, including those in the grace period.
    #[must_use]
    pub fn retained_segment_count(&self) -> usize {
        self.shared.borrow().playlist.retained()
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    // HLS-D39. TS-D17 starts a fresh epoch at each open. Round in ticks before
    // converting the whole offset to microseconds to avoid drift over many wraps.
    pub(super) fn wrap_offset(&self, idx: usize, raw: i64) -> i64 {
        self.epoch_delta(self.estimated_segment_start_us(idx), raw)
    }
    pub(super) fn epoch_delta(&self, expected: i64, raw: i64) -> i64 {
        if !matches!(self.inner, InnerDemuxer::Ts(_)) {
            return 0;
        }
        const PERIOD: i128 = (1_i128 << 33) * 1_000_000;
        let delta = (i128::from(expected) - i128::from(raw)) * 90_000;
        let wraps = (delta.abs() + (PERIOD - 1) / 2) / PERIOD;
        sat_i64(delta.signum() * wraps * PERIOD / 90_000)
    }
}
