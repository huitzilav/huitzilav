// SPDX-License-Identifier: MPL-2.0
use super::*;

/// Options for [`HlsDemuxer::open_with`].
#[derive(Default)]
#[non_exhaustive]
pub struct OpenOptions {
    /// Imported EXT-X-DEFINE variables for EVENT reloads.
    pub imports: Option<BTreeMap<String, String>>,
    /// HLS-D29. Accept a primary keyframe this many microseconds before the target
    /// until changed with [`HlsDemuxer::set_seek_tolerance_us`]. Zero preserves the usual scan. Capped at i64::MAX.
    pub seek_tolerance_us: u64,
    /// Time from the listed start. Seek to `start_us() + hint` after open.
    pub start_time_us: Option<i64>,
    /// HLS-D46. When the host asked for the first list. [`OpenTimings`] count from here, or from
    /// the open without it.
    pub asked_at: Option<std::time::Instant>,
}

// HLS-D28: probe only the selected segment, then scan within the current snapshot.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Off,
    Probe(usize),
    Scan,
}

impl<F: SegmentFetcher> SharedChain<F> {
    pub(super) fn hint_boundary(&mut self) -> Result<usize, IoError> {
        self.pending_event = Some(Error::NotReady);
        Err(IoError::Other(SENTINEL_NOT_READY.into()))
    }

    fn hint_segment(&self, first: usize, hint: i64) -> Option<usize> {
        if hint >= self.playlist.end_us() {
            return None;
        }
        let k = self.playlist.select(hint, None)?;
        (k >= first
            && (self.playlist.rolling() || self.playlist.run(k) == Some(self.playlist.passthrough)))
        .then_some(k)
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// HLS-D28. After an open at `first`, the first playable segment: count from the first listed one, which
    /// can be a gap or empty, and keep what was read for a seek to the start. `first_us` is the listed time
    /// of `first`, because the open can read on until that segment has left the list.
    pub(super) fn keep_start(&mut self, first: usize, first_us: i64) {
        let chain = self.shared.borrow();
        let segment_of = |p: &Packet| chain.segment_at(p.pos).unwrap_or(first);
        let Some((picture, landed_us)) = self
            .buffered_packets
            .iter()
            .filter(|p| p.track_id == self.primary_track_id)
            .find_map(|p| Some((p, self.packet_time_us(p)?)))
        else {
            return;
        };
        let segment = segment_of(picture);
        let before_us = match chain.playlist.get(segment) {
            Some(_) => chain.playlist.time(segment),
            None => first_us,
        };
        let target_us = landed_us.saturating_sub(before_us);
        // A seek would land on sound from an earlier segment, and it passes over pictures without a time.
        let same_landing = picture.keyframe
            && self.buffered_packets.iter().all(|p| {
                std::ptr::eq(p, picture)
                    || p.track_id != self.primary_track_id && segment_of(p) == segment
            });
        self.hinted_landing = same_landing.then_some(Landing {
            landed_us,
            target_us,
            required_tolerance_us: 0,
        });
        drop(chain);
        self.base_offset_us = target_us;
    }

    /// HLS-D28: TS describes a track only in its data, which one segment may lack. An init segment describes all.
    fn ts_tracks_described(&self) -> bool {
        matches!(self.inner, InnerDemuxer::Mp4(_))
            || self.tracks.iter().all(|t| match t.kind {
                TrackKind::Audio => t.codec.audio.is_some(),
                TrackKind::Video => t.codec.video.is_some(),
                _ => true,
            })
    }

    pub(super) fn try_start(
        shared: &Rc<RefCell<SharedChain<F>>>,
        allocator: &SharedAllocator<A>,
        limits: Limits,
        first: usize,
        hint: i64,
        seek_tolerance_us: i64,
    ) -> Result<Option<Self>, Error> {
        let Some(k) = shared.borrow().hint_segment(first, hint) else {
            return Ok(None);
        };
        let diagnostics = shared.borrow().diagnostics.len();
        shared.borrow_mut().hint_phase = Phase::Probe(k);
        let attempt = Self::discover(
            shared.clone(),
            allocator.clone(),
            limits,
            k,
            true,
            seek_tolerance_us,
        )
        .and_then(|mut d| {
            if !d.ts_tracks_described() {
                return Err(Error::InvalidPlaylist("track without data"));
            }
            d.hinted_landing = Some(d.scan_for_landing(k, hint, true)?);
            Ok(d)
        });
        shared.borrow_mut().hint_phase = Phase::Off;
        match attempt {
            Ok(mut d) => {
                let run = shared.borrow().run;
                shared.borrow_mut().playlist.passthrough = run;
                d.finish_landing(true);
                Ok(Some(d))
            }
            Err(e @ (Error::Io(_) | Error::Alloc(_) | Error::LimitExceeded { .. })) => Err(e),
            Err(_) => {
                // reset_for_run resets sources and pending events on ordinary open.
                let mut chain = shared.borrow_mut();
                chain.diagnostics.truncate(diagnostics);
                chain.init_cache = InitCache::default();
                Ok(None)
            }
        }
    }
}
