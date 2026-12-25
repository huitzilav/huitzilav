// SPDX-License-Identifier: MPL-2.0
use super::*;

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    pub(super) fn fragment_rules_out_later_landing(&self, target_us: i64) -> bool {
        let InnerDemuxer::Mp4(mp4) = &self.inner else {
            return false;
        };
        #[cfg(test)]
        if self.shared.borrow().legacy_seek {
            return false;
        }
        let Some(&(id, _)) = self
            .track_id_map
            .iter()
            .find(|&&(_, mapped)| mapped == self.primary_track_id)
        else {
            return false;
        };
        // Match apply_run_offset followed by packet_time_us, including rounding.
        let tb = self.track_time_base(self.primary_track_id);
        let delta = us_to_ticks(self.run_offset_us, tb);
        mp4.fragment_non_sync_reaches(id, |pts| {
            ticks_to_us(pts.saturating_add(delta), tb).is_some_and(|time| time > target_us)
        })
    }
}
