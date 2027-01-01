// SPDX-License-Identifier: MPL-2.0
//! HLS-D52. A player needs picture and sound to begin. If a segment keeps its sound behind all its pictures, that part
//! is fetched a second time beside the segment, and nobody waits for it.
use super::*;
use std::ops::Range;

/// How far ahead the sound has to lie for a request of its own.
const FAR: u64 = 512 << 10;
/// More than this isn't fetched twice.
const MOST: u64 = 4 << 20;

#[derive(Default)]
pub(super) struct Beside {
    /// Where the next bytes belong, if more may come.
    at: Option<u64>,
    /// The last segment that had such a request.
    segment: Option<usize>,
}

impl<F: SegmentFetcher> SharedChain<F> {
    fn drop_beside(&mut self) {
        if self.beside.at.take().is_some() {
            self.fetcher.beside(None);
        }
    }

    pub(super) fn reset_beside(&mut self) {
        self.drop_beside();
        self.beside.segment = None;
    }

    /// `sound` counts in the reader's bytes, like `virtual_pos`.
    fn ask_beside(&mut self, sound: Range<u64>) {
        self.drop_beside();
        let Some(&(start, idx)) = self.seg_starts.back() else {
            return;
        };
        let (Some(seg), Some(offset)) = (self.playlist.get(idx), sound.start.checked_sub(start))
        else {
            return;
        };
        let len = sound.end - sound.start;
        let (base, size) = seg.byte_range.unwrap_or((0, u64::MAX));
        let inside = offset.saturating_add(len) <= size;
        // With clearly less film before a segment than it has itself, its sound may come too late.
        let soon = self.film_to_play < 1.75 * seg.duration_secs;
        let far = sound.start.saturating_sub(self.virtual_pos) >= FAR;
        let once = self.beside.segment != Some(idx);
        if !soon || !far || !once || !inside || len > MOST || self.seg_decrypt.is_some() {
            return;
        }
        let req = SegmentRequest {
            uri: &seg.uri,
            byte_range: Some((base.saturating_add(offset), len)),
            kind: RequestKind::Media {
                sequence: seg.sequence,
            },
        };
        if self.fetcher.beside(Some(&req)) {
            self.beside = Beside {
                at: Some(sound.start),
                segment: Some(idx),
            };
        }
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// Asks for the sound of a fragment that was just begun, and hands over what has come of it.
    /// If that fails, the sound comes with the segment.
    pub(super) fn sound_beside(&mut self) {
        let InnerDemuxer::Mp4(mp4) = &mut self.inner else {
            return;
        };
        let chain = &mut *self.shared.borrow_mut();
        if chain.landing {
            return;
        }
        if let Some(sound) = mp4.sound_behind() {
            chain.ask_beside(sound);
        }
        if let Some(at) = &mut chain.beside.at {
            let mut bytes = Vec::new();
            let more = chain.fetcher.take_beside(&mut bytes);
            let wanted = matches!(mp4.add_beside(*at, &bytes), Ok(true));
            *at += bytes.len() as u64;
            if !more || !wanted {
                chain.drop_beside();
            }
        }
    }
}
