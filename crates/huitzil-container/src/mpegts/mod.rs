// SPDX-License-Identifier: MPL-2.0
//! MPEG-2 Transport Stream (MPEG-TS / M2TS) demuxer.
//!
//! Implements rules TS-D01 through TS-D47 (see `docs/rules/mpegts.md`).

mod audio;
use crate::bits;
mod history;
mod pes;
mod psi;
mod video;

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default)]
struct IntHasher(u64);
impl Hasher for IntHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517cc1b727220a95) ^ u64::from(b);
        }
    }
    fn write_u16(&mut self, i: u16) {
        self.0 = u64::from(i).wrapping_mul(0x517cc1b727220a95);
    }
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x517cc1b727220a95);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}
type IntMap<K, V> = HashMap<K, V, BuildHasherDefault<IntHasher>>;
use std::fmt;

use huitzil_core::{
    AllocError, Allocator, AudioParams, ByteSource, CodecConfig, CodecId, Diagnostic, HintPriority,
    IoError, Limits, Packet, Rational, Track, TrackKind, TransportHint, VideoParams,
};

use self::audio::{AudioFramer, is_framed_audio, sniff_audio_codec};
use self::pes::{
    ClockFold, RawPes, WrapUnwrapper, parse_pcm_bluray_header, parse_pes, parse_pgs_dimensions,
    strip_dvb_subtitle,
};
use self::psi::{ParsedPmt, PatEntry, PmtEs, PsiAssembler, codec_to_kind, parse_pat, parse_pmt};
use self::video::{
    AnnexBSplitter, extract_annexb_extradata, is_mpeg12_keyframe, parse_mpeg12_seq_header,
};
use crate::video_stream::vc1;
pub use crate::{SeekOutcome, Timeline};

/// Sequential I/O read buffer size (64 KiB, open choice §9).
const READ_BUF_SIZE: usize = 64 * 1024;
/// Seek-probe I/O chunk size (32 KiB, open choice §9).
const SEEK_PROBE_CHUNK: usize = 32 * 1024;
/// Initial sync detection window (64 KiB, open choice §9).
const INITIAL_SYNC_WINDOW: usize = 64 * 1024;
/// Consecutive `0x47` sync bytes required for initial format sniffing (open choice §9).
const INITIAL_SYNC_RUN: usize = 5;
/// Consecutive `0x47` sync bytes required for mid-stream resync (open choice §9).
const RESYNC_RUN: usize = 3;
/// Open probe media-time span (2 seconds at 90 kHz, open choice §9).
/// Maximum PTS span (in 90 kHz ticks) scanned during `open()` before stopping (2 s).
const OPEN_PROBE_SPAN_90K: i64 = 180_000;
/// Release wait for a PAT program whose PMT never arrives once an A/V program has been running
/// for 2.5 s (five missed 0.5 s ETSI TR 101 290 PMT intervals).
const MISSING_PMT_RELEASE_90K: i64 = 225_000;
/// Bytes read without a seek before emitting `Sequential` on a seekable source (2 MiB, Decision 9).
const SEQUENTIAL_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
/// Initial backstep size when searching for a keyframe before the bisection offset (512 KiB).
/// Doubles on each retry attempt if no keyframe <= target is found (up to 4 MiB per step).
const SEEK_BACKSTEP_BYTES: u64 = 512 * 1024;
/// Maximum backstep increment per retry attempt (4 MiB).
const SEEK_BACKSTEP_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Errors returned by [`TsDemuxer`].
#[derive(Debug)]
pub enum Error {
    Io(IoError),
    Alloc(AllocError),
    /// No valid MPEG-TS sync sequence was found at open (TS-D02, TS-D34).
    NoSync,
    /// No elementary streams were discovered in any PMT within the open probe window (TS-D34).
    NoTracks,
    /// Seek failed (no timestamps, non-monotonic, or probe budget exhausted) (TS-D32).
    SeekFailed(String),
    /// A configured resource limit was exceeded (TS-D35).
    LimitExceeded {
        what: &'static str,
        limit: u64,
        actual: u64,
    },
    /// The resumed stream is not a continuation of the original stream (Decision 6).
    NotContinuation,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Alloc(e) => write!(f, "allocation error: {e}"),
            Self::NoSync => write!(f, "no MPEG-TS sync byte sequence found"),
            Self::NoTracks => write!(f, "no tracks discovered in PMT"),
            Self::SeekFailed(msg) => write!(f, "seek failed: {msg}"),
            Self::LimitExceeded {
                what,
                limit,
                actual,
            } => write!(f, "{what} ({actual}) exceeds limit ({limit})"),
            Self::NotContinuation => write!(f, "resumed stream is not a continuation"),
        }
    }
}

impl std::error::Error for Error {}

impl From<IoError> for Error {
    fn from(e: IoError) -> Self {
        Self::Io(e)
    }
}

impl From<AllocError> for Error {
    fn from(e: AllocError) -> Self {
        Self::Alloc(e)
    }
}

/// Detected transport unit framing (TS-D01 / TS-B01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TsFormat {
    /// Total transport unit stride: 188, 192 (M2TS), or 204.
    stride: usize,
    /// Prefix bytes before the `0x47` sync byte: 4 for 192-byte M2TS, 0 otherwise.
    prefix: usize,
    /// File offset of the first aligned transport unit.
    first_unit_offset: u64,
}

/// Buffered reader over a [`ByteSource`] that never reads backwards on non-seekable sources.
struct StreamReader<S> {
    source: S,
    pos: u64,
    eof: bool,
    buf: Vec<u8>,
    valid: usize,
    buf_pos: usize,
    bytes_read_since_reset: u64,
    sequential_emitted: bool,
}

impl<S: ByteSource> StreamReader<S> {
    fn new(source: S) -> Self {
        Self {
            source,
            pos: 0,
            eof: false,
            buf: Vec::new(),
            valid: 0,
            buf_pos: 0,
            bytes_read_since_reset: 0,
            sequential_emitted: false,
        }
    }

    fn pos(&self) -> u64 {
        self.pos
    }

    fn seekable(&self) -> bool {
        self.source.seekable()
    }

    fn size(&self) -> Option<u64> {
        self.source.size()
    }

    fn emit_hint(&mut self, hint: TransportHint) {
        let size = self.source.size();
        let clamped = match hint {
            TransportHint::WillRead {
                offset,
                len,
                priority,
            } => {
                let len = clamp_len(offset, len, size);
                if len == 0 {
                    return;
                }
                TransportHint::WillRead {
                    offset,
                    len,
                    priority,
                }
            }
            TransportHint::SeekTarget { offset, len } => {
                let len = clamp_len(offset, len, size);
                if len == 0 {
                    return;
                }
                TransportHint::SeekTarget { offset, len }
            }
            other => other,
        };
        self.source.hint(clamped);
    }

    fn seek_to(&mut self, offset: u64) {
        self.pos = offset;
        self.eof = false;
        self.valid = 0;
        self.buf_pos = 0;
        self.bytes_read_since_reset = 0;
        self.sequential_emitted = false;
    }

    /// Ensures at least `min_bytes` are available in the internal buffer from `self.pos`,
    /// returning the available slice (may be shorter than `min_bytes` at EOF).
    fn fill(&mut self, min_bytes: usize) -> Result<&[u8], Error> {
        if self.source.aborted() {
            return Err(Error::Io(IoError::Aborted));
        }
        let avail = self.valid.saturating_sub(self.buf_pos);
        if avail >= min_bytes || self.eof {
            return Ok(&self.buf[self.buf_pos..self.valid]);
        }
        // Keep initialized storage across reads and seeks. Only the valid range
        // may be returned, even after a short read or an I/O error.
        let chunk = min_bytes.saturating_sub(avail).max(READ_BUF_SIZE);
        while self.valid - self.buf_pos < min_bytes {
            if self.buf_pos > 0 && self.buf.len() - self.valid < chunk {
                self.buf.copy_within(self.buf_pos..self.valid, 0);
                self.valid -= self.buf_pos;
                self.buf_pos = 0;
            }
            let end = self.valid.saturating_add(chunk);
            if end > self.buf.len() {
                self.buf.resize(end, 0);
            }
            let read_off = self.pos.saturating_add((self.valid - self.buf_pos) as u64);
            let n = self
                .source
                .read_at(read_off, &mut self.buf[self.valid..end])?;
            self.valid += n;
            if n == 0 {
                self.eof = true;
                break;
            }
            self.bytes_read_since_reset = self.bytes_read_since_reset.saturating_add(n as u64);
            if self.source.seekable()
                && !self.sequential_emitted
                && self.bytes_read_since_reset >= SEQUENTIAL_THRESHOLD_BYTES
            {
                self.sequential_emitted = true;
                self.source.hint(TransportHint::Sequential);
            }
        }
        Ok(&self.buf[self.buf_pos..self.valid])
    }

    fn consume(&mut self, n: usize) {
        let take = n.min(self.valid.saturating_sub(self.buf_pos));
        self.buf_pos += take;
        self.pos = self.pos.saturating_add(take as u64);
    }

    /// Direct positional read without disturbing the sequential buffer (seekable sources only).
    fn read_at_raw(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        if self.source.aborted() {
            return Err(Error::Io(IoError::Aborted));
        }
        Ok(self.source.read_at(offset, out)?)
    }
}

fn clamp_len(offset: u64, len: u64, size: Option<u64>) -> u64 {
    match size {
        Some(s) => s.saturating_sub(offset).min(len),
        None => len,
    }
}

/// Detects TS stride (188, 192, or 204) and first aligned unit offset (TS-D01, TS-D02).
fn detect_format(data: &[u8]) -> Option<TsFormat> {
    if data.len() < 188 {
        return None;
    }
    let candidates: [(usize, usize); 3] = [(188, 0), (192, 4), (204, 0)];
    let mut best: Option<(usize, TsFormat)> = None; // (run_len, format)

    for &(stride, prefix) in &candidates {
        let max_scan = data.len().saturating_sub(stride).min(4096);
        for start in 0..=max_scan {
            let sync_off = start + prefix;
            if sync_off >= data.len() || data[sync_off] != 0x47 {
                continue;
            }
            let max_possible = (data.len() - sync_off - 1) / stride + 1;
            let needed = INITIAL_SYNC_RUN.min(max_possible).max(1);
            let mut run = 1usize;
            while run < INITIAL_SYNC_RUN && sync_off + run * stride < data.len() {
                if data[sync_off + run * stride] == 0x47 {
                    run += 1;
                } else {
                    break;
                }
            }
            if run >= needed {
                let fmt = TsFormat {
                    stride,
                    prefix,
                    first_unit_offset: start as u64,
                };
                match best {
                    None => best = Some((run, fmt)),
                    Some((best_run, best_fmt)) => {
                        if run > best_run
                            || (run == best_run
                                && fmt.first_unit_offset < best_fmt.first_unit_offset)
                        {
                            best = Some((run, fmt));
                        }
                    }
                }
                break;
            }
        }
    }
    best.map(|(_, f)| f)
}

/// Spans and parser offsets always refer to the live slice. Compact only
/// on append, once the discarded prefix is at least as long as the tail.
#[derive(Debug, Default)]
struct AssemblyBuffer {
    storage: Vec<u8>,
    start: usize,
}

impl std::ops::Deref for AssemblyBuffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.storage[self.start..]
    }
}

impl AssemblyBuffer {
    fn clear(&mut self) {
        self.storage.clear();
        self.start = 0;
    }

    fn consume(&mut self, count: usize) {
        debug_assert!(count <= self.len());
        self.start += count;
        if self.is_empty() {
            self.clear();
        }
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.start != 0 && self.start >= self.len() {
            let len = self.len();
            self.storage.copy_within(self.start.., 0);
            self.storage.truncate(len);
            self.start = 0;
        }
        self.storage.extend_from_slice(bytes);
    }
}

/// Keep allocation failures in packet order until read_packet. The logical
/// length still counts toward held-frame and seek limits.
#[derive(Debug)]
struct Payload {
    buffer: Result<huitzil_core::PacketBuf, AllocError>,
    len: usize,
}

impl Payload {
    fn copy(allocator: &mut impl Allocator, bytes: &[u8]) -> Self {
        let len = bytes.len();
        let buffer = allocator.alloc_copy(bytes);
        Self { buffer, len }
    }
}

struct BorrowedAllocator<'a, A>(&'a mut A);
impl<A: Allocator> Allocator for BorrowedAllocator<'_, A> {
    fn alloc(&mut self, size: usize) -> Result<huitzil_core::PacketBuf, AllocError> {
        self.0.alloc(size)
    }
    fn alloc_copy(&mut self, bytes: &[u8]) -> Result<huitzil_core::PacketBuf, AllocError> {
        self.0.alloc_copy(bytes)
    }
}

#[derive(Debug)]
struct QueuedPacket {
    track_id: u32,
    pts: Option<i64>,
    dts: Option<i64>,
    duration: i64,
    keyframe: bool,
    pos: u64,
    data: Payload,
}

/// Per-PID PES assembly state.
#[derive(Debug)]
struct PidPesState {
    last_cc: Option<u8>,
    active: bool,
    pos: u64,
    corrupt: bool,
    expected_len: Option<usize>,
    buf: Vec<u8>,
}

impl PidPesState {
    fn new() -> Self {
        Self {
            last_cc: None,
            active: false,
            pos: 0,
            corrupt: false,
            expected_len: None,
            buf: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.last_cc = None;
        self.active = false;
        self.pos = 0;
        self.corrupt = false;
        self.expected_len = None;
        self.buf.clear();
    }
}

/// Per-track runtime demuxing state.
struct TrackState {
    track: Track,
    stream_type: u8,
    needs_sniff: bool,
    is_ac3_core: bool,
    au_splitter: Option<AnnexBSplitter>,
    audio_framer: Option<AudioFramer>,
    /// Start time (first demuxed packet PTS) in 90 kHz ticks (TS-D20).
    start_time: Option<i64>,
    /// Video frame duration tracking (TS-D25).
    last_dts: Option<i64>,
    aus_since_dts: i64,
    min_dts_step_direct: Option<i64>,
    min_dts_step_multi: Option<i64>,
    seq_duration: Option<i64>,
    /// TS-D48. From the last VC-1 sequence header.
    vc1: Option<vc1::Sequence>,
    /// Which of the demuxer's `clock_folds` belongs to its program.
    clock: usize,
}

impl TrackState {
    fn new(es: PmtEs, clock: usize, max_leading_garbage: usize) -> Self {
        let codec = es.track.codec.codec;
        let au_splitter = match codec {
            CodecId::H264 => Some(AnnexBSplitter::new(false, max_leading_garbage)),
            CodecId::Hevc => Some(AnnexBSplitter::new(true, max_leading_garbage)),
            _ => None,
        };
        let audio_framer = if is_framed_audio(codec) {
            Some(AudioFramer::new(codec))
        } else {
            None
        };
        Self {
            track: es.track,
            stream_type: es.stream_type,
            needs_sniff: es.needs_sniff,
            is_ac3_core: false,
            au_splitter,
            audio_framer,
            start_time: None,
            last_dts: None,
            aus_since_dts: 0,
            min_dts_step_direct: None,
            min_dts_step_multi: None,
            seq_duration: None,
            vc1: None,
            clock,
        }
    }

    fn new_ac3_core(pid: u16, clock: usize) -> Self {
        let track = Track {
            block_addition_mappings: Vec::new(),
            id: 0x1_0000 | u32::from(pid),
            kind: TrackKind::Audio,
            time_base: Rational::new(1, 90_000),
            codec: CodecConfig {
                codec: CodecId::Ac3,
                extradata: Vec::new(),
                video: None,
                audio: None,
                nal_format: None,
            },
            language: None,
            default: false,
            duration: None,
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
        };
        Self {
            track,
            stream_type: 0x83,
            needs_sniff: false,
            is_ac3_core: true,
            au_splitter: None,
            audio_framer: Some(AudioFramer::new(CodecId::Ac3)),
            start_time: None,
            last_dts: None,
            aus_since_dts: 0,
            min_dts_step_direct: None,
            min_dts_step_multi: None,
            seq_duration: None,
            vc1: None,
            clock,
        }
    }

    fn reset_media_state(&mut self, after_seek: bool) {
        if let Some(s) = &mut self.au_splitter {
            s.reset();
        }
        if let Some(f) = &mut self.audio_framer {
            f.reset(after_seek);
        }
    }

    fn video_duration(&self) -> i64 {
        self.seq_duration
            .or(self.min_dts_step_direct)
            .or(self.min_dts_step_multi)
            .unwrap_or(0)
    }

    fn update_video_dts(&mut self, dts: Option<i64>) {
        self.aus_since_dts += 1;
        if let Some(d) = dts {
            if let Some(prev) = self.last_dts {
                let diff = d - prev;
                if diff > 0 && self.aus_since_dts > 0 {
                    if self.aus_since_dts == 1 {
                        self.min_dts_step_direct = Some(match self.min_dts_step_direct {
                            Some(cur) => cur.min(diff),
                            None => diff,
                        });
                    } else {
                        let step = diff / self.aus_since_dts;
                        if step > 0 {
                            self.min_dts_step_multi = Some(match self.min_dts_step_multi {
                                Some(cur) => cur.min(step),
                                None => step,
                            });
                        }
                    }
                }
            }
            self.last_dts = Some(d);
            self.aus_since_dts = 0;
        }
    }
}

/// MPEG-2 Transport Stream (MPEG-TS / M2TS) demuxer.
pub struct TsDemuxer<S, A> {
    reader: StreamReader<S>,
    allocator: A,
    limits: Limits,
    format: TsFormat,
    /// Exposed tracks in PAT/PMT order (frozen at end of `open`, TS-D08, TS-D09).
    tracks: Vec<Track>,
    track_states: IntMap<u32, TrackState>,
    /// PID -> primary track_id.
    pid_to_track: IntMap<u16, u32>,
    /// PIDs that have a companion AC-3 core track (`0x1_0000 | pid`).
    truehd_core_pids: HashSet<u16>,
    /// TS-D35 live assembly bytes, excluding completed output.
    assembly_bytes: u64,
    pes_states: Vec<(u16, PidPesState)>,
    // TS and PSI parsers mask PIDs to 13 bits. Keep assembly iteration dense.
    pes_index: Box<[u16]>,
    is_pmt: Box<[bool]>,
    /// PSI assemblers.
    pat_asm: PsiAssembler,
    pmt_asms: HashMap<u16, PsiAssembler>,
    /// Programs discovered from PAT (in PAT order).
    programs: Vec<PatEntry>,
    /// Last seen PMT version_number per program_number (TS-D09).
    pmt_versions: HashMap<u16, u8>,
    /// Streams discovered in later PMT versions after open (reported once per PID, Decision 8).
    late_pmt_reported: HashSet<u16>,
    /// Pre-PMT TS packets buffered during `open()` before the first PMT arrives, so streams
    /// whose first TS packet precedes the PMT are not lost (works in forward-only mode too).
    pre_pmt_packets: Vec<(u64, [u8; 188])>,
    tracks_frozen: bool,
    /// 33-bit timestamp wrap unwrapper (TS-D17).
    wrap: WrapUnwrapper,
    /// TS-D50. One for each program with a PMT.
    clock_folds: Vec<ClockFold>,
    fold_clock_restarts: bool,
    /// Format start_time in 90 kHz ticks (TS-D20).
    start_time_90k: Option<i64>,
    /// Timeline offset applied after `resume()` (Decision 6).
    timeline_offset_90k: i64,
    history: history::History,
    /// Buffered packets ready to return from `read_packet()`.
    pending_packets: VecDeque<QueuedPacket>,
    /// Deferred limit error to report on next `read_packet()` (TS-D35).
    pending_limit_error: Option<Error>,
    /// Whether EOF flush has already run.
    flushed_eof: bool,
    /// Diagnostics accumulated during demuxing.
    diagnostics: Vec<Diagnostic>,
    /// Reusable scratch buffers for video AU and audio frame splitting.
    video_aus: Vec<video::VideoAu>,
    audio_frames: Vec<audio::AudioFrame>,
}

impl<S: ByteSource, A: Allocator> TsDemuxer<S, A> {
    /// Opens an MPEG-TS / M2TS stream, detects framing, discovers tracks via PAT/PMT,
    /// probes initial timestamps/extradata, and estimates duration on seekable sources.
    pub fn open(source: S, allocator: A, limits: Limits) -> Result<Self, Error> {
        Self::open_with(source, allocator, limits, &Default::default())
    }

    /// Opens with `OpenOptions::fold_clock_restarts`, which then counts from the first packet.
    pub fn open_with(
        source: S,
        allocator: A,
        limits: Limits,
        options: &crate::any::OpenOptions,
    ) -> Result<Self, Error> {
        Self::open_with_probe(
            source,
            allocator,
            limits,
            INITIAL_SYNC_WINDOW,
            options.fold_clock_restarts,
            |_| false,
        )
    }

    /// Probe a growing stream from a known transport packet boundary (HLS-D21).
    /// Once tracks are known, a temporary lack of input can end probing without
    /// flushing an incomplete PES. Other errors still fail the open.
    pub fn open_growing(
        source: S,
        allocator: A,
        limits: Limits,
        temporarily_empty: impl Fn(&IoError) -> bool,
    ) -> Result<Self, Error> {
        Self::open_with_probe(
            source,
            allocator,
            limits,
            INITIAL_SYNC_RUN * 204,
            false,
            temporarily_empty,
        )
    }

    fn open_with_probe(
        source: S,
        allocator: A,
        limits: Limits,
        sync_window: usize,
        fold_clock_restarts: bool,
        temporarily_empty: impl Fn(&IoError) -> bool,
    ) -> Result<Self, Error> {
        let mut reader = StreamReader::new(source);
        let probe = reader.fill(sync_window)?;
        let Some(format) = detect_format(probe) else {
            return Err(Error::NoSync);
        };
        if format.first_unit_offset > 0 {
            reader.consume(format.first_unit_offset as usize);
        }

        let mut demuxer = Self {
            reader,
            allocator,
            limits,
            format,
            tracks: Vec::new(),
            track_states: IntMap::default(),
            pid_to_track: IntMap::default(),
            truehd_core_pids: HashSet::new(),
            assembly_bytes: 0,
            pes_states: Vec::new(),
            pes_index: vec![u16::MAX; 8192].into_boxed_slice(),
            is_pmt: vec![false; 8192].into_boxed_slice(),
            pat_asm: PsiAssembler::default(),
            pmt_asms: HashMap::new(),
            programs: Vec::new(),
            pmt_versions: HashMap::new(),
            late_pmt_reported: HashSet::new(),
            pre_pmt_packets: Vec::new(),
            tracks_frozen: false,
            wrap: WrapUnwrapper::default(),
            clock_folds: Vec::new(),
            fold_clock_restarts,
            start_time_90k: None,
            timeline_offset_90k: 0,
            history: history::History::default(),
            pending_packets: VecDeque::new(),
            pending_limit_error: None,
            flushed_eof: false,
            diagnostics: Vec::new(),
            video_aus: Vec::new(),
            audio_frames: Vec::new(),
        };

        demuxer.probe_open(temporarily_empty)?;
        if demuxer.tracks.is_empty() {
            return Err(Error::NoTracks);
        }

        // Freeze track list at end of open (TS-D09 / Decision 8).
        demuxer.tracks_frozen = true;
        demuxer.pre_pmt_packets.clear();
        demuxer.pre_pmt_packets.shrink_to_fit();
        // Clear any limit errors seen during open probing (TS-D35 / TS-B35).
        demuxer.pending_limit_error = None;

        // Backfill video durations on buffered packets and finalize Track structs.
        demuxer.finalize_open_metadata();

        // Tail duration estimation on seekable sources with known size (TS-D21 / Decision 9).
        if demuxer.reader.seekable() && demuxer.reader.size().is_some() {
            demuxer.estimate_tail_durations()?;
        } else {
            // Non-seekable: durations are None, emit Sequential hint (Decision 6, 9).
            demuxer.reader.emit_hint(TransportHint::Sequential);
        }

        // TS-D46: reduced budgets can make the scan start observable.
        let defaults = Limits::default();
        if limits.max_ts_seek_drop_packets >= defaults.max_ts_seek_drop_packets
            && limits.max_ts_seek_hold_bytes >= defaults.max_ts_seek_hold_bytes
            && demuxer.reader.seekable()
        {
            demuxer.history.video = demuxer
                .tracks
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .map(|t| t.id);
            for packet in &demuxer.pending_packets {
                demuxer.history.record(packet);
            }
        }
        Ok(demuxer)
    }

    /// Returns the discovered tracks in PAT/PMT order.
    #[must_use]
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Returns the first presentation time of each track (in 90 kHz ticks) and the earliest
    /// audio/video origin in microseconds.
    #[must_use]
    pub fn first_times(&self) -> crate::FirstTimes {
        let starts = self
            .tracks
            .iter()
            .map(|t| {
                self.track_states
                    .get(&t.id)
                    .and_then(|st| st.start_time)
                    .map(|s| s.saturating_add(self.timeline_offset_90k))
            })
            .collect();
        crate::FirstTimes::new(&self.tracks, starts)
    }

    /// Drains and returns all diagnostics accumulated since the last call.
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }

    /// Reads the next demuxed packet, or `Ok(None)` at end-of-stream.
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            if let Some(err) = self.pending_limit_error.take() {
                return Err(err);
            }
            if let Some(q) = self.pending_packets.pop_front() {
                if q.keyframe && self.history.video == Some(q.track_id) {
                    self.history.record(&q);
                }
                return self.materialize_packet(q).map(Some);
            }
            if self.flushed_eof {
                return Ok(None);
            }
            if !self.step_one_ts_packet()? {
                self.flush_eof();
            }
        }
    }

    /// Seeks to `target_us` (microseconds).
    ///
    /// On non-seekable sources, returns `Ok(SeekOutcome::NeedsReopen { time_us: target_us })`
    /// with state unchanged (Decision 6).
    /// On seekable sources, uses timestamp bisection (TS-D32) and lands on the primary track's
    /// last keyframe with `pts <= target_us` (or first keyframe if none, Decision 7).
    pub fn seek(&mut self, target_us: i64) -> Result<SeekOutcome, Error> {
        if !self.reader.seekable() || self.reader.size().is_none() {
            return Ok(SeekOutcome::NeedsReopen { time_us: target_us });
        }
        let file_size = self.reader.size().unwrap_or(0);
        if self.tracks.is_empty() {
            return Ok(SeekOutcome::Done { landed_us: 0 });
        }

        let primary_id = self
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .map_or(self.tracks[0].id, |t| t.id);

        let target_90k = us_to_90k(target_us).saturating_sub(self.timeline_offset_90k);

        // TS-D32: cancel stale read-ahead without fetching the already probed head.
        self.reader.source.hint(TransportHint::SeekTarget {
            offset: self.format.first_unit_offset,
            len: 0,
        });
        // Step 1: Bisect over transport-unit-aligned offsets for primary track DTS (TS-D32).
        let (start_pos, prediction) = self.bisect_timestamp(primary_id, target_90k, file_size)?;

        // Step 2: Land on the primary track's last keyframe with pts <= target_90k (Decision 7).
        self.land_on_keyframe(primary_id, target_90k, start_pos, file_size, prediction)
    }

    /// TS-D50. If a program's clock starts again, let its times go on behind the old ones, from
    /// here on. Off at first, for announced breaks (`discontinuity_indicator`) too. A seek
    /// forgets the breaks before it, so this is for live streams that are only read forward.
    pub fn set_fold_clock_restarts(&mut self, enable: bool) {
        self.fold_clock_restarts = enable;
        for fold in &mut self.clock_folds {
            fold.enable(enable);
        }
    }

    /// Resumes demuxing from a new `ByteSource` (e.g. after `SeekOutcome::NeedsReopen`),
    /// validating that the PMT-derived track list matches and applying `timeline` (Decision 6).
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error> {
        let options = crate::any::OpenOptions {
            fold_clock_restarts: self.fold_clock_restarts,
            ..Default::default()
        };
        let allocator = BorrowedAllocator(&mut self.allocator);
        let temp = TsDemuxer::open_with(source, allocator, self.limits, &options)?;

        // Verify track list matches (ids, kinds, codecs).
        if temp.tracks.len() != self.tracks.len() {
            return Err(Error::NotContinuation);
        }
        for (a, b) in self.tracks.iter().zip(temp.tracks.iter()) {
            if a.id != b.id || a.kind != b.kind || a.codec.codec != b.codec.codec {
                return Err(Error::NotContinuation);
            }
        }

        // Compute timeline offset.
        self.timeline_offset_90k = match timeline {
            Timeline::Continues => 0,
            Timeline::StartsAt(us) => us_to_90k(us),
        };

        // Swap in the new reader and state from `temp`.
        self.history = temp.history;
        self.reader = temp.reader;
        self.format = temp.format;
        self.wrap = temp.wrap;
        self.clock_folds = temp.clock_folds;
        self.pending_packets = temp.pending_packets;
        self.pes_states = temp.pes_states;
        self.pes_index = temp.pes_index;
        self.is_pmt = temp.is_pmt;
        self.pat_asm = temp.pat_asm;
        self.pmt_asms = temp.pmt_asms;
        self.flushed_eof = temp.flushed_eof;
        self.pending_limit_error = None;

        // Update per-track state from `temp`.
        for (tid, st) in &mut self.track_states {
            if let Some(new_st) = temp.track_states.get(tid) {
                st.last_dts = new_st.last_dts;
                st.aus_since_dts = new_st.aus_since_dts;
                st.clock = new_st.clock;
            }
        }

        self.assembly_bytes = self.total_assembly_bytes();
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internal: Open probing & metadata finalization
    // -------------------------------------------------------------------------

    fn probe_open(&mut self, temporarily_empty: impl Fn(&IoError) -> bool) -> Result<(), Error> {
        let start_pos = self.reader.pos();
        let max_bytes = self.limits.max_ts_open_probe_bytes;
        let mut first_ts: Option<i64> = None;

        loop {
            if self.reader.pos().saturating_sub(start_pos) >= max_bytes {
                break;
            }
            match self.step_one_ts_packet() {
                Ok(true) => {}
                Ok(false) => {
                    self.flush_eof();
                    break;
                }
                Err(Error::Io(e)) if !self.tracks.is_empty() && temporarily_empty(&e) => break,
                Err(e) => return Err(e),
            }
            if let Some(last) = self.pending_packets.back()
                && let Some(ts) = last.pts.or(last.dts)
            {
                let f = *first_ts.get_or_insert(ts);
                let span = ts - f;
                let pmts_ready = self.all_programs_have_pmt()
                    || (span >= MISSING_PMT_RELEASE_90K && self.has_av_track());
                if pmts_ready && self.open_probe_satisfied(span) {
                    break;
                }
            }
        }
        Ok(())
    }

    fn all_programs_have_pmt(&self) -> bool {
        !self.programs.is_empty()
            && self
                .programs
                .iter()
                .all(|p| self.pmt_versions.contains_key(&p.program_number))
    }

    fn has_av_track(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| matches!(t.kind, TrackKind::Video | TrackKind::Audio))
    }

    fn open_probe_satisfied(&self, span_90k: i64) -> bool {
        if self.tracks.is_empty() {
            return false;
        }
        if span_90k >= OPEN_PROBE_SPAN_90K {
            return true;
        }
        // Check if every track has its initial timestamp, video has extradata + duration,
        // and no track is still waiting for sniffing.
        for t in &self.tracks {
            let Some(st) = self.track_states.get(&t.id) else {
                continue;
            };
            if st.track.kind == TrackKind::Other
                || (matches!(st.track.codec.codec, CodecId::Unknown(_)) && !st.needs_sniff)
            {
                continue;
            }
            if st.needs_sniff {
                return false;
            }
            if st.start_time.is_none() && !st.is_ac3_core && st.track.kind != TrackKind::Subtitle {
                return false;
            }
            if matches!(st.track.codec.codec, CodecId::H264 | CodecId::Hevc)
                && (st.track.codec.extradata.is_empty() || st.video_duration() == 0)
            {
                return false;
            }
        }
        true
    }

    fn finalize_open_metadata(&mut self) {
        // Compute format start_time (TS-D20 / TS-B20).
        let min_start = self
            .track_states
            .values()
            .filter_map(|s| s.start_time)
            .min();
        self.start_time_90k = min_start;
        for st in self.track_states.values_mut() {
            if st.start_time.is_none() {
                st.start_time = min_start;
            }
        }

        // Backfill video packet durations on buffered packets (TS-D25).
        for pkt in &mut self.pending_packets {
            if let Some(st) = self.track_states.get(&pkt.track_id)
                && st.track.kind == TrackKind::Video
            {
                let vd = st.video_duration();
                if vd > 0 {
                    pkt.duration = vd;
                }
            }
        }

        // Sync `self.tracks` with updated `TrackState.track`.
        for t in &mut self.tracks {
            if let Some(st) = self.track_states.get(&t.id) {
                *t = st.track.clone();
            }
        }
    }

    fn estimate_tail_durations(&mut self) -> Result<(), Error> {
        let Some(file_size) = self.reader.size() else {
            return Ok(());
        };
        let window = self.limits.max_ts_tail_window_bytes.min(file_size);
        if window < self.format.stride as u64 {
            return Ok(());
        }
        let raw_start = file_size.saturating_sub(window);
        // Align to transport unit boundary.
        let stride = self.format.stride as u64;
        let rel = raw_start.saturating_sub(self.format.first_unit_offset);
        let aligned_start = self.format.first_unit_offset + (rel / stride) * stride;
        // A wrong size may end before the first transport unit.
        let read_len = file_size.saturating_sub(aligned_start) as usize;
        if read_len < self.format.stride {
            return Ok(());
        }

        // Emit WillRead(Now) hint for the tail window (Decision 9).
        self.reader.emit_hint(TransportHint::WillRead {
            offset: aligned_start,
            len: read_len as u64,
            priority: HintPriority::Now,
        });

        let mut buf = Vec::new();
        buf.try_reserve_exact(read_len)
            .map_err(|_| AllocError::OutOfMemory {
                requested: read_len,
            })?;
        buf.resize(read_len, 0);
        let mut got = 0usize;
        while got < read_len {
            let n = self
                .reader
                .read_at_raw(aligned_start + got as u64, &mut buf[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);

        // Scan tail packets for max PTS per PID using our wrap unwrapper (cloned so we don't mutate).
        let mut wrap = self.wrap;
        let mut end_ts_by_pid: HashMap<u16, i64> = HashMap::new();
        let mut pos = 0usize;
        let prefix = self.format.prefix;
        let stride_u = self.format.stride;
        while pos + stride_u <= buf.len() {
            if buf[pos + prefix] != 0x47 {
                pos += 1;
                continue;
            }
            let ts = &buf[pos + prefix..pos + prefix + 188];
            let tei = (ts[1] & 0x80) != 0;
            let pusi = (ts[1] & 0x40) != 0;
            let pid = ((u16::from(ts[1] & 0x1F)) << 8) | u16::from(ts[2]);
            let afc = (ts[3] >> 4) & 0x03;
            pos += stride_u;

            if tei || pid == 0x1FFF || !pusi || (afc & 0x01) == 0 {
                continue;
            }
            let mut pay_start = 4usize;
            if (afc & 0x02) != 0 {
                let af_len = usize::from(ts[4]);
                pay_start = 5 + af_len;
            }
            if pay_start + 9 > 188 {
                continue;
            }
            let pay = &ts[pay_start..];
            if pay[0] == 0x00 && pay[1] == 0x00 && pay[2] == 0x01 && (pay[6] & 0xC0) == 0x80 {
                let flags = pay[7];
                if (flags & 0x80) != 0 && pay.len() >= 14 {
                    let raw_pts = ((u64::from((pay[9] >> 1) & 0x07)) << 30)
                        | (u64::from(pay[10]) << 22)
                        | (u64::from(pay[11] >> 1) << 15)
                        | (u64::from(pay[12]) << 7)
                        | u64::from(pay[13] >> 1);
                    let pts = wrap.unwrap(raw_pts);
                    end_ts_by_pid
                        .entry(pid)
                        .and_modify(|e| {
                            if pts > *e {
                                *e = pts;
                            }
                        })
                        .or_insert(pts);
                }
            }
        }

        // Update track durations (TS-D21 / TS-B21).
        for t in &mut self.tracks {
            let pid = (t.id & 0xFFFF) as u16;
            if let Some(&end_pts) = end_ts_by_pid.get(&pid)
                && let Some(st) = self.track_states.get_mut(&t.id)
                && let Some(start) = st.start_time
            {
                let extra = if st.track.kind == TrackKind::Video {
                    st.video_duration()
                } else {
                    0
                };
                let dur = (end_pts + extra).saturating_sub(start);
                if dur > 0 {
                    st.track.duration = Some(dur);
                    t.duration = Some(dur);
                }
            }
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internal: TS packet stepping, resync, PSI, PES, and framing
    // -------------------------------------------------------------------------

    /// Reads and processes one aligned TS transport unit. Returns `Ok(false)` at EOF.
    fn step_one_ts_packet(&mut self) -> Result<bool, Error> {
        let stride = self.format.stride;
        let prefix = self.format.prefix;

        loop {
            let unit_offset = self.reader.pos();
            let avail = self.reader.fill(stride)?;
            if avail.len() < stride {
                return Ok(false);
            }

            if avail[prefix] != 0x47 {
                // Mid-stream resync (TS-D03 / TS-B03).
                if !self.resync()? {
                    return Ok(false);
                }
                continue;
            }

            // Lend the backing allocation to packet processing, which may
            // replay pre-PMT packets but never reads from the source.
            let start = self.reader.buf_pos + prefix;
            let storage = std::mem::take(&mut self.reader.buf);
            self.reader.consume(stride);
            if let Some(ts) = storage[start..].first_chunk::<188>() {
                self.process_ts_packet(unit_offset, ts);
            }
            self.reader.buf = storage;
            return Ok(true);
        }
    }

    // Kept out of the loop over intact packets.
    #[cold]
    fn resync(&mut self) -> Result<bool, Error> {
        let stride = self.format.stride;
        let prefix = self.format.prefix;
        let start_off = self.reader.pos();
        let max_scan = self.limits.max_resync_scan;

        self.diagnostics.push(Diagnostic {
            rule: "TS-D03",
            offset: start_off,
            track: None,
        });

        // Advance past the bad byte first.
        self.reader.consume(1);

        loop {
            if self.reader.pos().saturating_sub(start_off) >= max_scan {
                return Ok(false);
            }
            let need = stride * RESYNC_RUN;
            let avail = self.reader.fill(need)?;
            if avail.len() < stride {
                return Ok(false);
            }
            let max_i = avail.len().saturating_sub(stride);
            for i in memchr::memchr_iter(0x47, &avail[prefix..=max_i + prefix]) {
                let max_possible = (avail.len() - (i + prefix) - 1) / stride + 1;
                let required = RESYNC_RUN.min(max_possible).max(1);
                let mut ok = true;
                for k in 1..required {
                    if avail[i + prefix + k * stride] != 0x47 {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    self.reader.consume(i);
                    return Ok(true);
                }
            }
            let advance = avail.len().saturating_sub(stride - 1).max(1);
            self.reader.consume(advance);
        }
    }

    fn process_ts_packet(&mut self, unit_offset: u64, ts: &[u8; 188]) {
        let tei = (ts[1] & 0x80) != 0;
        let pusi = (ts[1] & 0x40) != 0;
        let pid = ((u16::from(ts[1] & 0x1F)) << 8) | u16::from(ts[2]);
        let afc = (ts[3] >> 4) & 0x03;
        let cc = ts[3] & 0x0F;

        // TS-D04 / TS-B04: discard null packets and TEI packets immediately.
        if pid == 0x1FFF {
            return;
        }
        if tei {
            self.diagnostics.push(Diagnostic {
                rule: "TS-D04",
                offset: unit_offset,
                track: self.pid_to_track.get(&pid).copied(),
            });
            return;
        }

        // TS-D50: discontinuity_indicator, also in packets with nothing but a clock.
        if (afc & 0x02) != 0 && ts[4] >= 1 && (ts[5] & 0x80) != 0 {
            for fold in self.clock_folds.iter_mut().filter(|f| f.clock_pid == pid) {
                fold.announce_break();
            }
        }

        // TS-D05 / TS-B05: skip adaptation field; ignore packets with no payload.
        if (afc & 0x01) == 0 {
            return;
        }
        let mut payload_start = 4usize;
        if (afc & 0x02) != 0 {
            let af_len = usize::from(ts[4]);
            payload_start = 5 + af_len;
        }
        if payload_start >= 188 {
            return;
        }
        let payload = &ts[payload_start..];

        // PAT (PID 0x0000)
        if pid == 0x0000 {
            for sec in self.pat_asm.push(pusi, payload) {
                self.handle_pat(&sec);
            }
            return;
        }

        // PMT (any PID listed in PAT)
        if self.is_pmt[usize::from(pid)]
            && let Some(pmt_asm) = self.pmt_asms.get_mut(&pid)
        {
            let secs = pmt_asm.push(pusi, payload);
            for sec in secs {
                self.handle_pmt(unit_offset, &sec);
            }
            return;
        }

        // Elementary stream PID
        if self.pes_index[usize::from(pid)] == u16::MAX {
            if !self.tracks_frozen && self.tracks.is_empty() && self.pre_pmt_packets.len() < 256 {
                self.pre_pmt_packets.push((unit_offset, *ts));
            }
            return;
        }

        self.handle_es_ts_packet(unit_offset, pid, pusi, cc, payload);
    }

    fn handle_pat(&mut self, section: &[u8]) {
        let Some(entries) = parse_pat(section, self.limits.max_ts_programs) else {
            return;
        };
        for entry in entries {
            if !self
                .programs
                .iter()
                .any(|p| p.program_number == entry.program_number)
            {
                self.programs.push(entry);
            }
            self.is_pmt[usize::from(entry.pmt_pid)] = true;
            self.pmt_asms.entry(entry.pmt_pid).or_default();
        }
    }

    fn handle_pmt(&mut self, unit_offset: u64, section: &[u8]) {
        let Some(pmt) = parse_pmt(section) else {
            return;
        };
        if self.pmt_versions.get(&pmt.program_number) == Some(&pmt.version_number) {
            return; // TS-D09: ignore repeated PMT with same version_number.
        }
        self.pmt_versions
            .insert(pmt.program_number, pmt.version_number);
        let clock = self.clock_fold_of(&pmt);

        if self.tracks_frozen {
            // Decision 8 / TS-D09: drop streams added by a later PMT version and report diagnostic once.
            for es in pmt.streams {
                if !self.pid_to_track.contains_key(&es.pid) && self.late_pmt_reported.insert(es.pid)
                {
                    self.diagnostics.push(Diagnostic {
                        rule: "TS-D09",
                        offset: unit_offset,
                        track: Some(u32::from(es.pid)),
                    });
                }
            }
            return;
        }

        for es in pmt.streams {
            if self.pid_to_track.contains_key(&es.pid) {
                continue; // TS-D08: skip duplicate PIDs.
            }
            if self.tracks.len() >= self.limits.max_tracks {
                break;
            }
            let pid = es.pid;
            let has_ac3_core = es.has_ac3_core;
            let tid = es.track.id;
            let track_clone = es.track.clone();
            let st = TrackState::new(es, clock, self.limits.max_ts_au_leading_garbage);

            self.pid_to_track.insert(pid, tid);
            self.tracks.push(track_clone);
            self.track_states.insert(tid, st);
            self.pes_index[usize::from(pid)] = self.pes_states.len() as u16;
            self.pes_states.push((pid, PidPesState::new()));

            if has_ac3_core && self.tracks.len() < self.limits.max_tracks {
                let core_st = TrackState::new_ac3_core(pid, clock);
                let core_tid = core_st.track.id;
                self.truehd_core_pids.insert(pid);
                self.tracks.push(core_st.track.clone());
                self.track_states.insert(core_tid, core_st);
            }
        }

        // Replay any TS packets that arrived before the first PMT.
        if !self.tracks.is_empty() && !self.pre_pmt_packets.is_empty() {
            let buffered = std::mem::take(&mut self.pre_pmt_packets);
            for (off, pkt) in buffered {
                self.process_ts_packet(off, &pkt);
            }
        }
    }

    /// The place of the program's clock in `clock_folds`.
    fn clock_fold_of(&mut self, pmt: &ParsedPmt) -> usize {
        let folds = &mut self.clock_folds;
        let known = folds
            .iter()
            .position(|f| f.program_number == pmt.program_number);
        let place = known.unwrap_or(folds.len());
        if let Some(fold) = folds.get_mut(place) {
            fold.clock_pid = pmt.clock_pid;
        } else {
            folds.push(ClockFold::new(
                pmt.program_number,
                pmt.clock_pid,
                self.fold_clock_restarts,
            ));
        }
        place
    }

    fn handle_es_ts_packet(
        &mut self,
        unit_offset: u64,
        pid: u16,
        pusi: bool,
        cc: u8,
        payload: &[u8],
    ) {
        let mut completed_pes: Option<RawPes> = None;
        let mut cc_gap = false;

        if let Some((_, ps)) = self
            .pes_states
            .get_mut(usize::from(self.pes_index[usize::from(pid)]))
        {
            // TS-D06 / TS-B06: continuity counter duplicate & gap detection.
            if let Some(prev) = ps.last_cc {
                if cc == prev {
                    return; // duplicate packet -> drop
                }
                if cc != ((prev + 1) & 0x0F) {
                    cc_gap = true;
                    if ps.active {
                        ps.corrupt = true;
                    }
                }
            }
            ps.last_cc = Some(cc);

            if pusi {
                // Finish any previously active PES on this PID (TS-D15).
                if ps.active && !ps.buf.is_empty() {
                    completed_pes = Some(RawPes {
                        pid,
                        pos: ps.pos,
                        corrupt: ps.corrupt,
                        data: std::mem::take(&mut ps.buf),
                    });
                }
                ps.active = true;
                ps.pos = unit_offset;
                ps.corrupt = false;
                ps.expected_len = None;
                ps.buf.clear();
            } else if !ps.active {
                return;
            }
        }

        if cc_gap {
            self.diagnostics.push(Diagnostic {
                rule: "TS-D06",
                offset: unit_offset,
                track: self.pid_to_track.get(&pid).copied(),
            });
        }

        if let Some(pes) = completed_pes {
            self.dispatch_raw_pes(pes);
        }

        // Check memory limits before appending (TS-D35 / TS-B35).
        debug_assert_eq!(self.assembly_bytes, self.total_assembly_bytes());
        let total_assembly = self.assembly_bytes;
        let mut finished_bounded: Option<RawPes> = None;
        let mut limit_hit: Option<Error> = None;

        if let Some((_, ps)) = self
            .pes_states
            .get_mut(usize::from(self.pes_index[usize::from(pid)]))
        {
            self.assembly_bytes -= ps.buf.len() as u64;
            let new_pes_len = ps.buf.len().saturating_add(payload.len()) as u64;
            if new_pes_len > self.limits.max_packet_size {
                limit_hit = Some(Error::LimitExceeded {
                    what: "PES packet size",
                    limit: self.limits.max_packet_size,
                    actual: new_pes_len,
                });
                ps.active = false;
                ps.buf.clear();
                ps.expected_len = None;
            } else if total_assembly.saturating_add(payload.len() as u64)
                > self.limits.max_ts_assembly_bytes
            {
                limit_hit = Some(Error::LimitExceeded {
                    what: "TS assembly buffer",
                    limit: self.limits.max_ts_assembly_bytes,
                    actual: total_assembly.saturating_add(payload.len() as u64),
                });
                ps.active = false;
                ps.buf.clear();
                ps.expected_len = None;
            } else {
                ps.buf.extend_from_slice(payload);
                if ps.expected_len.is_none() && ps.buf.len() >= 6 {
                    let pes_len = usize::from(u16::from_be_bytes([ps.buf[4], ps.buf[5]]));
                    if pes_len > 0 {
                        ps.expected_len = Some(6 + pes_len);
                    }
                }
                if let Some(exp) = ps.expected_len
                    && ps.buf.len() >= exp
                {
                    ps.buf.truncate(exp);
                    finished_bounded = Some(RawPes {
                        pid,
                        pos: ps.pos,
                        corrupt: ps.corrupt,
                        data: std::mem::take(&mut ps.buf),
                    });
                    ps.active = false;
                    ps.expected_len = None;
                }
            }
            self.assembly_bytes += ps.buf.len() as u64;
        }

        if let Some(err) = limit_hit {
            self.diagnostics.push(Diagnostic {
                rule: "TS-D35",
                offset: unit_offset,
                track: self.pid_to_track.get(&pid).copied(),
            });
            if self.pending_limit_error.is_none() {
                self.pending_limit_error = Some(err);
            }
        }

        if let Some(pes) = finished_bounded {
            self.dispatch_raw_pes(pes);
        }
    }

    fn total_assembly_bytes(&self) -> u64 {
        let pes_bytes: usize = self.pes_states.iter().map(|(_, p)| p.buf.len()).sum();
        let media_bytes: usize = self
            .track_states
            .values()
            .map(|t| {
                t.au_splitter.as_ref().map_or(0, |s| s.buffered_bytes())
                    + t.audio_framer.as_ref().map_or(0, |f| f.buffered_bytes())
            })
            .sum();
        (pes_bytes + media_bytes) as u64
    }

    fn dispatch_raw_pes(&mut self, mut raw: RawPes) {
        self.parse_raw_pes(&raw);
        // TS-D35 counts live PES, splitter and held frame bytes, excluding
        // completed output. Refresh after a PES changes the media buffers.
        self.assembly_bytes = self.total_assembly_bytes();
        // The payload has been consumed. Reuse the assembly allocation on this PID.
        if raw.data.capacity() <= 128 * 1024
            && let Some((_, ps)) = self
                .pes_states
                .get_mut(usize::from(self.pes_index[usize::from(raw.pid)]))
        {
            raw.data.clear();
            ps.buf = raw.data;
        }
    }

    fn parse_raw_pes(&mut self, raw: &RawPes) {
        let Some(parsed) = parse_pes(&raw.data) else {
            return;
        };

        // Route HDMV TrueHD AC-3 core (stream_id == 0xFD, ext == 0x76) (TS-D13 / TS-B13).
        let tid = if self.truehd_core_pids.contains(&raw.pid)
            && parsed.stream_id == 0xFD
            && parsed.stream_id_extension == Some(0x76)
        {
            0x1_0000 | u32::from(raw.pid)
        } else {
            let Some(&t) = self.pid_to_track.get(&raw.pid) else {
                return;
            };
            t
        };

        let raw_pts = parsed.pts.map(|p| self.wrap.unwrap(p));
        let raw_dts = parsed.dts.map(|d| self.wrap.unwrap(d)).or(raw_pts);

        let Some(st) = self.track_states.get_mut(&tid) else {
            return;
        };

        let is_av = matches!(st.track.kind, TrackKind::Video | TrackKind::Audio);
        let shift = match (raw_dts, self.clock_folds.get_mut(st.clock)) {
            (Some(time), Some(fold)) => fold.shift_for(time, is_av),
            _ => 0,
        };
        let pts = raw_pts.map(|p| p.saturating_add(shift));
        let dts = raw_dts.map(|d| d.saturating_add(shift));

        // Payload sniffing for untagged 0x06 or non-HDMV 0x82/0x83/0x85/0x8A (TS-D12 / TS-B12).
        if st.needs_sniff {
            st.needs_sniff = false;
            if let Some(sniffed) = sniff_audio_codec(st.stream_type, parsed.payload) {
                st.track.codec.codec = sniffed;
                st.track.kind = codec_to_kind(sniffed);
                if is_framed_audio(sniffed) {
                    st.audio_framer = Some(AudioFramer::new(sniffed));
                }
            }
        }

        // H.264 / HEVC Annex B AU splitting (TS-D23..TS-D27).
        if let Some(splitter) = &mut st.au_splitter {
            self.video_aus.clear();
            splitter.push_into(
                &mut self.allocator,
                parsed.payload,
                pts,
                dts,
                raw.pos,
                raw.corrupt,
                &mut self.video_aus,
            );
            for au in self.video_aus.drain(..) {
                if let Ok(data) = &au.data.buffer {
                    init_video(&mut st.track.codec, data);
                }
                if st.start_time.is_none()
                    && let Some(p) = au.pts
                {
                    st.start_time = Some(p);
                }
                st.update_video_dts(au.dts);
                let dur = st.video_duration();
                self.pending_packets.push_back(QueuedPacket {
                    track_id: tid,
                    pts: au.pts,
                    dts: au.dts,
                    duration: dur,
                    keyframe: au.keyframe,
                    pos: au.pos,
                    data: au.data,
                });
            }
            return;
        }

        // Framed audio splitting (TS-D28, TS-D29).
        if let Some(framer) = &mut st.audio_framer {
            framer.inspect = !self.tracks_frozen;
            self.audio_frames.clear();
            let updates = framer.push_into(
                &mut self.allocator,
                parsed.payload,
                pts,
                raw.pos,
                raw.corrupt,
                &mut self.audio_frames,
            );
            if let Some(rc) = updates.refined_codec {
                st.track.codec.codec = rc;
                st.track.kind = codec_to_kind(rc);
                framer.set_codec(rc);
            }
            if let Some(mut ap) = updates.params {
                ap.profile = audio::merge_profile(st.track.codec.audio, ap.profile);
                st.track.codec.audio = Some(ap);
            }
            if let Some(ed) = updates.extradata
                && st.track.codec.extradata.is_empty()
            {
                st.track.codec.extradata = ed;
            }
            for fr in self.audio_frames.drain(..) {
                if st.start_time.is_none()
                    && let Some(p) = fr.pts
                {
                    st.start_time = Some(p);
                }
                self.pending_packets.push_back(QueuedPacket {
                    track_id: tid,
                    pts: fr.pts,
                    dts: fr.dts,
                    duration: fr.duration,
                    keyframe: fr.keyframe,
                    pos: fr.pos,
                    data: fr.data,
                });
            }
            return;
        }

        // Unframed codecs (MPEG-1/2 Video, MPEG-4 Visual, VC-1, Blu-ray LPCM, DVB sub, PGS, etc.).
        let codec = st.track.codec.codec;
        let mut duration = 0i64;
        let mut keyframe = true;
        let mut payload = parsed.payload;

        match codec {
            CodecId::Mpeg1Video | CodecId::Mpeg2Video => {
                keyframe = is_mpeg12_keyframe(parsed.payload);
                if st.track.codec.extradata.is_empty()
                    && let Some(info) = parse_mpeg12_seq_header(parsed.payload)
                {
                    st.track.codec.extradata = info.extradata;
                    st.track.codec.video = Some(VideoParams {
                        width: info.width,
                        height: info.height,
                        color: None,
                        mastering_display: None,
                        content_light: None,
                        dolby_vision_config: None,
                        frame_rate: info.frame_rate,
                        field_order: info.field_order,
                        sample_aspect_ratio: None,
                        rotation_degrees: None,
                        fourcc: None,
                    });
                    st.seq_duration = info.frame_duration_90k;
                } else if let Some(params) = &mut st.track.codec.video
                    && params.field_order == Some(huitzil_core::FieldOrder::Interlaced)
                    && let Some(order) = video::picture_order(parsed.payload)
                {
                    params.field_order = Some(order);
                }
                st.update_video_dts(dts);
                duration = st.video_duration();
            }
            // TS-D48.
            CodecId::Vc1 => {
                if let Some((sequence, video)) = vc1::sequence(payload) {
                    st.vc1 = Some(sequence);
                    if st.track.codec.extradata.is_empty()
                        && let Some(setup) = vc1::setup(payload)
                    {
                        st.track.codec.extradata = setup.to_vec();
                        st.seq_duration = video.frame_rate.map(|r| {
                            (90_000 * i64::from(r.den) + i64::from(r.num) / 2) / i64::from(r.num)
                        });
                        st.track.codec.video = Some(video);
                    }
                }
                keyframe = st.vc1.is_some_and(|s| vc1::is_keyframe(payload, s));
                st.update_video_dts(dts);
                duration = st.video_duration();
            }
            CodecId::PcmBluray => {
                if let Some((sr, ch, dur)) = parse_pcm_bluray_header(parsed.payload) {
                    if ch > 0 {
                        st.track.codec.audio = Some(AudioParams {
                            profile: None,
                            sample_rate: sr,
                            channels: ch,
                            bits_per_sample: None,
                        });
                    }
                    duration = dur;
                }
            }
            CodecId::DvbSubtitle => {
                payload = strip_dvb_subtitle(parsed.payload);
            }
            CodecId::HdmvPgs => {
                if st.track.codec.video.is_none()
                    && let Some((w, h)) = parse_pgs_dimensions(parsed.payload)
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
                }
            }
            _ => {}
        }

        if st.start_time.is_none()
            && let Some(p) = pts
        {
            st.start_time = Some(p);
        }

        self.pending_packets.push_back(QueuedPacket {
            track_id: tid,
            pts,
            dts,
            duration,
            keyframe,
            pos: raw.pos,
            data: Payload::copy(&mut self.allocator, payload),
        });
    }

    /// Flushes active unbounded PES packets in ascending `pos` order, then flushes held
    /// video/audio packets (TS-D18 / TS-B18).
    fn flush_eof(&mut self) {
        if self.flushed_eof {
            return;
        }
        self.flushed_eof = true;

        let mut active_pes: Vec<RawPes> = Vec::new();
        for (pid, ps) in &mut self.pes_states {
            if ps.active && !ps.buf.is_empty() {
                active_pes.push(RawPes {
                    pid: *pid,
                    pos: ps.pos,
                    corrupt: ps.corrupt,
                    data: std::mem::take(&mut ps.buf),
                });
                ps.active = false;
                ps.expected_len = None;
            }
        }
        active_pes.sort_by_key(|p| p.pos);
        for pes in active_pes {
            self.dispatch_raw_pes(pes);
        }

        // Flush video AU splitters and held audio frames in track order.
        let track_ids: Vec<u32> = self.tracks.iter().map(|t| t.id).collect();
        for tid in track_ids {
            if let Some(st) = self.track_states.get_mut(&tid) {
                if let Some(splitter) = &mut st.au_splitter
                    && let Some(au) = splitter.flush(&mut self.allocator)
                {
                    if let Ok(data) = &au.data.buffer {
                        init_video(&mut st.track.codec, data);
                    }
                    let dur = st.video_duration();
                    self.pending_packets.push_back(QueuedPacket {
                        track_id: tid,
                        pts: au.pts,
                        dts: au.dts,
                        duration: dur,
                        keyframe: au.keyframe,
                        pos: au.pos,
                        data: au.data,
                    });
                }
                if let Some(framer) = &mut st.audio_framer {
                    for fr in framer.flush() {
                        self.pending_packets.push_back(QueuedPacket {
                            track_id: tid,
                            pts: fr.pts,
                            dts: fr.dts,
                            duration: fr.duration,
                            keyframe: fr.keyframe,
                            pos: fr.pos,
                            data: fr.data,
                        });
                    }
                }
            }
        }
        self.assembly_bytes = self.total_assembly_bytes();
    }

    fn materialize_packet(&mut self, q: QueuedPacket) -> Result<Packet, Error> {
        let buf = q.data.buffer?;
        let off = self.timeline_offset_90k;
        Ok(Packet {
            side_data: Vec::new(),
            track_id: q.track_id,
            pts: q.pts.map(|v| v.saturating_add(off)),
            dts: q.dts.map(|v| v.saturating_add(off)),
            duration: q.duration,
            keyframe: q.keyframe,
            pos: q.pos,
            data: buf,
            trim_start_samples: 0,
            trim_end_samples: 0,
        })
    }

    // -------------------------------------------------------------------------
    // Internal: Seeking (TS-D32 + Decision 7)
    // -------------------------------------------------------------------------

    /// Probes for the first packet of `primary_id` with a valid DTS at or after `offset`,
    /// returning `(unit_pos, dts)`.
    fn probe_dts_at(
        &mut self,
        primary_id: u32,
        offset: u64,
        file_size: u64,
    ) -> Result<Option<(u64, i64)>, Error> {
        let stride = self.format.stride as u64;
        let prefix = self.format.prefix;
        let target_pid = (primary_id & 0xFFFF) as u16;
        let mut wrap = self.wrap;
        let mut cur = align_unit(offset, self.format.first_unit_offset, stride);
        let max_end = cur
            .saturating_add(self.limits.max_ts_seek_probe_bytes)
            .min(file_size);
        let mut chunk = vec![0u8; SEEK_PROBE_CHUNK];

        while cur < max_end {
            let to_read = (max_end - cur).min(chunk.len() as u64) as usize;
            // A source may return less than one transport unit, e.g. at a cache block boundary.
            let mut n = 0usize;
            while n < self.format.stride {
                let got = self
                    .reader
                    .read_at_raw(cur + n as u64, &mut chunk[n..to_read])?;
                if got == 0 {
                    break;
                }
                n += got;
            }
            if n < self.format.stride {
                break;
            }
            let mut i = 0usize;
            while i + self.format.stride <= n {
                if chunk[i + prefix] != 0x47 {
                    i += 1;
                    continue;
                }
                let ts = &chunk[i + prefix..i + prefix + 188];
                let tei = (ts[1] & 0x80) != 0;
                let pusi = (ts[1] & 0x40) != 0;
                let pid = ((u16::from(ts[1] & 0x1F)) << 8) | u16::from(ts[2]);
                let afc = (ts[3] >> 4) & 0x03;
                let unit_pos = cur + i as u64;
                i += self.format.stride;

                if tei || !pusi || pid != target_pid || (afc & 0x01) == 0 {
                    continue;
                }
                let mut pay_start = 4usize;
                if (afc & 0x02) != 0 {
                    pay_start = 5 + usize::from(ts[4]);
                }
                if pay_start + 9 > 188 {
                    continue;
                }
                let pay = &ts[pay_start..];
                if pay[0] == 0x00 && pay[1] == 0x00 && pay[2] == 0x01 && (pay[6] & 0xC0) == 0x80 {
                    let flags = pay[7];
                    let pts_dts = flags >> 6;
                    if pts_dts == 3 && pay.len() >= 19 {
                        let raw_dts = ((u64::from((pay[14] >> 1) & 0x07)) << 30)
                            | (u64::from(pay[15]) << 22)
                            | (u64::from(pay[16] >> 1) << 15)
                            | (u64::from(pay[17]) << 7)
                            | u64::from(pay[18] >> 1);
                        return Ok(Some((unit_pos, wrap.unwrap(raw_dts))));
                    } else if (pts_dts & 2) != 0 && pay.len() >= 14 {
                        let raw_pts = ((u64::from((pay[9] >> 1) & 0x07)) << 30)
                            | (u64::from(pay[10]) << 22)
                            | (u64::from(pay[11] >> 1) << 15)
                            | (u64::from(pay[12]) << 7)
                            | u64::from(pay[13] >> 1);
                        return Ok(Some((unit_pos, wrap.unwrap(raw_pts))));
                    }
                }
            }
            cur = cur.saturating_add((n / self.format.stride * self.format.stride) as u64);
        }
        Ok(None)
    }

    fn bisect_timestamp(
        &mut self,
        primary_id: u32,
        target_90k: i64,
        file_size: u64,
    ) -> Result<(u64, Option<u64>), Error> {
        let stride = self.format.stride as u64;
        let first_off = self.format.first_unit_offset;
        let Some((lo_pos_init, lo_dts_init)) =
            self.probe_dts_at(primary_id, first_off, file_size)?
        else {
            return Err(Error::SeekFailed("no timestamps on primary track".into()));
        };
        if target_90k <= lo_dts_init {
            return Ok((first_off, None));
        }

        // Probe near the end of the file.
        let tail_start = file_size
            .saturating_sub(self.limits.max_ts_tail_window_bytes.min(file_size))
            .max(first_off);
        let Some((hi_pos_init, hi_dts_init)) =
            self.probe_dts_at(primary_id, tail_start, file_size)?
        else {
            return Ok((lo_pos_init, None));
        };
        if target_90k >= hi_dts_init {
            return Ok((hi_pos_init, None));
        }

        let mut lo_pos = lo_pos_init;
        let mut lo_dts = lo_dts_init;
        let mut hi_pos = hi_pos_init;
        let mut hi_dts = hi_dts_init;
        let mut prediction = None;
        let mut probes = 2usize;
        let mut use_bisect_next = false;
        let mut interp_streak = 0usize;
        let mut streak_start_span = hi_pos.saturating_sub(lo_pos);

        while probes < self.limits.max_ts_seek_probes && hi_pos.saturating_sub(lo_pos) > 256 * 1024
        {
            let span = hi_pos - lo_pos;
            if lo_dts == target_90k {
                break;
            }
            // Both bounds bracket the target. Check distance even when the
            // progress guard would otherwise force the next probe to bisect.
            let num = u128::from(target_90k.abs_diff(lo_dts));
            let den = u128::from(hi_dts.abs_diff(lo_dts));
            let est_off = ((u128::from(span) * num) / den) as u64;
            if est_off <= 256 * 1024 {
                break;
            }
            let did_interp = !use_bisect_next;
            let raw_mid = if did_interp {
                if interp_streak == 0 {
                    streak_start_span = span;
                }
                // Aim early because a probe finds the next PES.
                let est_off = est_off.saturating_sub(96 * 1024);
                let margin = (SEEK_PROBE_CHUNK as u64).min(span / 4).max(stride);
                lo_pos + est_off.clamp(margin, span.saturating_sub(margin))
            } else {
                use_bisect_next = false;
                interp_streak = 0;
                lo_pos + span / 2
            };
            let mid = align_unit(raw_mid, first_off, stride);
            let mid = if mid <= lo_pos || mid >= hi_pos {
                align_unit(lo_pos + span / 2, first_off, stride)
            } else {
                mid
            };
            if mid <= lo_pos || mid >= hi_pos {
                break;
            }
            // Fetch the likely landing window with the first estimate.
            if probes == 2 {
                let window = self.history.window(target_90k, lo_pos + est_off, span, den);
                let (offset, end) = if let Some(window) = window {
                    let start = align_unit(window.start, first_off, stride);
                    prediction = Some(start..window.end);
                    (start, window.end)
                } else {
                    (
                        mid.saturating_sub(SEEK_BACKSTEP_BYTES).max(first_off),
                        mid.saturating_add(SEEK_BACKSTEP_BYTES),
                    )
                };
                self.reader.emit_hint(TransportHint::WillRead {
                    offset,
                    len: end - offset,
                    priority: HintPriority::Now,
                });
            }
            probes += 1;
            let Some((p_pos, p_dts)) = self.probe_dts_at(primary_id, mid, file_size)? else {
                hi_pos = mid;
                use_bisect_next = true;
                interp_streak = 0;
                continue;
            };
            if p_dts <= target_90k {
                if p_pos > lo_pos {
                    lo_pos = p_pos;
                    lo_dts = p_dts;
                } else {
                    // Probe landed at or before lo_pos; fall back to bisection.
                    use_bisect_next = true;
                    interp_streak = 0;
                    continue;
                }
            } else {
                hi_pos = mid;
                hi_dts = p_dts;
            }
            // Allow 2 interpolation steps (bracketing lo and hi) before checking progress;
            // if the span did not shrink by at least half, fall back to bisection next
            // to guarantee logarithmic convergence on VBR or non-monotonic streams.
            if did_interp {
                interp_streak += 1;
                if interp_streak >= 2 {
                    if hi_pos.saturating_sub(lo_pos) > streak_start_span / 2 {
                        use_bisect_next = true;
                    }
                    interp_streak = 0;
                }
            }
        }

        Ok((
            lo_pos,
            prediction.filter(|w| w.contains(&lo_pos)).map(|w| w.start),
        ))
    }

    fn land_on_keyframe(
        &mut self,
        primary_id: u32,
        target_90k: i64,
        bisect_pos: u64,
        file_size: u64,
        prediction: Option<u64>,
    ) -> Result<SeekOutcome, Error> {
        let first_off = self.format.first_unit_offset;
        let stride = self.format.stride as u64;
        let mut start_pos = if bisect_pos > first_off {
            align_unit(
                bisect_pos
                    .saturating_sub(SEEK_BACKSTEP_BYTES)
                    .max(first_off),
                first_off,
                stride,
            )
        } else {
            first_off
        };

        // Try starting at `start_pos`, stepping back if no keyframe <= target_90k is found.
        let mut window_end = bisect_pos
            .saturating_add(READ_BUF_SIZE as u64)
            .min(file_size);
        let mut backstep = SEEK_BACKSTEP_BYTES;
        let ordinary_start = start_pos;
        let ordinary_end = window_end;
        start_pos = prediction.unwrap_or(start_pos);
        for attempt in -i32::from(prediction.is_some())..8 {
            // Emit SeekTarget hint before reading so the transport cancels stale prefetches
            // and can fetch the landing window cleanly (Decision 9).
            // A retry needs only the new prefix. Replay the cached suffix to
            // preserve PES assembly and packet order across the old boundary.
            let hint_len = window_end.saturating_sub(start_pos);
            window_end = start_pos;
            self.reader.emit_hint(TransportHint::SeekTarget {
                offset: start_pos,
                len: hint_len,
            });
            self.reset_for_seek(start_pos);
            let mut dropped = 0usize;
            let mut buffered: Vec<QueuedPacket> = Vec::new();
            let mut buffered_bytes: u64 = 0;
            let mut best_kf_idx: Option<usize> = None;
            let mut best_kf_pts: Option<i64> = None;
            let mut first_kf_idx: Option<usize> = None;
            let mut first_kf_pts: Option<i64> = None;

            while dropped < self.limits.max_ts_seek_drop_packets
                && buffered_bytes < self.limits.max_ts_seek_hold_bytes
            {
                while self.pending_packets.is_empty() && !self.flushed_eof {
                    if !self.step_one_ts_packet()? {
                        self.flush_eof();
                    }
                }
                let Some(pkt) = self.pending_packets.pop_front() else {
                    break;
                };
                dropped += 1;
                let idx = buffered.len();
                if pkt.track_id == primary_id {
                    if pkt.keyframe
                        && let Some(p) = pkt.pts.or(pkt.dts)
                    {
                        self.history.record(&pkt);
                        if first_kf_idx.is_none() {
                            first_kf_idx = Some(idx);
                            first_kf_pts = Some(p);
                        }
                        if p <= target_90k {
                            // TS-D33. A PES can yield audio ahead of its video keyframe.
                            buffered_bytes = 0;
                            buffered.retain(|q| {
                                let keep = q.track_id != primary_id
                                    && q.pts.or(q.dts).is_none_or(|t| t >= p);
                                if keep {
                                    buffered_bytes =
                                        buffered_bytes.saturating_add(q.data.len as u64);
                                }
                                keep
                            });
                            best_kf_idx = Some(buffered.len());
                            best_kf_pts = Some(p);
                        } else {
                            buffered.push(pkt);
                            break;
                        }
                    } else if pkt.dts.is_some_and(|d| d > target_90k)
                        && (best_kf_idx.is_some() || (start_pos > first_off && attempt < 7))
                    {
                        // Once primary DTS exceeds target_90k, no later keyframe can have
                        // pts <= target_90k (pts >= dts). Stop reading forward immediately.
                        buffered.push(pkt);
                        break;
                    }
                }
                buffered_bytes = buffered_bytes.saturating_add(pkt.data.len as u64);
                buffered.push(pkt);
            }

            // TS-D46: a miss or truncated scan must retry the original search.
            if attempt < 0
                && (best_kf_idx.is_none()
                    || dropped >= self.limits.max_ts_seek_drop_packets
                    || buffered_bytes >= self.limits.max_ts_seek_hold_bytes)
            {
                start_pos = ordinary_start;
                window_end = if ordinary_start < window_end {
                    window_end
                } else {
                    ordinary_end
                };
                continue;
            }
            // If we found a keyframe <= target_90k, or we're already at the start of the file, land!
            if best_kf_idx.is_some() || start_pos <= first_off || attempt == 7 {
                let (chosen_idx, landed_pts) = match (best_kf_idx, best_kf_pts) {
                    (Some(i), Some(p)) => (i, p),
                    _ => match (first_kf_idx, first_kf_pts) {
                        (Some(i), Some(p)) => (i, p),
                        _ => (0, self.start_time_90k.unwrap_or(0)),
                    },
                };

                // Keep the chosen keyframe and subsequent primary packets, plus audio/other >= landed_pts.
                let mut kept = VecDeque::new();
                for (i, pkt) in buffered.into_iter().enumerate() {
                    let keep = if pkt.track_id == primary_id {
                        i >= chosen_idx
                    } else {
                        pkt.pts.or(pkt.dts).is_none_or(|p| p >= landed_pts)
                    };
                    if keep {
                        kept.push_back(pkt);
                    }
                }
                // Prepend kept packets before anything still in `self.pending_packets`.
                while let Some(p) = self.pending_packets.pop_front() {
                    if p.track_id == primary_id || p.pts.or(p.dts).is_none_or(|ts| ts >= landed_pts)
                    {
                        kept.push_back(p);
                    }
                }
                self.pending_packets = kept;

                let landed_us =
                    ticks_90k_to_us(landed_pts.saturating_add(self.timeline_offset_90k));
                return Ok(SeekOutcome::Done { landed_us });
            }

            // Step back progressively and retry.
            backstep = (backstep * 2).min(SEEK_BACKSTEP_MAX_BYTES);
            start_pos = align_unit(
                start_pos.saturating_sub(backstep).max(first_off),
                first_off,
                stride,
            );
        }

        Err(Error::SeekFailed("could not locate keyframe".into()))
    }

    fn reset_for_seek(&mut self, offset: u64) {
        self.reader.seek_to(offset);
        self.assembly_bytes = 0;
        self.pending_packets.clear();
        self.pending_limit_error = None;
        self.flushed_eof = false;
        for fold in &mut self.clock_folds {
            fold.reset();
        }
        for (_, ps) in &mut self.pes_states {
            ps.reset();
        }
        for st in self.track_states.values_mut() {
            st.reset_media_state(true);
        }
    }
}

fn align_unit(offset: u64, first_off: u64, stride: u64) -> u64 {
    if offset <= first_off || stride == 0 {
        return first_off;
    }
    first_off + ((offset - first_off) / stride) * stride
}

fn us_to_90k(us: i64) -> i64 {
    crate::sat_i64((i128::from(us) * 90_000) / 1_000_000)
}

fn ticks_90k_to_us(ticks: i64) -> i64 {
    crate::sat_i64((i128::from(ticks) * 1_000_000) / 90_000)
}

fn init_video(codec: &mut CodecConfig, au: &[u8]) {
    if codec.extradata.is_empty()
        && let Some(ed) = extract_annexb_extradata(codec.codec, au)
    {
        codec.extradata = ed;
        let nals: Vec<&[u8]> = video::iter_nals(au).collect();
        codec.video = crate::video_stream::parameters(codec.codec, &nals);
    }
}

#[cfg(test)]
thread_local! {
    static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Lets tests compare the work on damaged input with its size.
#[inline]
fn count_steps(steps: usize) {
    #[cfg(test)]
    STEPS.set(STEPS.get() + steps);
    #[cfg(not(test))]
    let _ = steps;
}

#[cfg(test)]
mod work_tests;

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    #[test]
    fn conversions_preserve_rounding_and_saturate() {
        for x in [i64::MIN, i64::MAX] {
            assert_eq!(ticks_90k_to_us(x), x);
            assert_eq!(i128::from(us_to_90k(x)), i128::from(x) * 9 / 100);
        }
        assert_eq!(ticks_90k_to_us(90_000), 1_000_000);
        assert_eq!(us_to_90k(-1_000_001), -90_000);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_us_to_90k_and_ticks_90k_to_us() {
        let us_any: i64 = kani::any();
        let ticks_any: i64 = kani::any();
        let _ = us_to_90k(us_any);
        let _ = ticks_90k_to_us(ticks_any);
        let us: i64 = kani::any();
        kani::assume((-10_000..=10_000).contains(&us));
        let rt = ticks_90k_to_us(us_to_90k(us));
        let diff = (rt - us).abs();
        assert!(diff <= 11);

        kani::assume(us_any <= i64::MIN + 8 || us_any >= i64::MAX - 8);
        const LIMIT: i64 = (i64::MAX as i128 * 9 / 100) as i64;
        kani::assume(
            (LIMIT - 8..=LIMIT + 8).contains(&ticks_any)
                || (-LIMIT - 8..=-LIMIT + 8).contains(&ticks_any),
        );
        assert_eq!(
            us_to_90k(us_any),
            (i128::from(us_any) * 90_000 / 1_000_000).clamp(i64::MIN.into(), i64::MAX.into())
                as i64
        );
        assert_eq!(
            ticks_90k_to_us(ticks_any),
            (i128::from(ticks_any) * 1_000_000 / 90_000).clamp(i64::MIN.into(), i64::MAX.into())
                as i64
        );
    }

    /// Proves that `align_unit(offset, first_off, stride)` never panics, always returns
    /// `>= first_off`, returns `<= offset` when `offset >= first_off`, and satisfies
    /// `(result - first_off) % stride == 0` when `stride > 0`.
    /// Bounded to `offset, first_off <= 1 << 32` and `stride` in `{0, 188, 192}` (TS/M2TS
    /// packet sizes plus the zero edge case) because unbounded 64-bit `(x / y) * y` overflow
    /// checks stall CBMC's SAT solver.
    #[kani::proof]
    fn kani_align_unit() {
        let offset: u64 = kani::any();
        let first_off: u64 = kani::any();
        kani::assume(offset <= (1u64 << 32));
        kani::assume(first_off <= (1u64 << 32));
        let stride_pick: u8 = kani::any();
        let stride: u64 = match stride_pick % 3 {
            0 => 0,
            1 => 188,
            _ => 192,
        };

        let res = align_unit(offset, first_off, stride);
        assert!(res >= first_off);
        if offset >= first_off {
            assert!(res <= offset);
        }
        if stride > 0 {
            assert_eq!((res - first_off) % stride, 0);
        }
    }
}

#[cfg(test)]
mod copy_tests;

#[cfg(test)]
mod open_hardening_tests {
    use super::*;
    use huitzil_core::HeapAllocator;

    struct CountingSource<'a> {
        data: &'a [u8],
        max_read: usize,
    }
    impl ByteSource for CountingSource<'_> {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let start = (offset as usize).min(self.data.len());
            let n = buf.len().min(self.data.len() - start);
            buf[..n].copy_from_slice(&self.data[start..start + n]);
            self.max_read = self.max_read.max(start + n);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }
        fn seekable(&self) -> bool {
            false
        }
    }

    fn crc32_mpeg(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04C1_1DB7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn psi_packet(pid: u16, cc: &mut u8, table_id: u8, ext_id: u16, body: &[u8]) -> [u8; 188] {
        let section_len = 5 + body.len() + 4;
        let mut sec = Vec::with_capacity(3 + section_len);
        sec.push(table_id);
        sec.push(0xB0 | ((section_len >> 8) as u8 & 0x0F));
        sec.push((section_len & 0xFF) as u8);
        sec.extend_from_slice(&ext_id.to_be_bytes());
        sec.push(0xC1); // version 0, current_next = 1
        sec.push(0); // section_number
        sec.push(0); // last_section_number
        sec.extend_from_slice(body);
        sec.extend_from_slice(&crc32_mpeg(&sec).to_be_bytes());

        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10 | (*cc & 0x0F);
        *cc = (*cc + 1) & 0x0F;
        pkt[4] = 0; // pointer_field
        pkt[5..5 + sec.len()].copy_from_slice(&sec);
        pkt
    }

    fn pes_aac_packet(pid: u16, cc: &mut u8, pts_90k: u64) -> [u8; 188] {
        // Minimal 7-byte ADTS AAC frame (48 kHz, stereo, 7 bytes).
        let adts: [u8; 7] = [0xFF, 0xF1, 0x50, 0x80, 0x00, 0xE0, 0xFC];
        let mut pes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
        pes.push(0x21 | (((pts_90k >> 30) as u8 & 0x07) << 1));
        pes.push(((pts_90k >> 22) & 0xFF) as u8);
        pes.push(0x01 | (((pts_90k >> 15) as u8 & 0x7F) << 1));
        pes.push(((pts_90k >> 7) & 0xFF) as u8);
        pes.push(0x01 | (((pts_90k & 0x7F) as u8) << 1));
        pes.extend_from_slice(&adts);

        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let payload_len = pes.len();
        let af_len = 184 - 1 - payload_len;
        pkt[3] = 0x30 | (*cc & 0x0F);
        *cc = (*cc + 1) & 0x0F;
        pkt[4] = af_len as u8;
        pkt[5] = 0;
        pkt[5 + af_len..5 + af_len + payload_len].copy_from_slice(&pes);
        pkt
    }

    #[test]
    fn missing_pmt_program_releases_after_2_5s() {
        let mut ts = Vec::new();
        let mut cc_pat = 0;
        let mut cc_pmt = 0;
        let mut cc_aud = 0;
        // PAT lists program 1 (PMT PID 0x100) AND program 2 (PMT PID 0x200, never sent).
        let pat_body = [0x00, 0x01, 0xE1, 0x00, 0x00, 0x02, 0xE2, 0x00];
        let pmt_body = [
            0xE1, 0x01, 0xF0, 0x00, // PCR PID 0x101, program_info_length 0
            0x0F, 0xE1, 0x01, 0xF0, 0x00, // ADTS AAC on PID 0x101
        ];
        ts.extend_from_slice(&psi_packet(0, &mut cc_pat, 0x00, 1, &pat_body));
        ts.extend_from_slice(&psi_packet(0x100, &mut cc_pmt, 0x02, 1, &pmt_body));
        // 10 seconds of AAC packets (every 0.5 s = 45_000 ticks), padded to > 256 KiB total.
        for i in 0..20u64 {
            ts.extend_from_slice(&pes_aac_packet(0x101, &mut cc_aud, i * 45_000));
        }
        // Append trailing padding packets so we can prove open() stopped early (~2.5 s) rather
        // than reading the whole stream.
        for _ in 0..2000 {
            ts.extend_from_slice(&pes_aac_packet(0x101, &mut cc_aud, 20 * 45_000));
        }

        let src = CountingSource {
            data: &ts,
            max_read: 0,
        };
        let demuxer = TsDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
        assert_eq!(demuxer.tracks().len(), 1);
        assert_eq!(demuxer.tracks()[0].codec.codec, CodecId::Aac);
        assert!(demuxer.reader.pos() < ts.len() as u64 / 2);
    }
}
