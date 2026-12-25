// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{NalFormat, SideData, SideDataKind};

// HLS-D12, HLS-D32. A configuration update cannot change the host's packet framing.
pub(super) fn compatible_framing(a: &Track, b: &Track) -> bool {
    use NalFormat::{AnnexB, LengthPrefixed};
    a.kind != TrackKind::Video
        || !matches!(
            (a.codec.nal_format, b.codec.nal_format),
            (Some(AnnexB), Some(LengthPrefixed(_))) | (Some(LengthPrefixed(_)), Some(AnnexB))
        )
}

fn copy_config(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(bytes.len())
        .map_err(|_| AllocError::OutOfMemory {
            requested: bytes.len(),
        })?;
    result.extend_from_slice(bytes);
    Ok(result)
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    // HLS-D32. Only delivery advances the host's state. Track order is stable
    // across compatible runs even when their local IDs change.
    pub(super) fn announce_configuration(&mut self, p: &mut Packet) -> Result<(), Error> {
        let Some(index) = self.tracks.iter().position(|t| t.id == p.track_id) else {
            return Ok(());
        };
        // TS video carries its headers in band, where they can also change within a run.
        if matches!(self.inner, InnerDemuxer::Ts(_)) && self.tracks[index].kind == TrackKind::Video
        {
            return Ok(());
        }
        let new = &self.inner.tracks()[index].codec.extradata;
        let initial = &self.tracks[index].codec.extradata;
        let held = &mut self.announced[index];
        if new.is_empty() || new == held.as_ref().unwrap_or(initial) {
            return Ok(());
        }
        p.side_data
            .try_reserve(1)
            .map_err(|_| AllocError::OutOfMemory {
                requested: size_of::<SideData>(),
            })?;
        let data = copy_config(new)?;
        *held = if new == initial {
            None
        } else {
            Some(copy_config(new)?)
        };
        p.side_data.push(SideData {
            kind: SideDataKind::NewExtradata,
            id: 0,
            mapping_type: 0,
            data,
        });
        Ok(())
    }
}
