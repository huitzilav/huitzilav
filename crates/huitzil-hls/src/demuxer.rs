// SPDX-License-Identifier: MPL-2.0
//! Pull-based HLS VOD / EVENT demuxer (`HlsDemuxer`).

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use huitzil_container::SeekOutcome;
use huitzil_container::isobmff::Mp4Demuxer;
use huitzil_container::mpegts::TsDemuxer;
use huitzil_core::{
    AllocError, Allocator, ByteSource, Diagnostic, IoError, Limits, Packet, PacketBuf, Rational,
    Track, TrackKind,
};

use crate::error::Error;
use crate::fetcher::{RequestKind, SegmentFetcher, SegmentRequest};
use crate::playlist::{MediaPlaylist, Playlist, SegmentMap, parse_with_options};

mod configuration;
mod empty;
mod fragment;
mod growing;
mod init;
mod opening;
mod start;
use init::InitCache;
use opening::OpeningRun;
pub use start::OpenOptions;
#[cfg(test)]
mod seek_parity;

const SENTINEL_NOT_READY: &str = "__huitzil_hls_not_ready__";
const SENTINEL_LIVE_WINDOW: &str = "__huitzil_hls_live_window__";
const MAX_BASE_OFFSET_PROBE_PACKETS: usize = 4096;
/// Default backward window for overlap detection when `EXT-X-TARGETDURATION` is absent (`HLS-D19`).
const DEFAULT_OVERLAP_WINDOW_US: i64 = 30_000_000;

fn same_map(a: &Option<Arc<SegmentMap>>, b: &Option<Arc<SegmentMap>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TrackOverlapState {
    /// Last emitted DTS (or PTS when DTS is absent) in track time-base ticks.
    high_water_ticks: Option<i64>,
    /// True while dropping overlapping packets on this track.
    in_overlap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunFormat {
    Empty,
    Ts,
    Fmp4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainEvent {
    NotReady,
    LiveWindow,
}

/// Shared allocator wrapper so `HlsDemuxer<F, A>` does not require `A: Clone`.
struct SharedAllocator<A>(Rc<RefCell<A>>);

impl<A> Clone for SharedAllocator<A> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<A: Allocator> Allocator for SharedAllocator<A> {
    fn alloc(&mut self, size: usize) -> Result<PacketBuf, AllocError> {
        self.0.borrow_mut().alloc(size)
    }
    fn alloc_copy(&mut self, bytes: &[u8]) -> Result<PacketBuf, AllocError> {
        self.0.borrow_mut().alloc_copy(bytes)
    }
}

/// State shared between `HlsDemuxer` and the active forward-only `ChainSource`.
struct SharedChain<F: SegmentFetcher> {
    #[cfg(test)]
    legacy_seek: bool,
    fetcher: F,
    playlist: MediaPlaylist,
    imports: Option<BTreeMap<String, String>>,
    limits: Limits,
    diagnostics: Vec<Diagnostic>,

    // Active run state.
    run_map: Option<Arc<SegmentMap>>,
    init_pending: bool,
    init_source: Option<F::Source>,
    init_pos: u64,
    init_cache: InitCache,

    /// Set during open and seek: the next segment is announced once they are done (`HLS-D09`).
    landing: bool,
    hint_phase: start::Phase,
    /// Where the current run was opened. Going on behind it always goes forward (`HLS-D33`).
    run_first_idx: usize,
    seg_idx: usize,
    /// Index of the segment currently supplying bytes (lags `seg_idx` across EOF until next segment opens).
    active_seg_idx: usize,
    seg_source: Option<F::Source>,
    seg_pos: u64,
    run_ended: bool,
    /// Virtual byte offset already consumed by the inner demuxer.
    virtual_pos: u64,
    /// Optional bytes already peeked at offset 0 for format sniffing.
    peek_buf: Vec<u8>,
    peek_pos: usize,

    /// Non-I/O event signaled across `ByteSource::read_at`.
    pending_event: Option<ChainEvent>,
    /// Sequence number of the segment currently being read (for `HLS-D05` error context).
    current_sequence: Option<u64>,
    /// Prefix sums of `EXTINF` durations in µs (`len == playlist.segments.len() + 1`).
    extinf_prefix_us: Vec<i64>,
    /// Running sum of `EXTINF` durations in seconds for extending `extinf_prefix_us` on EVENT reload.
    extinf_acc_secs: f64,
}

impl<F: SegmentFetcher> SharedChain<F> {
    fn reset_for_run(&mut self, start_idx: usize) {
        let run_map = self
            .playlist
            .segments
            .get(start_idx)
            .and_then(|s| s.map.clone());
        if let Some(map) = &run_map {
            self.init_cache.begin(map);
            #[cfg(test)]
            if self.legacy_seek {
                self.init_cache = InitCache::Disabled;
            }
        }
        self.run_map = run_map.clone();
        self.init_pending = run_map.is_some();
        self.init_source = None;
        self.init_pos = 0;
        self.run_first_idx = start_idx;
        self.seg_idx = start_idx;
        self.active_seg_idx = start_idx;
        self.seg_source = None;
        self.seg_pos = 0;
        self.run_ended = false;
        self.virtual_pos = 0;
        self.peek_buf.clear();
        self.peek_pos = 0;
        self.pending_event = None;
        self.current_sequence = self.playlist.segments.get(start_idx).map(|s| s.sequence);
    }

    /// Announce the next media segment in the same run (`HLS-D09`).
    fn notify_upcoming(&mut self, current_idx: usize) {
        let next_idx = current_idx.saturating_add(1);
        let Some(next_seg) = self.playlist.segments.get(next_idx) else {
            return;
        };
        if next_seg.gap || next_seg.discontinuity || !same_map(&next_seg.map, &self.run_map) {
            return;
        }
        let req = SegmentRequest {
            uri: &next_seg.uri,
            byte_range: next_seg.byte_range,
            kind: RequestKind::Media {
                sequence: next_seg.sequence,
            },
        };
        self.fetcher.upcoming(&req);
    }

    /// Reload an EVENT playlist when we reach the end of listed segments (`HLS-D14`).
    fn try_reload_event(&mut self) -> Result<bool, IoError> {
        let maybe_bytes = self.fetcher.reload_playlist()?;
        let Some(bytes) = maybe_bytes else {
            self.pending_event = Some(ChainEvent::NotReady);
            return Err(IoError::Other(SENTINEL_NOT_READY.to_string()));
        };

        let parsed = parse_with_options(
            &bytes,
            self.fetcher.reload_uri().unwrap_or(&self.playlist.uri),
            self.imports.as_ref(),
            &self.limits,
        )
        .map_err(|e| IoError::Other(e.to_string()))?;

        let Playlist::Media(mut new_pl) = parsed.playlist else {
            return Err(IoError::Other(
                "reloaded playlist is not a media playlist".to_string(),
            ));
        };
        self.diagnostics.extend(parsed.diagnostics);

        // HLS-D14: EVENT playlists only append; dropping earlier segments is a live window.
        if new_pl.media_sequence > self.playlist.media_sequence
            || new_pl.segments.len() < self.playlist.segments.len()
        {
            self.pending_event = Some(ChainEvent::LiveWindow);
            return Err(IoError::Other(SENTINEL_LIVE_WINDOW.to_string()));
        }

        let had_len = self.playlist.segments.len();
        // HLS-D35: the same map may resolve to a different address after a
        // redirect. Rebase the existing run by position so it does not split
        // at the first appended segment. A new MAP tag still starts a run.
        if self.playlist.uri != new_pl.uri {
            let index = self.seg_idx.min(had_len.saturating_sub(1));
            if let Some(old) = self.playlist.segments.get(index)
                && same_map(&self.run_map, &old.map)
            {
                self.run_map = new_pl.segments[index].map.clone();
            }
            for (old, new) in self.playlist.segments.iter_mut().zip(&mut new_pl.segments) {
                old.uri = std::mem::take(&mut new.uri);
                old.map = new.map.take();
            }
            self.playlist.uri = new_pl.uri;
        }
        self.playlist.target_duration = new_pl.target_duration;
        if new_pl.segments.len() > had_len {
            let added = new_pl.segments.len() - had_len;
            self.playlist
                .segments
                .try_reserve(added)
                .map_err(|_| IoError::Other("allocation failed extending playlist".to_string()))?;
            self.extinf_prefix_us.try_reserve(added).map_err(|_| {
                IoError::Other("allocation failed extending EXTINF prefix sums".to_string())
            })?;
            self.playlist.end_list = new_pl.end_list;
            for seg in new_pl.segments.into_iter().skip(had_len) {
                self.extinf_acc_secs += seg.duration_secs;
                self.extinf_prefix_us
                    .push((self.extinf_acc_secs * 1_000_000.0).round() as i64);
                self.playlist.segments.push(seg);
            }
            // HLS-D22: a seek can extend the list while the reader is parked
            // at its old end. Respect the same run boundary on the next read.
            if self.seg_idx == had_len {
                let next = &self.playlist.segments[had_len];
                self.run_ended = next.discontinuity || !same_map(&next.map, &self.run_map);
            }
            return Ok(true);
        }

        self.playlist.end_list = new_pl.end_list;
        if self.playlist.end_list {
            Ok(false)
        } else {
            self.pending_event = Some(ChainEvent::NotReady);
            Err(IoError::Other(SENTINEL_NOT_READY.to_string()))
        }
    }

    fn read_next_chunk(&mut self, buf: &mut [u8]) -> Result<usize, IoError> {
        if buf.is_empty() {
            return Ok(0);
        }

        // Serve any bytes already peeked during format sniffing.
        if self.peek_pos < self.peek_buf.len() {
            let avail = self.peek_buf.len() - self.peek_pos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.peek_buf[self.peek_pos..self.peek_pos + n]);
            self.peek_pos += n;
            self.virtual_pos = self.virtual_pos.saturating_add(n as u64);
            return Ok(n);
        }

        loop {
            // 1. Init segment (EXT-X-MAP) if pending.
            if self.init_pending {
                let n = self.read_init(buf)?;
                if n != 0 {
                    self.init_pos = self.init_pos.saturating_add(n as u64);
                    self.virtual_pos = self.virtual_pos.saturating_add(n as u64);
                    return Ok(n);
                }
                self.init_source = None;
                self.init_pending = false;
                self.init_pos = 0;
            }

            if self.run_ended {
                return Ok(0);
            }

            // HLS-D28: do not borrow a timestamp from the following segment.
            if let start::Phase::Probe(k) = self.hint_phase
                && self.seg_idx > k
                && self.seg_idx < self.playlist.segments.len()
            {
                return self.hint_boundary();
            }

            // 2. Skip any GAP segments (`HLS-D16`).
            while let Some(seg) = self.playlist.segments.get(self.seg_idx) {
                if seg.gap {
                    self.diagnostics.push(Diagnostic {
                        rule: "HLS-D16",
                        offset: seg.sequence,
                        track: None,
                    });
                    self.seg_idx += 1;
                    // Check if the next segment starts a new run.
                    if let Some(next_seg) = self.playlist.segments.get(self.seg_idx)
                        && (next_seg.discontinuity || !same_map(&next_seg.map, &self.run_map))
                    {
                        self.run_ended = true;
                        return Ok(0);
                    }
                } else {
                    break;
                }
            }

            // 3. Check if we reached the end of listed segments.
            if self.seg_idx >= self.playlist.segments.len() {
                if self.playlist.end_list {
                    self.run_ended = true;
                    return Ok(0);
                }
                if self.hint_phase != start::Phase::Off {
                    return self.hint_boundary();
                }
                let got_new = self.try_reload_event()?;
                if !got_new || self.run_ended {
                    self.run_ended = true;
                    return Ok(0);
                }
                continue;
            }

            // 4. Open current media segment if not yet open (`HLS-D17` retry-safe).
            if self.seg_source.is_none() {
                let seg = &self.playlist.segments[self.seg_idx];
                self.current_sequence = Some(seg.sequence);
                let req = SegmentRequest {
                    uri: &seg.uri,
                    byte_range: seg.byte_range,
                    kind: RequestKind::Media {
                        sequence: seg.sequence,
                    },
                };
                let mut src = self.fetcher.open(&req)?;
                if self.seg_pos > 0 && !src.seekable() {
                    skip_forward_bytes(&mut src, self.seg_pos)?;
                }
                self.seg_source = Some(src);
                self.active_seg_idx = self.seg_idx;
                if self.seg_pos == 0 && !self.landing {
                    let idx = self.seg_idx;
                    self.notify_upcoming(idx);
                }
            }

            // 5. Read from current media segment.
            if let Some(src) = self.seg_source.as_mut() {
                match src.read_at(self.seg_pos, buf) {
                    Ok(n) if n > 0 => {
                        self.active_seg_idx = self.seg_idx;
                        self.seg_pos = self.seg_pos.saturating_add(n as u64);
                        self.virtual_pos = self.virtual_pos.saturating_add(n as u64);
                        return Ok(n);
                    }
                    Ok(_) => {
                        // Media segment EOF -> advance to next segment.
                        self.seg_source = None;
                        self.seg_pos = 0;
                        self.seg_idx += 1;

                        // Stop this run if the next segment starts a discontinuity or new EXT-X-MAP (`HLS-D11`).
                        if let Some(next_seg) = self.playlist.segments.get(self.seg_idx)
                            && (next_seg.discontinuity || !same_map(&next_seg.map, &self.run_map))
                        {
                            self.run_ended = true;
                            return Ok(0);
                        }
                    }
                    Err(e) => {
                        // HLS-D17: drop broken source, keep seg_pos so retry reopens and resumes.
                        self.seg_source = None;
                        return Err(e);
                    }
                }
            }
        }
    }
}

/// Forward-only `ByteSource` chaining the segments of a single HLS run (`HLS-D08`).
struct ChainSource<F: SegmentFetcher> {
    shared: Rc<RefCell<SharedChain<F>>>,
}

impl<F: SegmentFetcher> ByteSource for ChainSource<F> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let mut st = self.shared.borrow_mut();
        if offset < st.virtual_pos {
            return Err(IoError::Other(
                "backwards read on forward-only HLS source".to_string(),
            ));
        }
        // Skip forward if needed (forward-only contract).
        if offset > st.virtual_pos {
            let mut to_skip = offset - st.virtual_pos;
            let mut discard = [0u8; 4096];
            while to_skip > 0 {
                let chunk = (to_skip as usize).min(discard.len());
                let n = st.read_next_chunk(&mut discard[..chunk])?;
                if n == 0 {
                    return Ok(0);
                }
                to_skip -= n as u64;
            }
        }
        st.read_next_chunk(buf)
    }

    fn size(&self) -> Option<u64> {
        None
    }

    fn seekable(&self) -> bool {
        false
    }

    fn resident(&self, offset: u64, len: u64) -> bool {
        let st = self.shared.borrow();
        let Some(skip) = offset.checked_sub(st.virtual_pos) else {
            return false;
        };
        let cached = (st.peek_buf.len() - st.peek_pos) as u64;
        let needed = skip.saturating_add(len).saturating_sub(cached);
        if needed == 0 {
            return true;
        }
        // A forward read must also consume the bytes it skips.
        let (source, pos) = if st.init_pending {
            (&st.init_source, st.init_pos)
        } else {
            (&st.seg_source, st.seg_pos)
        };
        source.as_ref().is_none_or(|src| src.resident(pos, needed))
    }

    fn aborted(&self) -> bool {
        let st = self.shared.borrow();
        if let Some(src) = st.seg_source.as_ref()
            && src.aborted()
        {
            return true;
        }
        if let Some(src) = st.init_source.as_ref()
            && src.aborted()
        {
            return true;
        }
        false
    }
}

enum InnerDemuxer<F: SegmentFetcher, A: Allocator> {
    Empty,
    Mp4(Box<Mp4Demuxer<ChainSource<F>, SharedAllocator<A>>>),
    Ts(Box<TsDemuxer<ChainSource<F>, SharedAllocator<A>>>),
}

impl<F: SegmentFetcher, A: Allocator> InnerDemuxer<F, A> {
    fn tracks(&self) -> &[Track] {
        match self {
            Self::Empty => &[],
            Self::Mp4(d) => d.tracks(),
            Self::Ts(d) => d.tracks(),
        }
    }

    fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        match self {
            Self::Empty => Vec::new(),
            Self::Mp4(d) => d.take_diagnostics(),
            Self::Ts(d) => d.take_diagnostics(),
        }
    }

    fn read_packet(
        &mut self,
        shared: &Rc<RefCell<SharedChain<F>>>,
    ) -> Result<Option<Packet>, Error> {
        match self {
            Self::Empty => Ok(None),
            Self::Mp4(d) => d.read_packet().map_err(|e| map_mp4_err(e, shared)),
            Self::Ts(d) => d.read_packet().map_err(|e| map_ts_err(e, shared)),
        }
    }
}

fn map_io_err<F: SegmentFetcher>(e: IoError, shared: &Rc<RefCell<SharedChain<F>>>) -> Error {
    if let Some(ev) = shared.borrow_mut().pending_event.take() {
        return match ev {
            ChainEvent::NotReady => Error::NotReady,
            ChainEvent::LiveWindow => Error::Unsupported("live window"),
        };
    }
    if let IoError::Other(ref msg) = e {
        if msg == SENTINEL_NOT_READY {
            return Error::NotReady;
        }
        if msg == SENTINEL_LIVE_WINDOW {
            return Error::Unsupported("live window");
        }
    }
    Error::Io(e)
}

fn map_mp4_err<F: SegmentFetcher>(
    e: huitzil_container::isobmff::Error,
    shared: &Rc<RefCell<SharedChain<F>>>,
) -> Error {
    match e {
        huitzil_container::isobmff::Error::Io(io) => map_io_err(io, shared),
        huitzil_container::isobmff::Error::Alloc(a) => Error::Alloc(a),
        huitzil_container::isobmff::Error::LimitExceeded {
            what,
            limit,
            actual,
        } => Error::LimitExceeded {
            what,
            limit,
            actual,
        },
        other => Error::Container {
            sequence: shared.borrow().current_sequence,
            detail: other.to_string(),
        },
    }
}

fn map_ts_err<F: SegmentFetcher>(
    e: huitzil_container::mpegts::Error,
    shared: &Rc<RefCell<SharedChain<F>>>,
) -> Error {
    match e {
        huitzil_container::mpegts::Error::Io(io) => map_io_err(io, shared),
        huitzil_container::mpegts::Error::Alloc(a) => Error::Alloc(a),
        huitzil_container::mpegts::Error::LimitExceeded {
            what,
            limit,
            actual,
        } => Error::LimitExceeded {
            what,
            limit,
            actual,
        },
        other => Error::Container {
            sequence: shared.borrow().current_sequence,
            detail: other.to_string(),
        },
    }
}

/// Pull-based HLS VOD and EVENT demuxer.
pub struct HlsDemuxer<F: SegmentFetcher, A: Allocator> {
    shared: Rc<RefCell<SharedChain<F>>>,
    allocator: SharedAllocator<A>,
    limits: Limits,
    tracks: Vec<Track>,
    announced: Vec<Option<Vec<u8>>>,
    /// Maps the active inner demuxer's track IDs onto `self.tracks` IDs by position (`HLS-D12`).
    track_id_map: Vec<(u32, u32)>,
    primary_track_id: u32,
    inner: InnerDemuxer<F, A>,
    buffered_packets: VecDeque<Packet>,
    /// Run whose opening failed or stalled, to start again on the next read (`HLS-D27`).
    unopened_run: Option<usize>,
    /// That run once its tracks are known, kept across a failed read (`HLS-D27`).
    opening_run: Option<OpeningRun<F, A>>,
    seek_tolerance_us: i64,
    hinted_landing: Option<Landing>,
    /// Offset in µs between playlist time 0 and segment 0's first primary-track timestamp.
    base_offset_us: i64,
    /// Offset in µs added to the current run's packet timestamps (0 for run 0).
    run_offset_us: i64,
    /// Observed first primary-track timestamp (output timeline, µs) per segment index (`HLS-D13`).
    observed_seg_starts: BTreeMap<usize, i64>,
    /// Largest emitted primary-track PTS (or DTS if PTS absent) on output timeline (µs) (`HLS-D11`).
    max_primary_time_us: Option<i64>,
    /// Duration (µs) of the packet that set `max_primary_time_us`, when known (`HLS-D11`).
    max_primary_duration_us: Option<i64>,
    /// Last emitted primary-track DTS (or PTS if DTS absent) on output timeline (µs) (`HLS-D11`).
    last_primary_dts_us: Option<i64>,
    /// Last observed positive frame interval (µs) from primary-track DTS deltas (`HLS-D11`).
    last_primary_interval_us: Option<i64>,
    /// Smallest positive keyframe interval (µs) observed on the primary track (`HLS-D13`).
    min_primary_kf_interval_us: Option<i64>,
    /// Last primary-track keyframe timestamp (µs, output timeline) in the current continuous scan (`HLS-D13`).
    last_primary_kf_us: Option<i64>,
    /// Minimum timestamp (µs, output timeline) for non-primary packets after a seek (`HLS-D13`).
    seek_non_primary_floor_us: Option<i64>,
    /// Non-primary tracks that reached `seek_non_primary_floor_us`; the floor no longer applies to them,
    /// so a later timestamp reset inside the run (`HLS-D19`) is not filtered.
    seek_floor_passed: Vec<u32>,
    /// Per-track overlap high-water marks (`HLS-D19`), indexed by output `track_id`.
    track_overlap: BTreeMap<u32, TrackOverlapState>,
    /// Segment sequence for which an `HLS-D19` overlap-drop diagnostic was last emitted.
    last_overlap_diag_seq: Option<u64>,
    /// Pending diagnostics collected from playlist, chain, and inner demuxers.
    diagnostics: Vec<Diagnostic>,
}

#[derive(Clone, Copy)]
struct Landing {
    landed_us: i64,
    target_us: i64,
    required_tolerance_us: i64,
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// Open an HLS media playlist with the given host [`SegmentFetcher`], [`Allocator`], and [`Limits`].
    pub fn open(
        fetcher: F,
        allocator: A,
        limits: Limits,
        playlist: MediaPlaylist,
    ) -> Result<Self, Error> {
        Self::open_with_imports(fetcher, allocator, limits, playlist, None)
    }

    /// Open an HLS media playlist, providing optional imported `EXT-X-DEFINE` variables for EVENT reloads.
    pub fn open_with_imports(
        fetcher: F,
        allocator: A,
        limits: Limits,
        playlist: MediaPlaylist,
        imports: Option<BTreeMap<String, String>>,
    ) -> Result<Self, Error> {
        Self::open_with(
            fetcher,
            allocator,
            limits,
            playlist,
            OpenOptions {
                imports,
                ..Default::default()
            },
        )
    }

    /// Open with optional playlist imports and an initial playlist position.
    pub fn open_with(
        fetcher: F,
        allocator: A,
        limits: Limits,
        playlist: MediaPlaylist,
        options: OpenOptions,
    ) -> Result<Self, Error> {
        let imports = options.imports;
        let seek_tolerance_us = i64::try_from(options.seek_tolerance_us).unwrap_or(i64::MAX);
        // HLS-D06: encryption is out of scope.
        for seg in &playlist.segments {
            if seg.key.as_ref().is_some_and(|k| k.is_encrypted()) {
                return Err(Error::Unsupported("encrypted HLS stream"));
            }
        }

        if playlist.segments.is_empty() {
            // HLS-D23: the host may retry open when the first segment appears.
            if !playlist.end_list {
                return Err(Error::NotReady);
            }
            return Err(Error::InvalidPlaylist("media playlist has no segments"));
        }

        let initial_diags = playlist.diagnostics.clone();
        let start_offset = playlist.start;

        let prefix_len = playlist.segments.len().saturating_add(1);
        let mut extinf_prefix_us = Vec::new();
        extinf_prefix_us.try_reserve(prefix_len).map_err(|_| {
            Error::Alloc(AllocError::OutOfMemory {
                requested: prefix_len.saturating_mul(std::mem::size_of::<i64>()),
            })
        })?;
        extinf_prefix_us.push(0);
        let mut extinf_acc_secs = 0.0f64;
        for seg in &playlist.segments {
            extinf_acc_secs += seg.duration_secs;
            extinf_prefix_us.push((extinf_acc_secs * 1_000_000.0).round() as i64);
        }

        let shared = Rc::new(RefCell::new(SharedChain {
            #[cfg(test)]
            legacy_seek: false,
            fetcher,
            playlist,
            imports,
            limits,
            diagnostics: initial_diags,
            run_map: None,
            init_pending: false,
            init_source: None,
            init_pos: 0,
            init_cache: InitCache::default(),
            landing: true,
            hint_phase: start::Phase::Off,
            run_first_idx: 0,
            seg_idx: 0,
            active_seg_idx: 0,
            seg_source: None,
            seg_pos: 0,
            run_ended: false,
            virtual_pos: 0,
            peek_buf: Vec::new(),
            peek_pos: 0,
            pending_event: None,
            current_sequence: None,
            extinf_prefix_us,
            extinf_acc_secs,
        }));

        let first_idx = find_next_non_gap(&shared, 0)?;
        let shared_alloc = SharedAllocator(Rc::new(RefCell::new(allocator)));
        if let Some(hint) = options.start_time_us
            && let Some(mut d) = Self::try_start(
                &shared,
                &shared_alloc,
                limits,
                first_idx,
                hint,
                seek_tolerance_us,
            )?
        {
            d.fill_buffered_hdr();
            return Ok(d);
        }
        let mut demuxer = Self::discover(
            shared,
            shared_alloc,
            limits,
            first_idx,
            false,
            seek_tolerance_us,
        )?;

        // HLS-D15: honour EXT-X-START on open.
        if let Some(start) = start_offset {
            let total_dur_us = demuxer.listed_duration_us();
            let offset_us = (start.time_offset * 1_000_000.0) as i64;
            let target_us = if start.time_offset >= 0.0 {
                demuxer.base_offset_us.saturating_add(offset_us)
            } else {
                demuxer
                    .base_offset_us
                    .saturating_add(total_dur_us)
                    .saturating_add(offset_us)
            };
            demuxer.seek(target_us)?;
        }
        demuxer.fill_buffered_hdr();
        demuxer.finish_landing(true);

        Ok(demuxer)
    }

    // HLS-D30. Leave the first buffered keyframe in place for playback.
    fn fill_buffered_hdr(&mut self) {
        if let Some(track) = self
            .tracks
            .iter_mut()
            .find(|t| t.id == self.primary_track_id)
            && track
                .codec
                .video
                .as_ref()
                .is_some_and(|v| v.content_light.is_none() || v.mastering_display.is_none())
            && let Some(packet) = self
                .buffered_packets
                .iter()
                .find(|p| p.track_id == self.primary_track_id && p.keyframe)
        {
            huitzil_container::fill_keyframe_hdr(&mut track.codec, packet.data.as_slice());
        }
    }

    fn discover(
        shared: Rc<RefCell<SharedChain<F>>>,
        shared_alloc: SharedAllocator<A>,
        limits: Limits,
        first_idx: usize,
        for_seek: bool,
        seek_tolerance_us: i64,
    ) -> Result<Self, Error> {
        let (first_idx, inner) =
            empty::discover_media(&shared, &shared_alloc, limits, first_idx, for_seek)?;
        let tracks = inner.tracks().to_vec();
        if tracks.is_empty() {
            return Err(Error::InvalidPlaylist("no tracks discovered in HLS stream"));
        }
        let primary_track_id = select_primary_track(&tracks);

        let track_id_map = tracks.iter().map(|t| (t.id, t.id)).collect();

        let mut d = Self {
            shared,
            allocator: shared_alloc,
            limits,
            announced: vec![None; tracks.len()],
            tracks,
            track_id_map,
            primary_track_id,
            inner,
            buffered_packets: VecDeque::new(),
            unopened_run: None,
            opening_run: None,
            seek_tolerance_us,
            hinted_landing: None,
            base_offset_us: 0,
            run_offset_us: 0,
            observed_seg_starts: BTreeMap::new(),
            max_primary_time_us: None,
            max_primary_duration_us: None,
            last_primary_dts_us: None,
            last_primary_interval_us: None,
            min_primary_kf_interval_us: None,
            last_primary_kf_us: None,
            seek_non_primary_floor_us: None,
            seek_floor_passed: Vec::new(),
            track_overlap: BTreeMap::new(),
            last_overlap_diag_seq: None,
            diagnostics: Vec::new(),
        };
        if !for_seek {
            d.establish_base_offset(first_idx)?;
        }
        Ok(d)
    }

    /// Discovered tracks.
    #[must_use]
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Drain all diagnostics collected so far.
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        let mut out = std::mem::take(&mut self.diagnostics);
        out.extend(self.inner.take_diagnostics());
        out.extend(std::mem::take(&mut self.shared.borrow_mut().diagnostics));
        out
    }

    /// Read the next demuxed packet, or `Ok(None)` at end of stream.
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        self.hinted_landing = None;
        loop {
            let mut pkt = if let Some(pkt) = self.buffered_packets.pop_front() {
                pkt
            } else if let Some(start_idx) = self.unopened_run {
                self.switch_to_discontinuity_run(start_idx)?;
                continue;
            } else {
                match self.inner.read_packet(&self.shared)? {
                    Some(mut pkt) => {
                        self.rewrite_track_id(&mut pkt);
                        self.apply_run_offset(&mut pkt);
                        pkt
                    }
                    None => {
                        // Current run ended. Check if there is a next run (discontinuity / map change).
                        let next_idx = self.shared.borrow_mut().leave_run();

                        let has_more = {
                            let st = self.shared.borrow();
                            next_idx < st.playlist.segments.len()
                        };

                        if !has_more {
                            let end_list = self.shared.borrow().playlist.end_list;
                            if end_list {
                                return Ok(None);
                            }
                            // EVENT playlist: try reload.
                            let reload_res = self.shared.borrow_mut().try_reload_event();
                            match reload_res {
                                Ok(true) => {}
                                Ok(false) => return Ok(None),
                                Err(e) => return Err(map_io_err(e, &self.shared)),
                            }
                        }

                        // Advance to next non-gap segment.
                        let start_idx = match find_next_non_gap(&self.shared, next_idx) {
                            Ok(idx) => idx,
                            Err(_) => return Ok(None),
                        };

                        self.switch_to_discontinuity_run(start_idx)?;
                        continue;
                    }
                }
            };

            // HLS-D13: after a seek, drop non-primary packets before `landed_us` even if they
            // were not yet read during the seek scan (e.g. early keyframe stop).
            if let Some(floor_us) = self.seek_non_primary_floor_us
                && pkt.track_id != self.primary_track_id
                && !self.seek_floor_passed.contains(&pkt.track_id)
                && let Some(t_us) = self.packet_time_us(&pkt)
            {
                if t_us < floor_us {
                    continue;
                }
                self.seek_floor_passed.push(pkt.track_id);
            }

            // HLS-D19: drop overlapping packets within the backward window; pass through larger resets.
            if !self.check_overlap_and_record(&pkt) {
                continue;
            }
            self.announce_configuration(&mut pkt)?;
            return Ok(Some(pkt));
        }
    }

    /// HLS-D29. Change the tolerance for subsequent seeks, capped at i64::MAX.
    /// This makes no requests and leaves buffered packets intact.
    pub fn set_seek_tolerance_us(&mut self, tolerance_us: u64) {
        self.seek_tolerance_us = i64::try_from(tolerance_us).unwrap_or(i64::MAX);
    }

    /// Seek on the packet clock (`HLS-D13`, `HLS-D21`, `HLS-D22`).
    ///
    /// Returns `SeekOutcome::Done { landed_us }` on success. A growing list can
    /// return [`Error::NotReady`] until more segments are listed.
    pub fn seek(&mut self, target_us: i64) -> Result<SeekOutcome, Error> {
        // HLS-D28: the scan already proved this landing and retained the packets.
        if let Some(Landing {
            landed_us,
            target_us: end,
            required_tolerance_us,
        }) = self.hinted_landing
            && self.seek_tolerance_us >= required_tolerance_us
            && (target_us == end || (landed_us..end).contains(&target_us))
        {
            // HLS-D28: a zero hint preserves leading packets until the host actually seeks.
            if self.seek_non_primary_floor_us.is_none() {
                while self
                    .buffered_packets
                    .front()
                    .is_some_and(|p| p.track_id != self.primary_track_id)
                {
                    self.buffered_packets.pop_front();
                }
                self.filter_landing(landed_us);
            }
            return Ok(SeekOutcome::Done { landed_us });
        }
        self.hinted_landing = None;
        self.prepare_seek(target_us)?;
        self.shared.borrow_mut().landing = true;
        #[cfg(test)]
        if self.shared.borrow().legacy_seek {
            self.shared.borrow_mut().landing = false;
        }
        let result = self.seek_inner(target_us);
        self.finish_landing(result.is_ok());
        result
    }

    /// End an open or seek and announce the segment after the one being read (`HLS-D09`).
    fn finish_landing(&mut self, landed: bool) {
        let mut chain = self.shared.borrow_mut();
        let held_back = std::mem::take(&mut chain.landing);
        // HLS-D28: a TS probe may consume the segment and land from queued packets.
        if held_back && landed && (chain.seg_source.is_some() || self.hinted_landing.is_some()) {
            let active = chain.active_seg_idx;
            chain.notify_upcoming(active);
        }
    }

    fn reset_seek_state(&mut self) {
        self.buffered_packets.clear();
        self.unopened_run = None;
        self.reset_overlap_state();
        self.max_primary_time_us = None;
        self.max_primary_duration_us = None;
        self.last_primary_dts_us = None;
        self.last_primary_interval_us = None;
        self.last_primary_kf_us = None;
        self.seek_non_primary_floor_us = None;
        self.seek_floor_passed.clear();
    }

    fn seek_inner(&mut self, target_us: i64) -> Result<SeekOutcome, Error> {
        let seg_count = self.shared.borrow().playlist.segments.len();
        if seg_count == 0 {
            return Err(Error::InvalidPlaylist("cannot seek in empty playlist"));
        }

        // 1. Pick segment whose playlist time range contains target_us.
        let seg_idx = self.segment_index_for_time(target_us);
        let landing = self.scan_for_landing(seg_idx, target_us, false)?;
        Ok(SeekOutcome::Done {
            landed_us: landing.landed_us,
        })
    }

    // HLS-D28 supplies a playlist position and an already open segment.
    // Ordinary seeks and step-backs open the segment here on the packet clock.
    fn scan_for_landing(
        &mut self,
        mut seg_idx: usize,
        mut target_us: i64,
        mut probing_hint: bool,
    ) -> Result<Landing, Error> {
        let zero_hint = probing_hint && target_us == 0;
        // 2. Open segment and step back if its first primary-track PTS is past target_us (`HLS-D13`).
        let mut step_backs = 0usize;
        let mut first_batch: VecDeque<Packet> = VecDeque::new();

        loop {
            let align_playlist_us = if probing_hint {
                None
            } else {
                self.open_run_for_seek(seg_idx)?
            };
            if !probing_hint && step_backs == 0 {
                self.reset_seek_state();
            }
            self.last_primary_kf_us = None;
            self.run_offset_us = 0;

            first_batch.clear();
            let mut first_batch_bytes: u64 = 0;
            let mut first_primary_raw_us: Option<i64> = None;
            let mut first_other_raw_us: Option<i64> = None;

            while first_primary_raw_us.is_none()
                && first_batch.len() < self.limits.max_hls_seek_hold_packets
                && first_batch_bytes < self.limits.max_hls_seek_hold_bytes
            {
                match self.inner.read_packet(&self.shared)? {
                    Some(mut pkt) => {
                        self.rewrite_track_id(&mut pkt);
                        let t_us = self.packet_time_us(&pkt);
                        if pkt.track_id == self.primary_track_id {
                            // HLS-D28: the fallback timestamp alone does not prove a keyframe.
                            if zero_hint && (!pkt.keyframe || t_us.is_none()) {
                                return Err(Error::InvalidPlaylist("no initial keyframe"));
                            }
                            first_primary_raw_us = t_us;
                        } else if first_other_raw_us.is_none() {
                            first_other_raw_us = t_us;
                        }
                        first_batch_bytes = first_batch_bytes.saturating_add(pkt.data.len() as u64);
                        first_batch.push_back(pkt);
                        // Stop once the byte reader has moved past `seg_idx`: searching further
                        // segments for a missing primary timestamp is pointless because the
                        // fallback (another track's first timestamp or playlist position) is
                        // already known from this segment. Checking `active_seg_idx` (the byte
                        // reader's segment) means a few buffered bytes near the end of `seg_idx`
                        // may remain unparsed when the reader crosses over, which is acceptable
                        // because the fallback still lands within `seg_idx` (`HLS-D13`).
                        if first_primary_raw_us.is_none()
                            && self.shared.borrow().active_seg_idx > seg_idx
                        {
                            break;
                        }
                    }
                    None => break,
                }
            }

            if probing_hint {
                probing_hint = false;
                let first = first_primary_raw_us
                    .ok_or(Error::InvalidPlaylist("missing primary timestamp"))?;
                self.base_offset_us = first.saturating_sub(self.playlist_time_us_before(seg_idx));
                target_us = self.base_offset_us.saturating_add(target_us);
                self.shared.borrow_mut().hint_phase = start::Phase::Scan;
            }
            if first_primary_raw_us.is_none() {
                let fallback_landed_us = if let Some(other_raw_us) = first_other_raw_us {
                    self.run_offset_us = match align_playlist_us {
                        Some(pl_us) => pl_us.saturating_sub(other_raw_us),
                        None => 0,
                    };
                    for pkt in &mut first_batch {
                        self.apply_run_offset(pkt);
                    }
                    other_raw_us.saturating_add(self.run_offset_us)
                } else {
                    self.run_offset_us = 0;
                    self.estimated_segment_start_us(seg_idx)
                };
                self.diagnostics.push(Diagnostic {
                    rule: "HLS-D13",
                    offset: self.shared.borrow().current_sequence.unwrap_or(0),
                    track: Some(self.primary_track_id),
                });
                self.buffered_packets = first_batch;
                return Ok(Landing {
                    landed_us: fallback_landed_us,
                    target_us,
                    required_tolerance_us: 0,
                });
            }

            // Compute post-discontinuity offset from the segment's first primary-track timestamp (`HLS-D11`, `HLS-D13`).
            self.run_offset_us = match (align_playlist_us, first_primary_raw_us) {
                (Some(pl_us), Some(raw_us)) => pl_us.saturating_sub(raw_us),
                _ => 0,
            };
            for pkt in &mut first_batch {
                self.apply_run_offset(pkt);
                if pkt.track_id == self.primary_track_id
                    && pkt.keyframe
                    && let Some(t_us) = self.packet_time_us(pkt)
                {
                    self.record_primary_keyframe(t_us);
                }
            }
            let first_primary_pts_us =
                first_primary_raw_us.map(|raw| raw.saturating_add(self.run_offset_us));
            if let Some(first_us) = first_primary_pts_us {
                self.record_observed_seg_start(seg_idx, first_us, true);
            }

            if let Some(first_us) = first_primary_pts_us
                && first_us > target_us
                && seg_idx > 0
                && step_backs < self.limits.max_hls_seek_step_backs
                && let Some(prev_idx) = self.prev_non_gap(seg_idx)
            {
                seg_idx = prev_idx;
                step_backs += 1;
                continue;
            }
            break;
        }

        // 3. Scan forward to land on the primary track's last keyframe <= target_us.
        let mut held: VecDeque<Packet> = VecDeque::new();
        let mut held_bytes: u64 = 0;
        let mut required_tolerance_us = 0;
        let mut landed_us: Option<i64> = None;
        let mut fallback_first_us: Option<i64> = None;
        let mut scanned_packets: usize = 0;
        let max_scan_packets = self.limits.max_hls_seek_hold_packets.saturating_mul(4);

        loop {
            let next_pkt = if let Some(p) = first_batch.pop_front() {
                Some(p)
            } else {
                match self.inner.read_packet(&self.shared) {
                    Ok(Some(mut p)) => {
                        self.rewrite_track_id(&mut p);
                        self.apply_run_offset(&mut p);
                        Some(p)
                    }
                    Ok(None) => None,
                    // HLS-D21: keep the inner reader (including any open PES) for retry.
                    Err(Error::NotReady) if landed_us.is_some() => break,
                    Err(e) => return Err(e),
                }
            };

            let Some(pkt) = next_pkt else {
                break;
            };

            scanned_packets = scanned_packets.saturating_add(1);
            let pkt_us = self.packet_time_us(&pkt);
            let is_primary = pkt.track_id == self.primary_track_id;

            if is_primary && let Some(t_us) = pkt_us {
                if pkt.keyframe {
                    self.record_primary_keyframe(t_us);
                }
                if fallback_first_us.is_none() {
                    fallback_first_us = Some(t_us);
                }
                if pkt.keyframe && (t_us <= target_us || landed_us.is_none()) {
                    if zero_hint && t_us <= target_us {
                        if landed_us.is_some() {
                            return Err(Error::InvalidPlaylist("later keyframe at start"));
                        }
                    } else {
                        // HLS-D13. Audio can arrive before the keyframe it belongs with.
                        held_bytes = 0;
                        held.retain(|p| {
                            let keep = p.track_id != self.primary_track_id
                                && self.packet_time_us(p).is_none_or(|t| t >= t_us);
                            if keep {
                                held_bytes = held_bytes.saturating_add(p.data.len() as u64);
                            }
                            keep
                        });
                    }
                    landed_us = Some(t_us);
                }
                if t_us <= target_us {
                    if pkt.keyframe {
                        // HLS-D29. Check the usual stop first so a stricter seek can reuse it.
                        if self
                            .min_primary_kf_interval_us
                            .is_some_and(|iv| t_us.saturating_add(iv) > target_us)
                            || self.fragment_rules_out_later_landing(target_us)
                        {
                            held.push_back(pkt);
                            break;
                        }
                        if self.seek_tolerance_us > 0
                            && target_us.saturating_sub(t_us) <= self.seek_tolerance_us
                        {
                            required_tolerance_us = self.seek_tolerance_us;
                            held.push_back(pkt);
                            break;
                        }
                    }
                } else {
                    // Past target_us.
                    held.push_back(pkt);
                    break;
                }
            }

            held_bytes = held_bytes.saturating_add(pkt.data.len() as u64);
            held.push_back(pkt);

            if held.len() >= self.limits.max_hls_seek_hold_packets
                || held_bytes >= self.limits.max_hls_seek_hold_bytes
                || scanned_packets >= max_scan_packets
            {
                self.diagnostics.push(Diagnostic {
                    rule: "HLS-D13",
                    offset: self.shared.borrow().current_sequence.unwrap_or(0),
                    track: Some(self.primary_track_id),
                });
                break;
            }
        }
        held.extend(first_batch);

        let final_landed_us = landed_us
            .or(fallback_first_us)
            .unwrap_or_else(|| self.estimated_segment_start_us(seg_idx));

        self.buffered_packets = held;
        if !zero_hint {
            self.filter_landing(final_landed_us);
        }
        Ok(Landing {
            landed_us: final_landed_us,
            target_us,
            required_tolerance_us,
        })
    }

    // HLS-D13: non-primary tracks resume at pts >= landed_us.
    fn filter_landing(&mut self, landed_us: i64) {
        let mut held = std::mem::take(&mut self.buffered_packets);
        held.retain(|pkt| {
            pkt.track_id == self.primary_track_id
                || self.packet_time_us(pkt).is_none_or(|t| t >= landed_us)
        });
        self.buffered_packets = held;
        self.seek_non_primary_floor_us = Some(landed_us);
    }

    fn establish_base_offset(&mut self, first_idx: usize) -> Result<(), Error> {
        let mut found = false;
        let mut hit_bound = false;
        let mut probed_bytes: u64 = 0;
        for i in 0..MAX_BASE_OFFSET_PROBE_PACKETS {
            match self.inner.read_packet(&self.shared)? {
                Some(mut pkt) => {
                    self.rewrite_track_id(&mut pkt);
                    let is_primary = pkt.track_id == self.primary_track_id;
                    let t_us = self.packet_time_us(&pkt);
                    probed_bytes = probed_bytes.saturating_add(pkt.data.len() as u64);
                    self.buffered_packets.push_back(pkt);
                    if is_primary && let Some(us) = t_us {
                        self.base_offset_us = us;
                        self.record_observed_seg_start(first_idx, us, true);
                        found = true;
                        break;
                    }
                    if i + 1 == MAX_BASE_OFFSET_PROBE_PACKETS
                        || probed_bytes >= self.limits.max_hls_seek_hold_bytes
                    {
                        hit_bound = true;
                        break;
                    }
                }
                None => break,
            }
        }
        if !found && hit_bound {
            self.diagnostics.push(Diagnostic {
                rule: "HLS-D10",
                offset: 0,
                track: Some(self.primary_track_id),
            });
        }
        Ok(())
    }

    fn switch_to_discontinuity_run(&mut self, start_idx: usize) -> Result<(), Error> {
        // HLS-D27: a failed open has already consumed input that the old reader must not resume after.
        self.unopened_run = Some(start_idx);
        // HLS-D11: continue from the largest emitted primary-track PTS (plus its duration or
        // DTS-derived frame interval); fall back to summed EXTINF only when no packet was emitted.
        let disc_target_us = if let Some(max_us) = self.max_primary_time_us {
            if let Some(step_us) = self
                .max_primary_duration_us
                .or(self.last_primary_interval_us)
            {
                max_us.saturating_add(step_us)
            } else {
                self.base_offset_us
                    .saturating_add(self.playlist_time_us_before(start_idx))
            }
        } else {
            self.base_offset_us
                .saturating_add(self.playlist_time_us_before(start_idx))
        };

        let mut opening = match self.opening_run.take() {
            Some(opening) => opening,
            None => {
                // Drain diagnostics from the old inner demuxer before replacing it.
                self.diagnostics.extend(self.inner.take_diagnostics());
                let inner = open_run(&self.shared, &self.allocator, self.limits, start_idx, false)?;
                if matches!(inner, InnerDemuxer::Empty) {
                    self.inner = inner;
                    self.unopened_run = None;
                    return Ok(());
                }
                self.map_run_tracks(start_idx, &inner)?;
                OpeningRun::new(inner)
            }
        };
        if let Err(e) = self.read_to_first_primary(&mut opening) {
            // HLS-D27: go on from here next time instead of reading the run again.
            self.opening_run = Some(opening);
            return Err(e);
        }

        self.inner = opening.inner;
        self.unopened_run = None;
        self.reset_overlap_state();
        self.max_primary_time_us = None;
        self.max_primary_duration_us = None;
        self.last_primary_dts_us = None;
        self.last_primary_interval_us = None;
        self.last_primary_kf_us = None;
        self.seek_non_primary_floor_us = None;
        self.seek_floor_passed.clear();
        self.run_offset_us = match opening.first_primary_us.or(opening.first_other_us) {
            Some(first_us) => disc_target_us.saturating_sub(first_us),
            None => 0,
        };
        if let Some(first_us) = opening.first_primary_us {
            self.record_observed_seg_start(
                start_idx,
                first_us.saturating_add(self.run_offset_us),
                true,
            );
        }

        for mut pkt in opening.packets {
            self.apply_run_offset(&mut pkt);
            self.buffered_packets.push_back(pkt);
        }
        Ok(())
    }

    fn open_run_for_seek(&mut self, seg_idx: usize) -> Result<Option<i64>, Error> {
        // It reads from the segment chain that now moves.
        self.opening_run = None;
        self.diagnostics.extend(self.inner.take_diagnostics());
        let new_inner = open_run(&self.shared, &self.allocator, self.limits, seg_idx, true)?;
        if matches!(new_inner, InnerDemuxer::Empty) {
            self.inner = new_inner;
            return Ok(None);
        }
        self.map_run_tracks(seg_idx, &new_inner)?;
        self.inner = new_inner;

        let run_start = self.run_start_for(seg_idx);
        if run_start == 0 {
            Ok(None)
        } else if let Some(&obs_us) = self.observed_seg_starts.get(&seg_idx) {
            // HLS-D13: prefer observed segment start timestamp over EXTINF sum.
            Ok(Some(obs_us))
        } else if let Some((&prev_idx, &prev_us)) = self
            .observed_seg_starts
            .range(run_start..seg_idx)
            .next_back()
        {
            Ok(Some(prev_us.saturating_add(
                self.playlist_duration_us_between(prev_idx, seg_idx),
            )))
        } else {
            // Fall back to summed EXTINF when no observed start is available in this run.
            let seg_pl_us = self
                .base_offset_us
                .saturating_add(self.playlist_time_us_before(seg_idx));
            Ok(Some(seg_pl_us))
        }
    }

    fn run_start_for(&self, seg_idx: usize) -> usize {
        self.shared.borrow().run_start_for(seg_idx)
    }

    fn playlist_duration_us_between(&self, from_idx: usize, to_idx: usize) -> i64 {
        if to_idx <= from_idx {
            return 0;
        }
        let st = self.shared.borrow();
        let last = st.extinf_prefix_us.len().saturating_sub(1);
        let a = from_idx.min(last);
        let b = to_idx.min(last);
        st.extinf_prefix_us[b].saturating_sub(st.extinf_prefix_us[a])
    }

    fn record_observed_seg_start(&mut self, seg_idx: usize, start_us: i64, overwrite: bool) {
        if let std::collections::btree_map::Entry::Occupied(mut e) =
            self.observed_seg_starts.entry(seg_idx)
        {
            if overwrite {
                e.insert(start_us);
            }
            return;
        }
        if self.observed_seg_starts.len() < self.limits.max_hls_segments {
            self.observed_seg_starts.insert(seg_idx, start_us);
        }
    }

    fn record_primary_keyframe(&mut self, t_us: i64) {
        if let Some(prev) = self.last_primary_kf_us {
            let delta = t_us.saturating_sub(prev);
            if delta > 0 {
                self.min_primary_kf_interval_us = Some(
                    self.min_primary_kf_interval_us
                        .map_or(delta, |cur| cur.min(delta)),
                );
            }
        }
        self.last_primary_kf_us = Some(t_us);
    }

    fn estimated_segment_start_us(&self, idx: usize) -> i64 {
        let st = self.shared.borrow();
        self.estimated_segment_start_us_with(&st.extinf_prefix_us, idx)
    }

    fn estimated_segment_start_us_with(&self, prefix_us: &[i64], idx: usize) -> i64 {
        if let Some(&obs) = self.observed_seg_starts.get(&idx) {
            return obs;
        }
        let last = prefix_us.len().saturating_sub(1);
        if let Some((&prev_idx, &prev_us)) = self.observed_seg_starts.range(..idx).next_back() {
            let delta = prefix_us[idx.min(last)].saturating_sub(prefix_us[prev_idx.min(last)]);
            return prev_us.saturating_add(delta);
        }
        self.base_offset_us.saturating_add(prefix_us[idx.min(last)])
    }

    fn reset_overlap_state(&mut self) {
        self.track_overlap.clear();
        self.last_overlap_diag_seq = None;
    }

    fn overlap_window_us(&self) -> i64 {
        let target_dur = self.shared.borrow().playlist.target_duration;
        if target_dur > 0 {
            i64::try_from(target_dur)
                .unwrap_or(15)
                .saturating_mul(2)
                .saturating_mul(1_000_000)
        } else {
            DEFAULT_OVERLAP_WINDOW_US
        }
    }

    /// Check `pkt` against per-track overlap high-water mark (`HLS-D19`) and record
    /// observed segment start / primary-track progression when kept.
    ///
    /// Returns `true` if the packet should be emitted, or `false` if it was dropped as overlap.
    fn check_overlap_and_record(&mut self, pkt: &Packet) -> bool {
        let ts_ticks = pkt.dts.or(pkt.pts);
        if let Some(ts) = ts_ticks {
            let tb = self.track_time_base(pkt.track_id);
            let window_us = self.overlap_window_us();
            let cur_seq = self.shared.borrow().current_sequence.unwrap_or(0);
            let entry = self.track_overlap.entry(pkt.track_id).or_default();

            if let Some(hwm) = entry.high_water_ticks {
                if ts > hwm {
                    entry.high_water_ticks = Some(ts);
                    entry.in_overlap = false;
                } else {
                    let backward_ticks = hwm.saturating_sub(ts);
                    let backward_us = ticks_to_us(backward_ticks, tb).unwrap_or(i64::MAX);
                    if backward_us <= window_us {
                        if !entry.in_overlap {
                            entry.in_overlap = true;
                            if self.last_overlap_diag_seq != Some(cur_seq) {
                                self.last_overlap_diag_seq = Some(cur_seq);
                                self.diagnostics.push(Diagnostic {
                                    rule: "HLS-D19",
                                    offset: cur_seq,
                                    track: Some(pkt.track_id),
                                });
                            }
                        }
                        return false;
                    }
                    // Larger backward jump inside one run: implicit timestamp reset, pass through with diagnostic.
                    entry.high_water_ticks = Some(ts);
                    entry.in_overlap = false;
                    self.diagnostics.push(Diagnostic {
                        rule: "HLS-D19",
                        offset: cur_seq,
                        track: Some(pkt.track_id),
                    });
                }
            } else {
                entry.high_water_ticks = Some(ts);
                entry.in_overlap = false;
            }
        }

        if pkt.track_id == self.primary_track_id {
            let tb = self.track_time_base(pkt.track_id);
            if let Some(t_us) = self.packet_time_us(pkt) {
                let active_idx = self.shared.borrow().active_seg_idx;
                self.record_observed_seg_start(active_idx, t_us, false);
                if pkt.keyframe {
                    self.record_primary_keyframe(t_us);
                }

                if self.max_primary_time_us.is_none_or(|m| t_us >= m) {
                    self.max_primary_time_us = Some(t_us);
                    self.max_primary_duration_us = if pkt.duration > 0 {
                        ticks_to_us(pkt.duration, tb)
                    } else {
                        None
                    };
                }
            }
            if let Some(dts_ticks) = pkt.dts.or(pkt.pts)
                && let Some(dts_us) = ticks_to_us(dts_ticks, tb)
            {
                if let Some(prev_dts_us) = self.last_primary_dts_us {
                    let delta = dts_us.saturating_sub(prev_dts_us);
                    if delta > 0 {
                        self.last_primary_interval_us = Some(delta);
                    }
                }
                self.last_primary_dts_us = Some(dts_us);
            }
        }

        true
    }

    fn playlist_time_us_before(&self, idx: usize) -> i64 {
        let st = self.shared.borrow();
        let last = st.extinf_prefix_us.len().saturating_sub(1);
        st.extinf_prefix_us[idx.min(last)]
    }

    fn segment_index_for_time(&self, target_us: i64) -> usize {
        let st = self.shared.borrow();
        let segs = &st.playlist.segments;
        if segs.is_empty() {
            return 0;
        }
        let prefix = &st.extinf_prefix_us;
        // Binary search for the first segment whose estimated start is > target_us.
        let mut lo = 0usize;
        let mut hi = segs.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.estimated_segment_start_us_with(prefix, mid) <= target_us {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let idx = lo.saturating_sub(1);
        if !segs[idx].gap {
            return idx;
        }
        // Prefer nearest preceding non-gap, else nearest following non-gap.
        if let Some(prev) = (0..idx).rev().find(|&i| !segs[i].gap) {
            return prev;
        }
        if let Some(next) = ((idx + 1)..segs.len()).find(|&i| !segs[i].gap) {
            return next;
        }
        0
    }

    fn prev_non_gap(&self, idx: usize) -> Option<usize> {
        let st = self.shared.borrow();
        (0..idx).rev().find(|&i| !st.playlist.segments[i].gap)
    }

    fn track_time_base(&self, track_id: u32) -> Rational {
        self.tracks
            .iter()
            .find(|t| t.id == track_id)
            .map_or(Rational::new(1, 90_000), |t| t.time_base)
    }

    fn packet_time_us(&self, pkt: &Packet) -> Option<i64> {
        let ticks = pkt.pts.or(pkt.dts)?;
        let tb = self.track_time_base(pkt.track_id);
        ticks_to_us(ticks, tb)
    }

    fn rewrite_track_id(&self, pkt: &mut Packet) {
        if let Some(&(_, mapped)) = self
            .track_id_map
            .iter()
            .find(|&&(orig, _)| orig == pkt.track_id)
        {
            pkt.track_id = mapped;
        }
    }

    fn apply_run_offset(&self, pkt: &mut Packet) {
        if self.run_offset_us == 0 {
            return;
        }
        let tb = self.track_time_base(pkt.track_id);
        let delta = us_to_ticks(self.run_offset_us, tb);
        if let Some(pts) = pkt.pts {
            pkt.pts = Some(pts.saturating_add(delta));
        }
        if let Some(dts) = pkt.dts {
            pkt.dts = Some(dts.saturating_add(delta));
        }
    }
}

fn find_next_non_gap<F: SegmentFetcher>(
    shared: &Rc<RefCell<SharedChain<F>>>,
    start: usize,
) -> Result<usize, Error> {
    let mut st = shared.borrow_mut();
    let mut i = start;
    while i < st.playlist.segments.len() {
        if st.playlist.segments[i].gap {
            let seq = st.playlist.segments[i].sequence;
            st.diagnostics.push(Diagnostic {
                rule: "HLS-D16",
                offset: seq,
                track: None,
            });
            i += 1;
        } else {
            return Ok(i);
        }
    }
    Err(Error::InvalidPlaylist("no playable segments remaining"))
}

fn open_run<F: SegmentFetcher, A: Allocator>(
    shared: &Rc<RefCell<SharedChain<F>>>,
    allocator: &SharedAllocator<A>,
    limits: Limits,
    start_idx: usize,
    for_seek: bool,
) -> Result<InnerDemuxer<F, A>, Error> {
    let format = empty::detect_run(shared, start_idx, for_seek)?;
    let source = ChainSource {
        shared: Rc::clone(shared),
    };

    match format {
        RunFormat::Empty => Ok(InnerDemuxer::Empty),
        RunFormat::Fmp4 => {
            let d = Mp4Demuxer::open(source, allocator.clone(), limits)
                .map_err(|e| map_mp4_err(e, shared))?;
            Ok(InnerDemuxer::Mp4(Box::new(d)))
        }
        RunFormat::Ts => {
            // HLS-D21: a short last segment may run out during the TS open probe.
            let growing_seek = for_seek
                && (!shared.borrow().playlist.end_list
                    || shared.borrow().hint_phase != start::Phase::Off);
            let d = if growing_seek {
                TsDemuxer::open_growing(source, allocator.clone(), limits, |_| {
                    let mut st = shared.borrow_mut();
                    if st.pending_event == Some(ChainEvent::NotReady) {
                        st.pending_event = None;
                        true
                    } else {
                        false
                    }
                })
            } else {
                TsDemuxer::open(source, allocator.clone(), limits)
            }
            .map_err(|e| map_ts_err(e, shared))?;
            Ok(InnerDemuxer::Ts(Box::new(d)))
        }
    }
}

/// Sniff MPEG-TS vs fMP4 vs packed audio from the first bytes of the current run (`HLS-D07`).
fn sniff_first_segment<F: SegmentFetcher>(
    shared: &Rc<RefCell<SharedChain<F>>>,
) -> Result<RunFormat, Error> {
    let mut buf = [0u8; 564];
    let mut filled = 0usize;
    {
        let mut st = shared.borrow_mut();
        while filled < buf.len() {
            match st.read_next_chunk(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) => {
                    drop(st);
                    return Err(map_io_err(e, shared));
                }
            }
        }
        // Rewind virtual_pos to 0 and expose peeked bytes to the inner demuxer.
        st.peek_buf = buf[..filled].to_vec();
        st.peek_pos = 0;
        st.virtual_pos = 0;
    }

    if filled == 0 {
        return Ok(RunFormat::Empty);
    }
    let data = &buf[..filled];
    if data.len() >= 188
        && data[0] == 0x47
        && (data.len() < 376 || data[188] == 0x47)
        && (data.len() < 564 || data[376] == 0x47)
    {
        return Ok(RunFormat::Ts);
    }

    if data.len() >= 8 {
        let box_type = &data[4..8];
        if matches!(
            box_type,
            b"ftyp"
                | b"styp"
                | b"moov"
                | b"moof"
                | b"sidx"
                | b"free"
                | b"skip"
                | b"mdat"
                | b"prft"
                | b"emsg"
        ) {
            return Ok(RunFormat::Fmp4);
        }
    }

    if (data.len() >= 3 && &data[0..3] == b"ID3")
        || (data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xF0) == 0xF0)
    {
        return Err(Error::Unsupported(
            "packed audio segments are not supported",
        ));
    }

    Err(Error::Unsupported("unrecognized segment format"))
}

fn select_primary_track(tracks: &[Track]) -> u32 {
    tracks
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .or_else(|| tracks.first())
        .map_or(0, |t| t.id)
}

fn tracks_compatible(a: &[Track], b: &[Track]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        // Same time base too: offsets and seek times convert packet ticks with the first
        // run's time base (`HLS-D12`).
        x.kind == y.kind
            && x.codec.codec == y.codec.codec
            && x.time_base == y.time_base
            && configuration::compatible_framing(x, y)
    })
}

fn ticks_to_us(ticks: i64, tb: Rational) -> Option<i64> {
    if tb.den == 0 {
        return None;
    }
    let num = i128::from(ticks) * i128::from(tb.num) * 1_000_000;
    let den = i128::from(tb.den);
    i64::try_from(num / den).ok()
}

fn skip_forward_bytes<S: ByteSource>(src: &mut S, mut to_skip: u64) -> Result<(), IoError> {
    let mut pos = 0u64;
    let mut discard = [0u8; 4096];
    while to_skip > 0 {
        let chunk = (to_skip as usize).min(discard.len());
        let n = src.read_at(pos, &mut discard[..chunk])?;
        if n == 0 {
            return Err(IoError::UnexpectedEof);
        }
        pos = pos.saturating_add(n as u64);
        to_skip -= n as u64;
    }
    Ok(())
}

fn sat_i64(value: i128) -> i64 {
    value.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

fn us_to_ticks(us: i64, tb: Rational) -> i64 {
    if tb.num == 0 {
        return 0;
    }
    let num = i128::from(us) * i128::from(tb.den);
    let den = i128::from(tb.num) * 1_000_000;
    let half = den / 2;
    let rounded = if num >= 0 {
        (num + half) / den
    } else {
        (num - half) / den
    };
    sat_i64(rounded)
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    #[test]
    fn conversions_preserve_rounding_and_saturate() {
        for x in [i64::MIN, i64::MAX] {
            assert_eq!(us_to_ticks(x, Rational::new(1, u32::MAX)), x);
        }
        let tb = Rational::new(1, 1000);
        assert_eq!(us_to_ticks(499, tb), 0);
        assert_eq!(us_to_ticks(500, tb), 1);
        assert_eq!(us_to_ticks(-500, tb), -1);
        assert_eq!(us_to_ticks(1, Rational::new(0, 1)), 0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves that HLS `ticks_to_us(ticks, tb)` never panics or overflows for any
    /// `(i64, Rational)`, returns `None` when `tb.den == 0`, and returns `Some(0)` when
    /// `tb.den > 0 && (ticks == 0 || tb.num == 0)`.
    #[kani::proof]
    fn kani_hls_ticks_to_us() {
        let ticks: i64 = kani::any();
        let num: u32 = kani::any();
        let den: u32 = kani::any();
        let tb = Rational::new(num, den);

        let _ = us_to_ticks(ticks, tb);
        let res = ticks_to_us(ticks, tb);
        if den == 0 {
            assert_eq!(res, None);
        } else if ticks == 0 || num == 0 {
            assert_eq!(res, Some(0));
        }

        // A two-tick microsecond crosses both limits at half range.
        kani::assume(
            (i64::MAX / 2 - 8..=i64::MAX / 2 + 8).contains(&ticks)
                || (i64::MIN / 2 - 8..=i64::MIN / 2 + 8).contains(&ticks),
        );
        assert_eq!(
            us_to_ticks(ticks, Rational::new(1, 2_000_000)),
            (i128::from(ticks) * 2).clamp(i64::MIN.into(), i64::MAX.into()) as i64
        );
    }
}

#[test]
fn shared_allocator_forwards_copy() {
    struct CopyOnly;
    impl Allocator for CopyOnly {
        fn alloc(&mut self, _: usize) -> Result<PacketBuf, AllocError> {
            panic!("lost override")
        }
        fn alloc_copy(&mut self, bytes: &[u8]) -> Result<PacketBuf, AllocError> {
            huitzil_core::HeapAllocator.alloc_copy(bytes)
        }
    }
    let mut allocator = SharedAllocator(Rc::new(RefCell::new(CopyOnly)));
    assert_eq!(allocator.alloc_copy(&[42]).unwrap().as_slice(), [42]);
}
