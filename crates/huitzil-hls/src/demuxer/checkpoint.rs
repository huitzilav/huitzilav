// SPDX-License-Identifier: MPL-2.0
//! HLS-D43. Keep the old picture reader until the new landing is known.
use super::*;

impl<F: SegmentFetcher> SharedChain<F> {
    fn checkpoint(&mut self) -> impl FnOnce(&mut Self) + use<F> {
        let map = self.run_map.clone();
        let init = (self.init_pending, self.init_pos);
        let cache = self.init_pending.then(|| self.init_cache.clone());
        let run = (
            self.run,
            self.run_first_idx,
            self.run_ended,
            self.current_sequence,
        );
        let cursor = (
            self.seg_idx,
            self.active_seg_idx,
            self.seg_pos,
            self.virtual_pos,
        );
        let peek = (std::mem::take(&mut self.peek_buf), self.peek_pos);
        let starts = std::mem::take(&mut self.seg_starts);
        let decrypt = self.seg_decrypt.take();
        move |s| {
            // Drop the failed sources. HLS-D17 resumes the old streams by offset.
            s.init_source = None;
            s.seg_source = None;
            s.pending_event = None;
            s.run_map = map;
            (s.init_pending, s.init_pos) = init;
            if let Some(cache) = cache {
                s.init_cache = cache;
            }
            (s.run, s.run_first_idx, s.run_ended, s.current_sequence) = run;
            (s.seg_idx, s.active_seg_idx, s.seg_pos, s.virtual_pos) = cursor;
            s.seg_decrypt = decrypt;
            (s.peek_buf, s.peek_pos) = peek;
            s.seg_starts = starts;
        }
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    pub(super) fn checkpoint(&mut self) -> impl FnOnce(&mut Self) + use<F, A> {
        let restore = self.shared.borrow_mut().checkpoint();
        let inner = std::mem::replace(&mut self.inner, InnerDemuxer::Empty);
        let packets = std::mem::take(&mut self.buffered_packets);
        let pending = (self.unopened_run, self.opening_run.take());
        let mapping = self.track_id_map.clone();
        let overlap = (
            std::mem::take(&mut self.track_overlap),
            self.last_overlap_diag_seq,
        );
        let floor = (
            self.seek_non_primary_floor_us,
            std::mem::take(&mut self.seek_floor_passed),
        );
        let timing = (
            self.run_offset_us,
            self.max_primary_time_us,
            self.max_primary_duration_us,
            self.last_primary_dts_us,
            self.last_primary_interval_us,
            self.last_primary_kf_us,
            self.min_primary_kf_interval_us,
        );
        move |d| {
            restore(&mut d.shared.borrow_mut());
            d.inner = inner;
            d.buffered_packets = packets;
            (d.unopened_run, d.opening_run) = pending;
            d.track_id_map = mapping;
            (d.track_overlap, d.last_overlap_diag_seq) = overlap;
            (d.seek_non_primary_floor_us, d.seek_floor_passed) = floor;
            (
                d.run_offset_us,
                d.max_primary_time_us,
                d.max_primary_duration_us,
                d.last_primary_dts_us,
                d.last_primary_interval_us,
                d.last_primary_kf_us,
                d.min_primary_kf_interval_us,
            ) = timing;
        }
    }
}
