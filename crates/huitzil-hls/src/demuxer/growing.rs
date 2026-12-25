// SPDX-License-Identifier: MPL-2.0
use super::*;

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    fn beyond_growing_list(&self, target_us: i64) -> bool {
        let st = self.shared.borrow();
        // Estimate the boundary as the start of the next segment (HLS-D13).
        !st.playlist.end_list
            && target_us
                >= self.estimated_segment_start_us_with(
                    &st.extinf_prefix_us,
                    st.playlist.segments.len(),
                )
    }

    /// HLS-D22: refresh once before discarding any queued packets or reader state.
    pub(super) fn prepare_seek(&mut self, target_us: i64) -> Result<(), Error> {
        if self.beyond_growing_list(target_us) {
            let result = self.shared.borrow_mut().try_reload_event();
            result.map_err(|e| map_io_err(e, &self.shared))?;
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
        self.shared
            .borrow()
            .extinf_prefix_us
            .last()
            .copied()
            .unwrap_or(0)
    }

    /// Whether the latest playlist contains EXT-X-ENDLIST.
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.shared.borrow().playlist.end_list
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
        self.shared.borrow().playlist.segments.len()
    }
}
