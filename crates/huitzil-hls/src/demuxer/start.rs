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
        self.pending_event = Some(ChainEvent::NotReady);
        Err(IoError::Other(SENTINEL_NOT_READY.into()))
    }

    pub(super) fn run_start_for(&self, idx: usize) -> usize {
        let segments = &self.playlist.segments;
        (1..=idx.min(segments.len().saturating_sub(1)))
            .rev()
            .find(|&i| {
                segments[i].discontinuity || !same_map(&segments[i].map, &segments[i - 1].map)
            })
            .unwrap_or(0)
    }

    fn hint_segment(&self, first: usize, hint: i64) -> Option<usize> {
        let prefix = &self.extinf_prefix_us;
        if hint < 0 || (hint == 0 && self.playlist.start.is_some()) || hint >= *prefix.last()? {
            return None;
        }
        let idx = prefix.partition_point(|&t| t <= hint).checked_sub(1)?;
        let k = (0..=idx).rev().find(|&i| !self.playlist.segments[i].gap)?;
        (k >= first && self.run_start_for(k) == 0).then_some(k)
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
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
