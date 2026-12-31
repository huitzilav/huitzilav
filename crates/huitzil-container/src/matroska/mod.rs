// SPDX-License-Identifier: MPL-2.0
#![allow(clippy::slow_vector_initialization)]
//! Matroska and WebM container demuxer.
//!
//! Implements rules MKV-D01 through MKV-D50 (see `docs/rules/matroska.md`).

mod cues;
mod duration;
mod earlier;
mod ebml;
mod first;
mod opening;
mod seek;
mod tracks;
mod vfw;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::ops::Range;

use huitzil_core::{
    AllocError, Allocator, Attachment, ByteSource, Chapter, CodecId, Diagnostic, HintPriority,
    IoError, Limits, Packet, PacketBuf, Rational, Track, TrackKind, TransportHint, VideoParams,
};

use self::cues::{Cues, Goal, Place};
use self::duration::{
    derive_audio_frame_samples, extract_mpeg4_visual_extradata, extract_mpeg12_extradata,
    is_truehd_mlp_major_sync, parse_pgs_dimensions,
};
use self::ebml::{
    EbmlCursor, ElementHeader, ID_ATTACHED_FILE, ID_ATTACHMENTS, ID_BLOCK, ID_BLOCK_ADD_ID,
    ID_BLOCK_ADDITIONAL, ID_BLOCK_ADDITIONS, ID_BLOCK_DURATION, ID_BLOCK_GROUP, ID_BLOCK_MORE,
    ID_CHAP_STRING, ID_CHAPTER_ATOM, ID_CHAPTER_DISPLAY, ID_CHAPTER_TIME_END,
    ID_CHAPTER_TIME_START, ID_CHAPTER_UID, ID_CHAPTERS, ID_CLUSTER, ID_CLUSTER_POSITION,
    ID_CLUSTER_PREV_SIZE, ID_CLUSTER_TIMESTAMP, ID_CRC32, ID_CUE_CLUSTER_POSITION, ID_CUE_DURATION,
    ID_CUE_POINT, ID_CUE_RELATIVE_POSITION, ID_CUE_TIME, ID_CUE_TRACK, ID_CUE_TRACK_POSITIONS,
    ID_CUES, ID_DISCARD_PADDING, ID_DOC_TYPE, ID_DURATION, ID_EBML, ID_EBML_MAX_ID_LENGTH,
    ID_EBML_MAX_SIZE_LENGTH, ID_EDITION_ENTRY, ID_FILE_DATA, ID_FILE_MEDIA_TYPE, ID_FILE_NAME,
    ID_INFO, ID_REFERENCE_BLOCK, ID_SEEK, ID_SEEK_HEAD, ID_SEEK_ID, ID_SEEK_POSITION, ID_SEGMENT,
    ID_SILENT_TRACKS, ID_SIMPLE_BLOCK, ID_TAGS, ID_TIMESTAMP_SCALE, ID_TITLE, ID_TRACKS, ID_VOID,
    StreamReader, is_level1_or_ebml, parse_float, parse_sint, parse_string, parse_uint,
    read_vint_sint, read_vint_uint,
};
use self::tracks::{DecodeEncodingError, TrackState, TracksParseError, parse_tracks};
pub use crate::{SeekOutcome, Timeline};

/// Maximum consecutive unrecognized element IDs inside a Cluster before triggering resync (open choice §9).
const MAX_CONSECUTIVE_UNKNOWN_ELEMENTS: usize = 16;
/// Maximum non-major-sync TrueHD/MLP frames dropped after a seek before giving up (open choice §9).
const MAX_TRUEHD_SYNC_DROP: usize = 64;
const BLOCK_GROUP_OVERHEAD: u64 = 1024 * 1024;
const MAX_SEEK_SCAN_ELEMENTS: usize = 100_000;

/// Errors returned by [`MkvDemuxer`].
#[derive(Debug)]
pub enum Error {
    Io(IoError),
    Alloc(AllocError),
    InvalidData(String),
    Unsupported(String),
    LimitExceeded {
        what: &'static str,
        limit: u64,
        actual: u64,
    },
    SeekFailed(String),
    NotContinuation,
    NotSeekable,
    InvalidAttachmentIndex(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Alloc(e) => write!(f, "allocation error: {e}"),
            Self::InvalidData(msg) => write!(f, "invalid Matroska data: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported Matroska feature: {msg}"),
            Self::LimitExceeded {
                what,
                limit,
                actual,
            } => write!(f, "{what} ({actual}) exceeds limit ({limit})"),
            Self::SeekFailed(msg) => write!(f, "seek failed: {msg}"),
            Self::NotContinuation => write!(f, "resumed stream is not a continuation"),
            Self::NotSeekable => write!(f, "operation requires a seekable source"),
            Self::InvalidAttachmentIndex(idx) => write!(f, "invalid attachment index: {idx}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<IoError> for Error {
    fn from(e: IoError) -> Self {
        Self::Io(e)
    }
}

impl Error {
    /// The host wants the current call to end.
    fn stops(&self) -> bool {
        matches!(self, Self::Io(IoError::Aborted | IoError::Interrupted))
    }
}

impl From<AllocError> for Error {
    fn from(e: AllocError) -> Self {
        Self::Alloc(e)
    }
}

#[derive(Debug, Clone, Copy)]
struct ClusterIndexEntry {
    cluster_offset: u64,
    // MKV-D43 uses Cluster timestamps, MKV-D32 uses keyframe PTS.
    time_ticks: i64,
    end: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct ActiveCluster {
    offset: u64,
    timestamp: u64,
    end_offset: Option<u64>,
    unknown_run: usize,
}

/// Where a seek goes, before anything is read there.
#[derive(Clone, Copy)]
struct Approach {
    primary_id: u32,
    cluster_offset: u64,
    active: Option<ActiveCluster>,
    /// The time that the cues give the keyframe in this cluster.
    keyframe: Option<i64>,
}

/// A track whose blocks nobody wants (MKV-D58).
struct Ignored {
    track: u32,
    /// Whether some were passed over since the last skip.
    passed: bool,
}

struct Block {
    track: u32,
    rel_ts: i16,
    flags: u8,
    payload: BlockPayload,
}

enum BlockPayload {
    Direct(PacketBuf),
    Buffered(Vec<u8>),
    // Preserve metadata processing even if the caller cannot allocate this packet.
    Failed(Vec<u8>, AllocError),
    Skip,
    Malformed,
}

struct QueuedPacket {
    side_data: Vec<huitzil_core::SideData>,
    track_id: u32,
    pts: Option<i64>,
    dts: Option<i64>,
    /// MKV-D55. `pts` is a decode time: seeks go by it, but the packet doesn't have it.
    no_pts: bool,
    duration: i64,
    keyframe: bool,
    pos: u64,
    data: Result<PacketBuf, AllocError>,
    trim_start_samples: u32,
    trim_end_samples: u32,
}

/// Clean-room Matroska / WebM demuxer.
pub struct MkvDemuxer<S, A> {
    reader: StreamReader<S>,
    allocator: A,
    limits: Limits,
    timestamp_scale: u64,
    time_base: Rational,
    duration_us: Option<i64>,
    title: Option<String>,
    is_live: bool,
    segment_data_offset: u64,
    segment_end: Option<u64>,
    first_cluster_offset: u64,
    first_times: Option<crate::FirstTimes>,
    ignored: Vec<Ignored>,
    tracks: Vec<Track>,
    pub(crate) pending_keyframes: crate::video_stream::PendingKeyframes,
    track_states: HashMap<u32, TrackState>,
    chapters: Vec<Chapter>,
    attachments: Vec<Attachment>,
    cues: Cues,
    cluster_index: Vec<ClusterIndexEntry>,
    cluster_index_built: bool,
    current_cluster: Option<ActiveCluster>,
    pending_packets: VecDeque<QueuedPacket>,
    diagnostics: Vec<Diagnostic>,
    eof: bool,
    needs_resync: bool,
    post_seek_min_pts: Option<i64>,
    /// A landing that the next read still has to reach (MKV-D52).
    unread: Option<Approach>,
    pub(crate) earlier: earlier::Earlier,
    file_primary: Option<u32>,
    timeline_offset_ticks: i64,
}

impl<S: ByteSource, A: Allocator> MkvDemuxer<S, A> {
    /// Opens a Matroska or WebM stream, parsing the EBML header, `Info`, `Tracks`,
    /// `Chapters`, and `Attachments` metadata (MKV-D01..MKV-D17).
    pub fn open(source: S, allocator: A, limits: Limits) -> Result<Self, Error> {
        Self::open_with(source, allocator, limits, &Default::default())
    }

    /// Opens with a prediction about the first seek (MKV-D49). Playback still starts at the
    /// beginning without one.
    pub fn open_with(
        source: S,
        allocator: A,
        limits: Limits,
        options: &crate::any::OpenOptions,
    ) -> Result<Self, Error> {
        let mut film = Self::open_header(source, allocator, limits, options)?;
        if !film.reader.seekable() {
            // Behind the header of the first cluster.
            film.look_at_first_packets(film.reader.pos())?;
        }
        Ok(film)
    }

    /// Up to the first cluster.
    fn open_header(
        source: S,
        allocator: A,
        limits: Limits,
        options: &crate::any::OpenOptions,
    ) -> Result<Self, Error> {
        let mut opening = opening::Opening::new(source, limits, options)?;
        opening.walk()?;
        opening.follow_seek_heads()?;
        opening.finish()?;
        Self::from_opening(opening, allocator, options)
    }

    fn from_opening(
        o: opening::Opening<S>,
        allocator: A,
        options: &crate::any::OpenOptions,
    ) -> Result<Self, Error> {
        let opening::Opening {
            mut reader,
            limits,
            segment_data_offset,
            segment_end,
            is_live,
            timestamp_scale,
            duration_raw,
            title,
            tracks_raw,
            chapters,
            attachments,
            cues,
            first_cluster,
            ..
        } = o;
        let mut diagnostics = Vec::new();

        let time_base = time_base(timestamp_scale);
        let duration_raw = duration_raw.filter(|d| d.is_finite() && *d > 0.0);
        let duration_us =
            duration_raw.map(|d| ((d * (timestamp_scale as f64)) / 1000.0).round() as i64);
        let duration_ticks = duration_raw.map(|d| d.round() as i64);

        // Parse Tracks (MKV-B10..B17).
        let (tracks_buf, tracks_off) =
            tracks_raw.ok_or_else(|| Error::Unsupported("no Tracks element found".into()))?;
        let parsed_states = parse_tracks(
            &tracks_buf,
            timestamp_scale,
            time_base,
            duration_ticks,
            tracks_off,
            &limits,
            options.preserve_file_packets,
            &mut diagnostics,
        )
        .map_err(|e| match e {
            TracksParseError::Malformed(msg) => Error::InvalidData(msg.into()),
            TracksParseError::ZeroTrackNumber => {
                Error::InvalidData("TrackNumber 0 is invalid".into())
            }
            TracksParseError::DuplicateTrackNumber(n) => {
                Error::InvalidData(format!("duplicate TrackNumber {n}"))
            }
        })?;

        if parsed_states.is_empty() {
            return Err(Error::Unsupported("no usable tracks found".into()));
        }

        // MKV-D44: DV still overrides the ID 4 fallback internally. Its record
        // is already exposed in the public video configuration.
        let tracks: Vec<Track> = parsed_states
            .iter()
            .map(|s| {
                let mut track = s.track.clone();
                track
                    .block_addition_mappings
                    .retain(|m| !matches!(m.mapping_type, 0x6476_6343 | 0x6476_7643));
                track
            })
            .collect();
        let mut track_states = HashMap::with_capacity(parsed_states.len());
        for st in parsed_states {
            track_states.insert(st.track_number, st);
        }

        // Position at first cluster.
        let first_cluster_pos = first_cluster.map_or(reader.pos(), |c| c.header_offset);
        if reader.seekable() {
            reader.seek_to(first_cluster_pos);
            reader.reset_sequential_counter();
        } else {
            // Decision 9: emit Sequential right after open on non-seekable sources.
            reader.emit_sequential_now();
        }

        let mut demuxer = Self {
            reader,
            allocator,
            limits,
            timestamp_scale,
            time_base,
            duration_us,
            title,
            is_live,
            segment_data_offset,
            segment_end,
            first_cluster_offset: first_cluster_pos,
            first_times: None,
            ignored: Vec::new(),
            file_primary: if options.preserve_file_packets {
                primary_track(tracks.iter())
            } else {
                None
            },
            pending_keyframes: crate::video_stream::PendingKeyframes::new(&tracks),
            tracks,
            track_states,
            chapters,
            attachments,
            cues,
            cluster_index: Vec::new(),
            cluster_index_built: false,
            current_cluster: None,
            pending_packets: VecDeque::new(),
            diagnostics,
            eof: false,
            needs_resync: false,
            post_seek_min_pts: None,
            unread: None,
            earlier: Default::default(),

            timeline_offset_ticks: 0,
        };

        // If we already consumed the first Cluster header while scanning level-1 elements on a
        // non-seekable source, enter that cluster immediately.
        if !demuxer.reader.seekable()
            && let Some(cluster) = first_cluster
        {
            demuxer.current_cluster = Some(ActiveCluster {
                offset: cluster.header_offset,
                timestamp: 0,
                end_offset: cluster.end_offset(),
                unknown_run: 0,
            });
        }

        if demuxer.reader.seekable() && !options.late_index {
            demuxer.adjust_cut_clip_duration()?;
        }
        Ok(demuxer)
    }

    /// The first returned AVC or HEVC keyframe can fill missing colour and HDR fields.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// MKV-D58. A seek needs the keyframes of the primary track, so that one is always read.
    pub(crate) fn ignore(&mut self, ids: Vec<u32>) {
        let primary = primary_track(self.tracks.iter());
        let others = ids.into_iter().filter(|&id| Some(id) != primary);
        let ignored = others.map(|track| Ignored {
            track,
            passed: false,
        });
        self.ignored = ignored.collect();
    }

    /// Another place comes next. `at_start`: the first packet of the file.
    fn forget_place(&mut self, at_start: bool) {
        for st in self.track_states.values_mut() {
            st.reset_after_seek(at_start);
        }
        for i in &mut self.ignored {
            i.passed = false;
        }
    }

    pub fn chapters(&self) -> &[Chapter] {
        &self.chapters
    }

    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    pub fn time_base(&self) -> Rational {
        self.time_base
    }

    pub fn duration_us(&self) -> Option<i64> {
        self.duration_us
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn is_live(&self) -> bool {
        self.is_live
    }

    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }

    /// Reads the bytes of attachment `index` on demand (seekable sources only, Decision 6).
    pub fn read_attachment(&mut self, index: usize) -> Result<PacketBuf, Error> {
        if !self.reader.seekable() {
            return Err(Error::NotSeekable);
        }
        let att = self
            .attachments
            .get(index)
            .ok_or(Error::InvalidAttachmentIndex(index))?;
        if att.length > self.limits.max_mkv_attachment_size {
            return Err(Error::LimitExceeded {
                what: "attachment",
                limit: self.limits.max_mkv_attachment_size,
                actual: att.length,
            });
        }
        let len = att.length as usize;
        let offset = att.offset;
        let mut buf = self.allocator.alloc(len)?;
        if !self.reader.read_range_direct(offset, buf.as_mut_slice())? {
            return Err(Error::Io(IoError::UnexpectedEof));
        }
        Ok(buf)
    }

    /// Reads the next demuxed packet, or `Ok(None)` at EOF.
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        self.read_bounded(usize::MAX)
    }

    pub(crate) fn read_bounded(&mut self, budget: usize) -> Result<Option<Packet>, Error> {
        if let Some(approach) = self.unread {
            self.land(approach)?;
            self.unread = None;
        }
        loop {
            if let Some(q) = self.pending_packets.front()
                && let Some(min_pts) = self.post_seek_min_pts
                && let Some(p) = q.pts
                && Some(q.track_id) != self.file_primary
                && p < min_pts
            {
                self.pending_packets.pop_front();
                continue;
            }
            self.read_earlier()?;
            let queue = match self.earlier.ready.is_empty() {
                true => &mut self.pending_packets,
                false => &mut self.earlier.ready,
            };
            if let Some(q) = queue.front() {
                if q.data.as_ref().is_ok_and(|b| b.len() > budget) {
                    return Ok(None);
                }
                let q = queue.pop_front().expect("it is there");
                self.earlier.begun = true;
                let mut packet = self.materialize_packet(q)?;
                self.pending_keyframes.observe(
                    &mut self.tracks,
                    &mut packet,
                    &mut self.allocator,
                )?;
                return Ok(Some(packet));
            }
            if self.eof {
                return Ok(None);
            }
            // The next read retries this element, including its header (PKS-D16).
            let checkpoint = (self.reader.pos(), self.current_cluster, self.needs_resync);
            let result = self.pump_one_element();
            if matches!(result, Err(Error::Io(IoError::Interrupted))) && self.reader.seekable() {
                self.reader.seek_to(checkpoint.0);
                self.current_cluster = checkpoint.1;
                self.needs_resync = checkpoint.2;
            }
            if !result? {
                self.eof = true;
                return Ok(None);
            }
        }
    }

    /// Seeks to `target_us` (Decision 5, MKV-D30..MKV-D33).
    pub fn seek(&mut self, target_us: i64) -> Result<SeekOutcome, Error> {
        self.unread = None;
        if !self.reader.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: target_us });
        }
        let approach = Approach {
            keyframe: None,
            ..self.approach(target_us)?
        };
        let landed = self.land(approach)?;
        Ok(self.done(landed))
    }

    /// Seeks to `target_us` and leaves reading there to the next packet, if the cues name the
    /// keyframe (MKV-D52). Otherwise the same as [`Self::seek`].
    pub fn seek_by_index(&mut self, target_us: i64) -> Result<SeekOutcome, Error> {
        self.unread = None;
        if !self.reader.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: target_us });
        }
        let approach = self.approach(target_us)?;
        let landed = match approach.keyframe {
            Some(time) => {
                self.unread = Some(approach);
                time
            }
            None => self.land(approach)?,
        };
        Ok(self.done(landed))
    }

    /// Whether the cues tell the landing of `seek_by_index` without waiting.
    pub(crate) fn landing_ready(&mut self, target_us: i64) -> bool {
        let Some(goal) = self.goal(target_us) else {
            return false;
        };
        match self.cues.know(goal) {
            true => self.cues.landing(goal).is_some(),
            false => self.cues.at_hand(&mut self.reader, &self.limits),
        }
    }

    fn goal(&self, target_us: i64) -> Option<Goal> {
        Some(Goal {
            primary_id: primary_track(self.tracks.iter())?,
            ticks: us_to_ticks(target_us, self.timestamp_scale),
            duration_ticks: (self.duration_us).map(|us| us_to_ticks(us, self.timestamp_scale)),
        })
    }

    /// Where the next packet will be read.
    pub(crate) fn announce_playback(&mut self, len: u64) {
        let unread = self.unread.map(|a| a.cluster_offset);
        let start = unread.unwrap_or(self.reader.pos());
        cues::announce_landing(&mut self.reader, start..start.saturating_add(len));
    }

    fn done(&self, landed_ticks: i64) -> SeekOutcome {
        SeekOutcome::Done {
            landed_us: ticks_to_us(landed_ticks, self.timestamp_scale),
        }
    }

    /// Finds the cluster for `target_us` and tells the source about it.
    fn approach(&mut self, target_us: i64) -> Result<Approach, Error> {
        let goal = (self.goal(target_us)).ok_or_else(|| Error::SeekFailed("no tracks".into()))?;
        let (primary_id, target_ticks) = (goal.primary_id, goal.ticks);
        self.earlier.forget();

        // 1. Ensure Cues are loaded if available.
        if !self.cues.know(goal) {
            self.leave_for_cues();
            self.cues.load(
                &mut self.reader,
                self.segment_data_offset,
                &self.limits,
                goal,
            )?;
        }

        // 2. Pick target cluster offset from Cues or fallback cluster index.
        let mut active = None;
        // How much of the film there is surely read next.
        let mut landing_len = 0;
        let mut keyframe = None;
        let place = self.cues.landing(goal);
        let cluster_offset = if let Some(place) = &place {
            let (start, end) = (place.range.start, place.range.end);
            let end = self.reader.size().map_or(end, |n| end.min(n));
            landing_len = end.saturating_sub(start);
            let delay = self
                .track_states
                .get(&primary_id)
                .map_or(0, |s| s.delay_ticks);
            keyframe = Some(place.time_ticks.saturating_sub(delay));
            start
        } else {
            let saved = self.reader.pos();
            let result = self.bisect_seek(primary_id, target_ticks);
            self.reader.seek_to(saved);
            if let Some((offset, cluster)) = result? {
                active = cluster;
                offset
            } else {
                if !self.cluster_index_built {
                    self.build_cluster_index(primary_id)?;
                    self.diagnostics.push(Diagnostic {
                        rule: "MKV-D43",
                        offset: self.first_cluster_offset,
                        track: None,
                    });
                }
                self.lookup_cluster_index(target_ticks)
                    .unwrap_or(self.first_cluster_offset)
            }
        };

        self.reader.hint(TransportHint::SeekTarget {
            offset: cluster_offset,
            len: landing_len,
        });
        self.cues.keep_rest(&mut self.reader);
        if let Some(place) = place.filter(|_| cluster_offset != self.first_cluster_offset) {
            self.find_earlier(place);
        }
        Ok(Approach {
            primary_id,
            cluster_offset,
            active,
            keyframe,
        })
    }

    /// Reads up to the landing keyframe and returns its time. An interrupted call can be repeated.
    fn land(&mut self, approach: Approach) -> Result<i64, Error> {
        if approach.cluster_offset != self.first_cluster_offset {
            return self.scan_to_keyframe(approach);
        }
        // MKV-D58. A track may come on right after this.
        let ignored = std::mem::take(&mut self.ignored);
        let landed = self.scan_to_keyframe(approach);
        self.ignore(ignored.iter().map(|i| i.track).collect());
        landed
    }

    fn scan_to_keyframe(&mut self, approach: Approach) -> Result<i64, Error> {
        let Approach {
            primary_id,
            cluster_offset,
            active,
            keyframe,
        } = approach;
        // 3. Reset state and seek to cluster_offset.
        let at_start = cluster_offset == self.first_cluster_offset;
        self.reader.seek_to(cluster_offset);
        self.reader.reset_sequential_counter();
        self.current_cluster = active;
        self.pending_packets.clear();
        self.eof = false;
        self.needs_resync = false;
        self.post_seek_min_pts = None;
        self.forget_place(at_start);

        // 4. Advance to the primary track's landing keyframe (Decision 5).
        let mut landed_pts: Option<i64> = None;
        let mut first_cluster_ts: Option<i64> = None;
        let mut first_pkt_pts: Option<i64> = None;
        // At the start of the file nothing of the other tracks may be lost, as after an open.
        let mut others_ahead = VecDeque::new();
        let mut guard = 0usize;
        while guard < MAX_SEEK_SCAN_ELEMENTS {
            guard += 1;
            if let Some(q) = self.pending_packets.pop_front() {
                if first_pkt_pts.is_none() {
                    first_pkt_pts = q.pts;
                }
                if q.track_id == primary_id && q.keyframe {
                    let pts = q.pts.unwrap_or(0);
                    if keyframe.is_none_or(|time| pts == time) {
                        landed_pts = Some(pts);
                        self.pending_packets.push_front(q);
                        break;
                    }
                    if keyframe.is_some_and(|time| pts > time) {
                        break;
                    }
                }
                if at_start && q.track_id != primary_id {
                    others_ahead.push_back(q);
                }
                continue;
            }
            if self.reader.pos().saturating_sub(cluster_offset)
                > self.limits.max_mkv_seek_scan_bytes
            {
                break;
            }
            if !self.pump_one_element()? {
                break;
            }
            let elsewhere = |c: ActiveCluster| c.offset != cluster_offset;
            if keyframe.is_some() && self.current_cluster.is_some_and(elsewhere) {
                break;
            }
            if first_cluster_ts.is_none()
                && let Some(cl) = self.current_cluster
                && cl.timestamp > 0
            {
                first_cluster_ts =
                    Some((cl.timestamp as i64).saturating_add(self.timeline_offset_ticks));
            }
        }

        if landed_pts.is_none() && keyframe.is_some() {
            // The cues are wrong. What is there still plays, as after any other seek.
            self.diagnostics.push(Diagnostic {
                rule: "MKV-D52",
                offset: cluster_offset,
                track: Some(primary_id),
            });
            return self.scan_to_keyframe(Approach {
                keyframe: None,
                ..approach
            });
        }

        let landed_ticks = if let Some(pts) = landed_pts {
            others_ahead.append(&mut self.pending_packets);
            self.pending_packets = others_ahead;
            pts
        } else {
            self.reader.seek_to(cluster_offset);
            self.reader.reset_sequential_counter();
            self.current_cluster = None;
            self.pending_packets.clear();
            self.eof = false;
            self.needs_resync = false;
            self.forget_place(at_start);
            first_cluster_ts.or(first_pkt_pts).unwrap_or(0)
        };
        self.post_seek_min_pts = (!at_start).then_some(landed_ticks);
        Ok(landed_ticks)
    }

    /// Read-ahead at the last place would be in the way of cues that have yet to come.
    fn leave_for_cues(&mut self) {
        let Some(at) = self.cues.location else { return };
        let here = self.reader.pos();
        self.reader.seek_to(at);
        let ready = self.reader.ready(cues::CUES_WINDOW);
        self.reader.seek_to(here);
        if !ready {
            self.reader
                .hint(TransportHint::SeekTarget { offset: at, len: 0 });
        }
    }

    /// Resumes demuxing from a new `source` with the given `Timeline` (Decision 5).
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error> {
        // Open a temporary demuxer on `source` to validate tracks without mutating `self`.
        let options = Default::default();
        let temp = MkvDemuxer::open_header(source, DummyAllocator, self.limits, &options)?;
        if !tracks_compatible(&self.tracks, &temp.tracks) {
            return Err(Error::NotContinuation);
        }

        // Attachment offsets refer to the reopened source.
        self.attachments = temp.attachments;
        self.chapters = temp.chapters;
        self.reader = temp.reader;
        self.segment_data_offset = temp.segment_data_offset;
        self.segment_end = temp.segment_end;
        self.first_cluster_offset = temp.first_cluster_offset;
        self.cues = temp.cues;
        self.cluster_index.clear();
        self.cluster_index_built = false;
        self.current_cluster = temp.current_cluster;
        self.pending_packets.clear();
        self.eof = false;
        self.needs_resync = false;
        self.post_seek_min_pts = None;
        self.unread = None;
        self.earlier.forget();
        self.forget_place(true);

        self.timeline_offset_ticks = match timeline {
            Timeline::Continues => 0,
            Timeline::StartsAt(us) => us_to_ticks(us, self.timestamp_scale),
        };
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internal: Packet materialization & cluster pumping
    // -------------------------------------------------------------------------

    fn materialize_packet(&mut self, q: QueuedPacket) -> Result<Packet, Error> {
        let buf = q.data?;
        let off = self.timeline_offset_ticks;
        Ok(Packet {
            side_data: q.side_data,
            track_id: q.track_id,
            pts: q.pts.filter(|_| !q.no_pts).map(|v| v.saturating_add(off)),
            dts: q.dts.map(|v| v.saturating_add(off)),
            duration: q.duration,
            keyframe: q.keyframe,
            pos: q.pos,
            data: buf,
            trim_start_samples: q.trim_start_samples,
            trim_end_samples: q.trim_end_samples,
        })
    }

    /// Pumps one element from the stream, returning `Ok(false)` at EOF.
    fn pump_one_element(&mut self) -> Result<bool, Error> {
        if self.needs_resync {
            self.needs_resync = false;
            self.current_cluster = None;
            let found = self
                .reader
                .scan_for_cluster_id(self.limits.max_resync_scan, self.segment_end)?;
            if found.is_none() {
                return Ok(false);
            }
        }

        loop {
            // If inside an active cluster, check cluster end or next child element.
            if let Some(mut cl) = self.current_cluster {
                if let Some(end) = cl.end_offset
                    && self.reader.pos() >= end
                {
                    self.current_cluster = None;
                    continue;
                }

                // Peek to check if an unknown-size cluster is terminated by a level-1 element (MKV-B02).
                let peeked = self.reader.peek(4)?;
                if peeked.is_empty() {
                    self.current_cluster = None;
                    return Ok(false);
                }
                if cl.end_offset.is_none()
                    && let Ok((peek_id, _)) = ebml::read_element_id(peeked)
                    && is_level1_or_ebml(peek_id)
                {
                    self.current_cluster = None;
                    continue;
                }

                // A forward-only reader cannot go back for half a block. Stage the
                // element before consuming its header so a short read can resume.
                if self.file_primary.is_some() && !self.reader.seekable() {
                    self.reader.prepare_element(
                        self.limits
                            .max_packet_size
                            .saturating_mul(2)
                            .saturating_add(BLOCK_GROUP_OVERHEAD),
                        |id| {
                            !self.ignored.iter().any(|i| i.track == id)
                                && self
                                    .track_states
                                    .get(&id)
                                    .is_some_and(|st| st.encodings.is_empty())
                        },
                    )?;
                }
                let elem_start = self.reader.pos();
                let Some(hdr_res) = self.reader.read_element_header()? else {
                    self.current_cluster = None;
                    return Ok(false);
                };
                let Ok(hdr) = hdr_res else {
                    self.skip_malformed_header(elem_start);
                    return Ok(true);
                };

                // Check overrunning child against bounded cluster end.
                if let (Some(cl_end), Some(child_end)) = (cl.end_offset, hdr.end_offset())
                    && child_end > cl_end
                {
                    self.trigger_resync(hdr.header_offset);
                    return Ok(true);
                }

                match hdr.id {
                    ID_CLUSTER_TIMESTAMP => {
                        cl.unknown_run = 0;
                        let Some(size) = hdr.size else {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        };
                        if size > 8 {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        }
                        let mut buf = [0u8; 8];
                        if !self.reader.read_exact(&mut buf[..size as usize])? {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        }
                        cl.timestamp = parse_uint(&buf[..size as usize]).unwrap_or(0);
                        self.current_cluster = Some(cl);
                    }
                    ID_VOID | ID_CRC32 | ID_CLUSTER_POSITION | ID_CLUSTER_PREV_SIZE
                    | ID_SILENT_TRACKS => {
                        cl.unknown_run = 0;
                        let Some(size) = hdr.size else {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        };
                        self.reader.skip(size)?;
                        self.current_cluster = Some(cl);
                    }
                    ID_SIMPLE_BLOCK | ID_BLOCK_GROUP => {
                        cl.unknown_run = 0;
                        self.current_cluster = Some(cl);
                        let Some(size) = hdr.size else {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        };
                        // A group may hold a full Block plus a full set of additions (MKV-D44).
                        // Jump over anything larger: its size is most likely damaged.
                        if size > self.largest(hdr.id) {
                            self.diagnostics.push(Diagnostic {
                                rule: "MKV-D37",
                                offset: hdr.header_offset,
                                track: None,
                            });
                            self.reader.skip(size)?;
                            continue;
                        }
                        let size = usize::try_from(size).map_err(|_| {
                            Error::Alloc(AllocError::OutOfMemory {
                                requested: usize::MAX,
                            })
                        })?;
                        let valid = if hdr.id == ID_SIMPLE_BLOCK {
                            match self.read_block(size, Some(hdr.header_offset))? {
                                Some(block) => self
                                    .parse_block_into_queue(
                                        block,
                                        hdr.data_offset,
                                        cl.timestamp,
                                        None,
                                        None,
                                        None,
                                    )
                                    .is_ok(),
                                None => false,
                            }
                        } else {
                            self.read_block_group(size, cl.timestamp)?
                        };
                        if !valid {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        }
                        // Also if nobody wants it, so that a seek can count what it reads.
                        return Ok(true);
                    }
                    _ => {
                        let Some(size) = hdr.size else {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        };
                        cl.unknown_run += 1;
                        if cl.unknown_run >= MAX_CONSECUTIVE_UNKNOWN_ELEMENTS {
                            self.trigger_resync(hdr.header_offset);
                            return Ok(true);
                        }
                        self.reader.skip(size)?;
                        self.current_cluster = Some(cl);
                    }
                }
                continue;
            }

            // Outside a cluster: read level-1 element or concatenated EBML segment (MKV-B04).
            let elem_start = self.reader.pos();
            let Some(hdr_res) = self.reader.read_element_header()? else {
                return Ok(false);
            };
            let Ok(hdr) = hdr_res else {
                self.skip_malformed_header(elem_start);
                return Ok(true);
            };

            match hdr.id {
                ID_CLUSTER => {
                    if let Some(sz) = hdr.size {
                        self.reader.hint(TransportHint::WillRead {
                            offset: hdr.data_offset,
                            len: sz,
                            priority: HintPriority::Soon,
                        });
                    }
                    self.current_cluster = Some(ActiveCluster {
                        offset: hdr.header_offset,
                        timestamp: 0,
                        end_offset: hdr.end_offset(),
                        unknown_run: 0,
                    });
                }
                ID_EBML => {
                    // Concatenated segment (MKV-B04): skip EBML header and enter next Segment.
                    if let Some(sz) = hdr.size {
                        self.reader.skip(sz)?;
                    }
                    if let Ok(seg_hdr) =
                        opening::find_segment_header(&mut self.reader, &self.limits)
                    {
                        self.segment_data_offset = seg_hdr.data_offset;
                        self.segment_end = seg_hdr.end_offset();
                    }
                }
                ID_CUES | ID_TAGS | ID_SEEK_HEAD | ID_INFO | ID_TRACKS | ID_CHAPTERS
                | ID_ATTACHMENTS | ID_VOID | ID_CRC32 => {
                    if let Some(sz) = hdr.size {
                        self.reader.skip(sz)?;
                    } else {
                        self.trigger_resync(hdr.header_offset);
                        return Ok(true);
                    }
                }
                _ => {
                    if let Some(sz) = hdr.size {
                        self.reader.skip(sz)?;
                    } else {
                        self.trigger_resync(hdr.header_offset);
                        return Ok(true);
                    }
                }
            }
        }
    }

    /// How long a SimpleBlock or a BlockGroup may be.
    fn largest(&self, id: u32) -> u64 {
        if id == ID_SIMPLE_BLOCK {
            self.limits.max_packet_size
        } else {
            let pair = self.limits.max_packet_size.saturating_mul(2);
            pair.saturating_add(BLOCK_GROUP_OVERHEAD)
        }
    }

    fn trigger_resync(&mut self, offset: u64) {
        self.diagnostics.push(Diagnostic {
            rule: "MKV-D36",
            offset,
            track: None,
        });
        self.current_cluster = None;
        self.needs_resync = true;
    }

    /// Resyncs after a header that didn't parse and so wasn't consumed. Steps over its first byte:
    /// the scan would otherwise find a `Cluster` ID with a malformed size at the same place forever.
    fn skip_malformed_header(&mut self, offset: u64) {
        self.trigger_resync(offset);
        self.reader.consume(1);
    }

    fn read_block(&mut self, size: usize, start: Option<u64>) -> Result<Option<Block>, Error> {
        // At most eight bytes of TrackNumber followed by timestamp and flags.
        let head = self.reader.peek(size.min(11))?;
        let mut block = Block {
            track: 0,
            rel_ts: 0,
            flags: 0,
            payload: BlockPayload::Malformed,
        };
        let Ok((track, n)) = read_vint_uint(head) else {
            return Ok(self.reader.discard_exact(size)?.then_some(block));
        };
        let Ok(track) = u32::try_from(track) else {
            block.payload = BlockPayload::Skip;
            return Ok(self.reader.discard_exact(size)?.then_some(block));
        };
        if head.len() < n + 3 {
            return Ok(self.reader.discard_exact(size)?.then_some(block));
        }
        block.track = track;
        block.rel_ts = i16::from_be_bytes([head[n], head[n + 1]]);
        block.flags = head[n + 2];
        self.reader.consume(n + 3);
        let len = size - n - 3;
        if let Some(i) = self.ignored.iter_mut().find(|i| i.track == track) {
            // Should it be wanted again, it goes on in the middle of the film, as after a seek.
            if !std::mem::replace(&mut i.passed, true)
                && let Some(st) = self.track_states.get_mut(&track)
            {
                st.reset_after_seek(false);
            }
            block.payload = BlockPayload::Skip;
            self.reader.skip(len as u64)?;
            return Ok(Some(block));
        }
        // MKV-B18: undeclared tracks never allocate packet memory.
        let Some(st) = self.track_states.get(&track) else {
            block.payload = BlockPayload::Skip;
            return Ok(self.reader.discard_exact(len)?.then_some(block));
        };
        let mut failure = None;
        if len > 0 && block.flags & 6 == 0 && st.encodings.is_empty() {
            // Memory need not be cleared before all of it is filled from the buffer.
            let known = self.reader.buffered(len);
            let copied = known.is_some();
            let memory = match known {
                Some(bytes) => self.allocator.alloc_copy(bytes),
                None => self.allocator.alloc(len),
            };
            match memory {
                Ok(buf) if copied => {
                    self.reader.consume(len);
                    block.payload = BlockPayload::Direct(buf);
                    return Ok(Some(block));
                }
                Ok(mut buf) => {
                    let retry =
                        start.filter(|_| self.file_primary.is_some() && !self.reader.seekable());
                    if !self.reader.read_payload(buf.as_mut_slice(), retry)? {
                        return Ok(None);
                    }
                    block.payload = BlockPayload::Direct(buf);
                    return Ok(Some(block));
                }
                Err(err) => failure = Some(err),
            }
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| AllocError::OutOfMemory { requested: len })?;
        if !self.reader.read_exact_append(&mut bytes, len)? {
            return Ok(None);
        }
        block.payload = match failure {
            Some(err) => BlockPayload::Failed(bytes, err),
            None => BlockPayload::Buffered(bytes),
        };
        Ok(Some(block))
    }

    // MKV-D44. Stream nested elements so EBML overhead never counts against payload bytes.
    fn addition_header(&mut self, end: u64) -> Result<Option<(u32, usize)>, Error> {
        let head = self
            .reader
            .peek((end - self.reader.pos()).min(12) as usize)?;
        let Ok((id, n)) = ebml::read_element_id(head) else {
            return Ok(None);
        };
        let Ok((Some(size), m)) = ebml::read_vint_size(&head[n..]) else {
            return Ok(None);
        };
        self.reader.consume(n + m);
        Ok((size <= end - self.reader.pos()).then_some((id, size as usize)))
    }

    fn read_additions(
        &mut self,
        end: u64,
        out: &mut Vec<huitzil_core::SideData>,
    ) -> Result<bool, Error> {
        let mut budget = self.limits.max_packet_size;
        while self.reader.pos() < end {
            let Some((id, len)) = self.addition_header(end)? else {
                return Ok(false);
            };
            if id != ID_BLOCK_MORE {
                if !self.reader.discard_exact(len)? {
                    return Ok(false);
                }
                continue;
            }
            let more_end = self.reader.pos() + len as u64;
            let mut add_id = 1;
            let mut data = None;
            while self.reader.pos() < more_end {
                let Some((field, size)) = self.addition_header(more_end)? else {
                    return Ok(false);
                };
                match field {
                    ID_BLOCK_ADD_ID => {
                        if size > 8 {
                            return Ok(false);
                        }
                        let bytes = self.reader.peek(size)?;
                        if bytes.len() != size {
                            return Ok(false);
                        }
                        let Ok(value) = parse_uint(bytes) else {
                            return Ok(false);
                        };
                        add_id = value;
                        self.reader.consume(size);
                    }
                    ID_BLOCK_ADDITIONAL => {
                        if data.is_some()
                            || size as u64 > budget
                            || out.len() >= self.limits.max_block_additions
                        {
                            return Ok(false);
                        }
                        budget -= size as u64;
                        let mut bytes = Vec::new();
                        bytes
                            .try_reserve_exact(size)
                            .map_err(|_| AllocError::OutOfMemory { requested: size })?;
                        if !self.reader.read_exact_append(&mut bytes, size)? {
                            return Ok(false);
                        }
                        data = Some(bytes);
                    }
                    _ => {
                        if !self.reader.discard_exact(size)? {
                            return Ok(false);
                        }
                    }
                }
            }
            if let Some(data) = data {
                out.try_reserve(1).map_err(|_| AllocError::OutOfMemory {
                    requested: std::mem::size_of::<huitzil_core::SideData>(),
                })?;
                out.push(huitzil_core::SideData {
                    kind: huitzil_core::SideDataKind::BlockAdditional,
                    id: add_id,
                    mapping_type: 0,
                    data,
                });
            }
        }
        Ok(true)
    }

    // Keep the last Block until trailing duration, reference and trim fields are known.
    fn read_block_group(&mut self, mut remaining: usize, timestamp: u64) -> Result<bool, Error> {
        let mut block = None;
        let mut additions = Vec::new();
        let mut seen = false;
        let mut duration = None;
        let mut has_reference = false;
        let mut padding = None;
        while remaining > 0 {
            let head = self.reader.peek(remaining.min(12))?;
            let child = ebml::read_element_id(head).ok().and_then(|(id, n)| {
                let (size, m) = ebml::read_vint_size(&head[n..]).ok()?;
                let len = usize::try_from(size?).ok()?;
                (len <= remaining - n - m).then_some((id, n + m, len))
            });
            let Some((id, header, len)) = child else {
                // A broken additions header leaves only the group boundary to recover at.
                let damaged = head.starts_with(&[0x75, 0xa1]);
                let offset = self.reader.pos();
                if !self.reader.discard_exact(remaining)? || !damaged {
                    return Ok(false);
                }
                self.diagnostics.push(Diagnostic {
                    rule: "MKV-D44",
                    offset,
                    track: None,
                });
                break;
            };
            self.reader.consume(header);
            remaining -= header + len;
            if id == ID_BLOCK {
                if len as u64 > self.limits.max_packet_size {
                    self.diagnostics.push(Diagnostic {
                        rule: "MKV-D37",
                        offset: self.reader.pos(),
                        track: None,
                    });
                    return self
                        .reader
                        .discard_exact(len + remaining)
                        .map_err(Into::into);
                }
                let pos = self.reader.pos();
                let Some(value) = self.read_block(len, None)? else {
                    return Ok(false);
                };
                block = Some((value, pos));
            } else if id == ID_BLOCK_ADDITIONS
                && !seen
                && !matches!(
                    &block,
                    Some((
                        Block {
                            payload: BlockPayload::Skip,
                            ..
                        },
                        _
                    ))
                )
            {
                seen = true;
                let offset = self.reader.pos();
                let end = offset + len as u64;
                if !self.read_additions(end, &mut additions)? {
                    additions.clear();
                    if !self
                        .reader
                        .discard_exact((end - self.reader.pos()) as usize)?
                    {
                        return Ok(false);
                    }
                    self.diagnostics.push(Diagnostic {
                        rule: "MKV-D44",
                        offset,
                        track: block.as_ref().map(|(b, _)| b.track),
                    });
                }
            } else if matches!(id, ID_BLOCK_DURATION | ID_DISCARD_PADDING) && len <= 8 {
                let bytes = self.reader.peek(len)?;
                if bytes.len() != len {
                    return Ok(false);
                }
                if id == ID_BLOCK_DURATION {
                    if let Ok(v) = parse_uint(bytes)
                        && v > 0
                    {
                        duration = i64::try_from(v).ok();
                    }
                } else if let Ok(v) = parse_sint(bytes) {
                    padding = Some(v);
                }
                self.reader.consume(len);
            } else {
                has_reference |= id == ID_REFERENCE_BLOCK;
                if !self.reader.discard_exact(len)? {
                    return Ok(false);
                }
            }
        }
        let Some((block, pos)) = block else {
            return Ok(true);
        };
        let first = self.pending_packets.len();
        let valid = self
            .parse_block_into_queue(
                block,
                pos,
                timestamp,
                Some(!has_reference),
                duration,
                padding,
            )
            .is_ok();
        if !additions.is_empty()
            && let Some(packet) = self
                .pending_packets
                .iter_mut()
                .skip(first)
                .find(|p| p.data.is_ok())
        {
            let mappings = &self.track_states[&packet.track_id]
                .track
                .block_addition_mappings;
            for entry in &mut additions {
                let mapping = mappings.iter().find(|m| m.id == entry.id);
                entry.mapping_type = mapping.map_or(0, |m| m.mapping_type);
                if mapping.map_or(entry.id == 4, |m| m.mapping_type == 4)
                    && entry.data.starts_with(&[0xb5, 0, 0x3c, 0, 1, 4])
                {
                    entry.kind = huitzil_core::SideDataKind::Hdr10Plus;
                }
            }
            packet.side_data = additions;
        }
        Ok(valid)
    }

    fn parse_block_into_queue(
        &mut self,
        block: Block,
        block_pos: u64,
        cluster_timestamp: u64,
        block_group_keyframe: Option<bool>,
        block_duration: Option<i64>,
        discard_padding_ns: Option<i64>,
    ) -> Result<(), ()> {
        let Block {
            track: track_num,
            rel_ts,
            flags,
            payload,
        } = block;
        let keyframe = block_group_keyframe.unwrap_or(flags & 0x80 != 0);
        // MKV-B20: only buffered blocks need lace splitting.
        let mut direct = None;
        let mut failure = None;
        let frames = match payload {
            BlockPayload::Skip => return Ok(()),
            BlockPayload::Malformed => return Err(()),
            BlockPayload::Direct(buf) => {
                direct = Some(buf);
                None
            }
            BlockPayload::Failed(ref bytes, err) => {
                failure = Some(err);
                Some(vec![bytes.as_slice()])
            }
            BlockPayload::Buffered(ref bytes) => Some(parse_lacing(bytes, (flags >> 1) & 3)?),
        };
        let frame_count = frames.as_ref().map_or(1, Vec::len);

        let raw_ts = (cluster_timestamp as i64).saturating_add(i64::from(rel_ts));
        let timestamp_scale = self.timestamp_scale;
        let max_pkt = self.limits.max_packet_size as usize;

        let st = self.track_states.get_mut(&track_num).ok_or(())?;
        let base_pts = raw_ts.saturating_sub(st.delay_ticks);
        let is_video = st.track.kind == TrackKind::Video;
        let is_audio = st.track.kind == TrackKind::Audio;
        let codec = st.track.codec.codec;
        let channels = st.track.codec.audio.map_or(1, |a| a.channels);
        let output_sr = st.output_sample_rate;
        // MKV-B26 / MKV-D26: round cumulative boundaries, never individual increments.
        let scale = u128::from(timestamp_scale);
        let rounded_ticks = |numerator: u128, denominator: u128| {
            let ticks = numerator
                .saturating_add(denominator / 2)
                .checked_div(denominator)
                .unwrap_or(0);
            i64::try_from(ticks).unwrap_or(i64::MAX)
        };
        let mut total_samples = 0u128;
        let mut end_ticks = 0i64;
        let mut extradata_update: Option<Vec<u8>> = None;
        let mut pgs_dims_update: Option<(u16, u16)> = None;

        for idx in 0..frame_count {
            let start_ticks = end_ticks;
            let count = idx as u128 + 1;
            // Known durations also cover undecodable and empty lace slots.
            if let Some(bd) = block_duration {
                end_ticks = rounded_ticks(count * bd as u128, frame_count as u128);
            } else if let Some(ns) = st.default_duration_ns {
                end_ticks = rounded_ticks(count * u128::from(ns), scale);
            }

            let packet = direct.take();
            let encoded;
            let decoded = if let Some(buf) = &packet {
                buf.as_slice()
            } else {
                let raw_frame = frames.as_ref().ok_or(())?[idx];
                if st.encodings.is_empty() {
                    raw_frame
                } else {
                    encoded = match st.decode_frame_payload(raw_frame, max_pkt) {
                        Ok(v) => v,
                        Err(DecodeEncodingError::LimitExceeded(_)) => {
                            self.diagnostics.push(Diagnostic {
                                rule: "MKV-D37",
                                offset: block_pos,
                                track: Some(track_num),
                            });
                            continue;
                        }
                        Err(DecodeEncodingError::DecompressFailed) => {
                            self.diagnostics.push(Diagnostic {
                                rule: "MKV-D17",
                                offset: block_pos,
                                track: Some(track_num),
                            });
                            continue;
                        }
                    };

                    encoded.as_slice()
                }
            };

            // MKV-B18: Empty (0-byte) frames after ContentEncoding are dropped.
            if decoded.is_empty() {
                continue;
            }

            // MKV-B29: In-band extradata & PGS dimensions on first packet.
            if !st.first_packet_seen {
                st.first_packet_seen = true;
                if st.track.codec.extradata.is_empty() {
                    match codec {
                        CodecId::Mpeg4Visual => {
                            if let Some(ed) = extract_mpeg4_visual_extradata(decoded) {
                                st.track.codec.extradata = ed.clone();
                                extradata_update = Some(ed);
                            }
                        }
                        CodecId::Mpeg1Video | CodecId::Mpeg2Video => {
                            if let Some(ed) = extract_mpeg12_extradata(decoded) {
                                st.track.codec.extradata = ed.clone();
                                extradata_update = Some(ed);
                            }
                        }
                        _ => {}
                    }
                }
                if codec == CodecId::HdmvPgs
                    && st.track.codec.video.is_none()
                    && let Some((w, h)) = parse_pgs_dimensions(decoded)
                {
                    st.track.codec.video = Some(VideoParams {
                        width: w,
                        height: h,
                        color: None,
                        mastering_display: None,
                        content_light: None,
                        dolby_vision_config: None,
                        frame_rate: None,
                        field_order: None,
                        sample_aspect_ratio: None,
                        rotation_degrees: None,
                        fourcc: None,
                    });
                    pgs_dims_update = Some((w, h));
                }
            }

            if block_duration.is_none()
                && st.default_duration_ns.is_none()
                && is_audio
                && let Some(samples) = derive_audio_frame_samples(
                    codec,
                    decoded,
                    channels,
                    st.aac_frame_samples,
                    st.vorbis.as_mut(),
                )
            {
                total_samples = total_samples.saturating_add(u128::from(samples));
                end_ticks = rounded_ticks(
                    total_samples.saturating_mul(1_000_000_000),
                    u128::from(output_sr) * scale,
                );
            }

            let frame_dur = end_ticks.saturating_sub(start_ticks);
            let mut pkt_pts = Some(base_pts.saturating_add(start_ticks));
            let mut pkt_dts = if is_video && st.decode_times.is_none() {
                None
            } else {
                pkt_pts
            };
            let no_pts = st
                .decode_times
                .is_some_and(|times| !times.shown_when_decoded(decoded));
            let mut pkt_pos = block_pos;

            // MKV-B33: Post-seek TrueHD/MLP major-sync resync.
            if let Some(mut wait) = st.truehd_wait {
                if is_truehd_mlp_major_sync(decoded) {
                    if let Some(fp) = wait.first_pts {
                        pkt_pts = Some(fp);
                        pkt_dts = wait.first_dts;
                    }
                    if let Some(fpos) = wait.first_pos {
                        pkt_pos = fpos;
                    }
                    st.truehd_wait = None;
                } else if wait.dropped < MAX_TRUEHD_SYNC_DROP {
                    if wait.first_pts.is_none() {
                        wait.first_pts = pkt_pts;
                        wait.first_dts = pkt_dts;
                        wait.first_pos = Some(pkt_pos);
                    }
                    wait.dropped += 1;
                    st.truehd_wait = Some(wait);
                    continue;
                } else {
                    st.truehd_wait = None;
                }
            }

            // Decision 4 / MKV-B22 / MKV-B27: Priming and DiscardPadding.
            let mut trim_start_samples = 0u32;
            let mut trim_end_samples = 0u32;
            if is_audio {
                if !st.priming_emitted && st.priming_samples > 0 {
                    trim_start_samples = st.priming_samples;
                    st.priming_emitted = true;
                }
                if let Some(dp_ns) = discard_padding_ns {
                    let abs_ns = dp_ns.unsigned_abs();
                    let samples = if output_sr > 0 {
                        ((u128::from(abs_ns) * u128::from(output_sr) + 500_000_000) / 1_000_000_000)
                            as u32
                    } else {
                        0
                    };
                    if dp_ns > 0 && idx + 1 == frame_count {
                        trim_end_samples = samples;
                    } else if dp_ns < 0 && idx == 0 && trim_start_samples == 0 {
                        trim_start_samples = samples;
                    }
                }
            }

            // Deliver failures in packet order, including when a later lace fails.
            let data = if let Some(err) = failure.take() {
                Err(err)
            } else if let Some(buf) = packet {
                Ok(buf)
            } else {
                self.allocator.alloc_copy(decoded)
            };
            self.pending_packets.push_back(QueuedPacket {
                side_data: Vec::new(),
                track_id: track_num,
                pts: pkt_pts,
                dts: pkt_dts,
                no_pts,
                duration: frame_dur,
                keyframe: keyframe && (idx == 0 || !is_video),
                pos: pkt_pos,
                data,
                trim_start_samples,
                trim_end_samples,
            });
        }

        // Propagate in-band extradata / PGS dimensions to public `self.tracks`.
        if (extradata_update.is_some() || pgs_dims_update.is_some())
            && let Some(t) = self.tracks.iter_mut().find(|t| t.id == track_num)
        {
            if let Some(ed) = extradata_update {
                t.codec.extradata = ed;
            }
            if let Some((w, h)) = pgs_dims_update {
                t.codec.video = Some(VideoParams {
                    width: w,
                    height: h,
                    color: None,
                    mastering_display: None,
                    content_light: None,
                    dolby_vision_config: None,
                    frame_rate: None,
                    field_order: None,
                    sample_aspect_ratio: None,
                    rotation_degrees: None,
                    fourcc: None,
                });
            }
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internal: Cues & no-Cues cluster index (MKV-B31, MKV-B32)
    // -------------------------------------------------------------------------

    fn build_cluster_index(&mut self, primary_id: u32) -> Result<(), Error> {
        self.cluster_index.clear();
        if !self.reader.seekable() {
            self.cluster_index_built = true;
            return Ok(());
        }

        let delay_ticks = self
            .track_states
            .get(&primary_id)
            .map_or(0, |s| s.delay_ticks);
        let saved_pos = self.reader.pos();
        self.reader.seek_to(self.first_cluster_offset);

        let res = (|| -> Result<(), Error> {
            while self.cluster_index.len() < self.limits.max_mkv_index_entries {
                if let Some(end) = self.segment_end
                    && self.reader.pos() >= end
                {
                    break;
                }
                let Some(hdr_res) = self.reader.read_element_header()? else {
                    break;
                };
                let Ok(hdr) = hdr_res else {
                    // As in `skip_malformed_header`: never find the same damaged header again.
                    self.reader.consume(1);
                    if self
                        .reader
                        .scan_for_cluster_id(self.limits.max_resync_scan, self.segment_end)?
                        .is_none()
                    {
                        break;
                    }
                    continue;
                };

                if hdr.id != ID_CLUSTER {
                    if let Some(sz) = hdr.size {
                        self.reader.skip(sz)?;
                        continue;
                    } else {
                        break;
                    }
                }

                let cluster_off = hdr.header_offset;
                let cluster_end = hdr.end_offset();
                let mut cluster_ts: u64 = 0;
                let mut found_kf_pts: Option<i64> = None;

                // Scan inside this cluster for the first keyframe of `primary_id`.
                loop {
                    if let Some(cend) = cluster_end
                        && self.reader.pos() >= cend
                    {
                        break;
                    }
                    let peeked = self.reader.peek(4)?;
                    if peeked.is_empty() {
                        break;
                    }
                    if cluster_end.is_none()
                        && let Ok((pid, _)) = ebml::read_element_id(peeked)
                        && is_level1_or_ebml(pid)
                    {
                        break;
                    }
                    let Some(chdr_res) = self.reader.read_element_header()? else {
                        break;
                    };
                    let Ok(chdr) = chdr_res else {
                        break;
                    };
                    let Some(csz) = chdr.size else {
                        break;
                    };
                    match chdr.id {
                        ID_CLUSTER_TIMESTAMP if csz <= 8 => {
                            let mut b = [0u8; 8];
                            if !self.reader.read_exact(&mut b[..csz as usize])? {
                                break;
                            }
                            cluster_ts = parse_uint(&b[..csz as usize]).unwrap_or(0);
                        }
                        ID_SIMPLE_BLOCK if found_kf_pts.is_none() && csz >= 4 => {
                            let head_len = csz.min(12) as usize;
                            let mut head = [0u8; 12];
                            if !self.reader.read_exact(&mut head[..head_len])? {
                                break;
                            }
                            if csz > head_len as u64 {
                                self.reader.skip(csz - head_len as u64)?;
                            }
                            if let Ok((tn, tn_len)) = read_vint_uint(&head[..head_len])
                                && tn == u64::from(primary_id)
                                && head_len >= tn_len + 3
                            {
                                let rel = i16::from_be_bytes([head[tn_len], head[tn_len + 1]]);
                                let flags = head[tn_len + 2];
                                if (flags & 0x80) != 0 {
                                    found_kf_pts = Some(
                                        (cluster_ts as i64)
                                            .saturating_add(i64::from(rel))
                                            .saturating_sub(delay_ticks),
                                    );
                                    if let Some(cend) = cluster_end {
                                        self.reader.seek_to(cend);
                                        break;
                                    }
                                }
                            }
                        }
                        _ => {
                            self.reader.skip(csz)?;
                        }
                    }
                }

                if let Some(kf_pts) = found_kf_pts {
                    self.cluster_index.push(ClusterIndexEntry {
                        cluster_offset: cluster_off,
                        time_ticks: kf_pts,
                        end: cluster_end,
                    });
                }
            }
            Ok(())
        })();

        self.reader.seek_to(saved_pos);
        if let Err(e) = res {
            self.cluster_index.clear();
            return Err(e);
        }
        self.cluster_index_built = true;
        Ok(())
    }

    fn lookup_cluster_index(&self, target_ticks: i64) -> Option<u64> {
        let mut best: Option<&ClusterIndexEntry> = None;
        for entry in &self.cluster_index {
            if entry.time_ticks <= target_ticks {
                best = Some(entry);
            } else {
                break;
            }
        }
        best.or_else(|| self.cluster_index.first())
            .map(|e| e.cluster_offset)
    }
}

// -----------------------------------------------------------------------------
// Helper functions
// -----------------------------------------------------------------------------

struct DummyAllocator;
impl Allocator for DummyAllocator {
    fn alloc(&mut self, _size: usize) -> Result<PacketBuf, AllocError> {
        Ok(PacketBuf::from_vec(Vec::new()))
    }
}

fn tracks_compatible(a: &[Track], b: &[Track]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .all(|(x, y)| x.id == y.id && x.kind == y.kind && x.codec.codec == y.codec.codec)
}

/// MKV-B06, MKV-B24.
fn time_base(timestamp_scale: u64) -> Rational {
    let g = crate::gcd_u64(timestamp_scale, 1_000_000_000).max(1);
    Rational::new(
        (timestamp_scale / g).min(u64::from(u32::MAX)) as u32,
        (1_000_000_000 / g).min(u64::from(u32::MAX)) as u32,
    )
}

/// The track that seeks land in, the first video track or else the first one (MKV-D30).
fn primary_track<'a>(tracks: impl Iterator<Item = &'a Track> + Clone) -> Option<u32> {
    let video = tracks.clone().find(|t| t.kind == TrackKind::Video);
    video.or(tracks.clone().next()).map(|t| t.id)
}

fn us_to_ticks(us: i64, timestamp_scale: u64) -> i64 {
    if timestamp_scale == 0 {
        return 0;
    }
    crate::sat_i64((i128::from(us) * 1000) / i128::from(timestamp_scale))
}

fn ticks_to_us(ticks: i64, timestamp_scale: u64) -> i64 {
    crate::sat_i64((i128::from(ticks) * i128::from(timestamp_scale)) / 1000)
}

/// Parses Matroska block lacing (MKV-B20, RFC 9559 §10.3).
fn parse_lacing(payload: &[u8], lacing: u8) -> Result<Vec<&[u8]>, ()> {
    match lacing {
        0 => Ok(vec![payload]),
        1 => {
            // Xiph lacing
            let count = usize::from(*payload.first().ok_or(())?) + 1;
            let mut pos = 1usize;
            let mut sizes = Vec::with_capacity(count);
            for _ in 0..count - 1 {
                let mut total = 0usize;
                loop {
                    let b = *payload.get(pos).ok_or(())?;
                    pos += 1;
                    total = total.checked_add(usize::from(b)).ok_or(())?;
                    if b < 255 {
                        break;
                    }
                }
                sizes.push(total);
            }
            split_laced_frames(&payload[pos..], &sizes)
        }
        2 => {
            // Fixed-size lacing
            let count = usize::from(*payload.first().ok_or(())?) + 1;
            let rem = &payload[1..];
            if !rem.len().is_multiple_of(count) {
                return Err(());
            }
            let frame_len = rem.len() / count;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                out.push(&rem[i * frame_len..(i + 1) * frame_len]);
            }
            Ok(out)
        }
        3 => {
            // EBML lacing
            let count = usize::from(*payload.first().ok_or(())?) + 1;
            let mut pos = 1usize;
            let mut sizes = Vec::with_capacity(count);
            let (first_sz, len) = read_vint_uint(payload.get(pos..).ok_or(())?)?;
            pos += len;
            let mut prev = i64::try_from(first_sz).map_err(|_| ())?;
            sizes.push(usize::try_from(prev).map_err(|_| ())?);
            for _ in 1..count - 1 {
                let (delta, dlen) = read_vint_sint(payload.get(pos..).ok_or(())?)?;
                pos += dlen;
                prev = prev.checked_add(delta).ok_or(())?;
                if prev < 0 {
                    return Err(());
                }
                sizes.push(usize::try_from(prev).map_err(|_| ())?);
            }
            split_laced_frames(&payload[pos..], &sizes)
        }
        _ => Err(()),
    }
}

fn split_laced_frames<'a>(data: &'a [u8], prefix_sizes: &[usize]) -> Result<Vec<&'a [u8]>, ()> {
    let mut out = Vec::with_capacity(prefix_sizes.len() + 1);
    let mut pos = 0usize;
    for &sz in prefix_sizes {
        let end = pos.checked_add(sz).ok_or(())?;
        if end > data.len() {
            return Err(());
        }
        out.push(&data[pos..end]);
        pos = end;
    }
    out.push(&data[pos..]);
    Ok(out)
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    #[test]
    fn conversions_preserve_rounding_and_saturate() {
        for x in [i64::MIN, i64::MAX] {
            assert_eq!(us_to_ticks(x, 1), x);
            assert_eq!(ticks_to_us(x, u64::MAX), x);
        }
        assert_eq!(us_to_ticks(-1999, 1_000_000), -1);
        assert_eq!(ticks_to_us(2, 1_000_000), 2000);
        assert_eq!(us_to_ticks(1, 0), 0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_matroska_ticks_to_us() {
        let ticks: i64 = kani::any();
        let scale: u64 = kani::any();
        let us = ticks_to_us(ticks, scale);
        if scale == 0 {
            assert_eq!(us, 0);
        }
        let _ = us_to_ticks(ticks, scale);

        kani::assume(
            (i64::MAX / 2 - 8..=i64::MAX / 2 + 8).contains(&ticks)
                || (i64::MIN / 2 - 8..=i64::MIN / 2 + 8).contains(&ticks),
        );
        // Exercise both doubling boundaries without symbolic 128-bit division.
        check(ticks, 0);
        check(ticks, 500);
        check(ticks, 2_000);
    }

    fn check(ticks: i64, timestamp_scale: u64) {
        let x = i128::from(ticks);
        let scale = i128::from(timestamp_scale);
        assert_eq!(
            ticks_to_us(ticks, timestamp_scale),
            (x * scale / 1000).clamp(i64::MIN.into(), i64::MAX.into()) as i64
        );
        let expected = if timestamp_scale == 0 {
            0
        } else {
            (x * 1000 / scale).clamp(i64::MIN.into(), i64::MAX.into()) as i64
        };
        assert_eq!(us_to_ticks(ticks, timestamp_scale), expected);
    }
}
