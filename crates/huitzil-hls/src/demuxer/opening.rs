// SPDX-License-Identifier: MPL-2.0
use super::*;

/// A run after a discontinuity whose tracks are known, on the way to its first primary-track time (`HLS-D11`).
pub(super) struct OpeningRun<F: SegmentFetcher, A: Allocator> {
    pub(super) inner: InnerDemuxer<F, A>,
    pub(super) packets: Vec<Packet>,
    bytes: u64,
    pub(super) first_primary_us: Option<i64>,
    pub(super) first_other_us: Option<i64>,
}

impl<F: SegmentFetcher, A: Allocator> OpeningRun<F, A> {
    pub(super) fn new(inner: InnerDemuxer<F, A>) -> Self {
        Self {
            inner,
            packets: Vec::new(),
            bytes: 0,
            first_primary_us: None,
            first_other_us: None,
        }
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// HLS-D12: verify track compatibility and map a new run's track IDs onto the initial ones.
    pub(super) fn map_run_tracks(
        &mut self,
        seg_idx: usize,
        inner: &InnerDemuxer<F, A>,
    ) -> Result<(), Error> {
        if !tracks_compatible(&self.tracks, inner.tracks()) {
            let chain = self.shared.borrow();
            let segment = chain.playlist.segments.get(seg_idx);
            self.diagnostics.push(Diagnostic {
                rule: "HLS-D12",
                offset: segment.map_or(0, |s| s.sequence),
                track: None,
            });
            return Err(Error::TrackMismatch);
        }
        self.track_id_map = inner
            .tracks()
            .iter()
            .zip(&self.tracks)
            .map(|(new_t, orig_t)| (new_t.id, orig_t.id))
            .collect();
        Ok(())
    }

    /// Reads up to the run's first primary-track time, within the limits. After an error the next call goes on.
    pub(super) fn read_to_first_primary(&self, run: &mut OpeningRun<F, A>) -> Result<(), Error> {
        while run.first_primary_us.is_none()
            && run.packets.len() < MAX_BASE_OFFSET_PROBE_PACKETS
            && run.bytes < self.limits.max_hls_seek_hold_bytes
        {
            let Some(mut packet) = run.inner.read_packet(&self.shared)? else {
                break;
            };
            self.rewrite_track_id(&mut packet);
            let time_us = self.packet_time_us(&packet);
            if packet.track_id == self.primary_track_id {
                run.first_primary_us = time_us;
            } else if run.first_other_us.is_none() {
                run.first_other_us = time_us;
            }
            run.bytes = run.bytes.saturating_add(packet.data.len() as u64);
            run.packets.push(packet);
        }
        Ok(())
    }
}
