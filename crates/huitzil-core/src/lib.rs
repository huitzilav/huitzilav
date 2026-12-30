// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! Core platform-neutral types, I/O traits, allocator traits, limits, and diagnostics.

pub mod lang;
mod seek_slot;

use std::fmt;
use std::ops::{Deref, DerefMut};

pub use seek_slot::SeekSlot;

/// I/O error returned by [`ByteSource::read_at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoError {
    /// The operation was aborted by the caller (permanent; the source is unusable afterwards).
    Aborted,
    /// The operation was interrupted because it was superseded by a newer request; the source stays usable.
    Interrupted,
    /// Unexpected end of stream.
    UnexpectedEof,
    /// Underlying I/O failure with a human-readable message.
    Other(String),
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Aborted => write!(f, "I/O aborted"),
            Self::Interrupted => write!(f, "I/O interrupted"),
            Self::UnexpectedEof => write!(f, "unexpected end of stream"),
            Self::Other(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for IoError {}

impl From<std::io::Error> for IoError {
    fn from(err: std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::UnexpectedEof => Self::UnexpectedEof,
            _ => Self::Other(err.to_string()),
        }
    }
}

/// Allocation error returned by [`Allocator::alloc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllocError {
    /// Requested size could not be allocated.
    OutOfMemory { requested: usize },
}

impl fmt::Display for AllocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfMemory { requested } => {
                write!(f, "out of memory allocating {requested} bytes")
            }
        }
    }
}

impl std::error::Error for AllocError {}

/// Priority of a [`TransportHint::WillRead`] hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintPriority {
    Now,
    Soon,
}

/// Hint emitted by a demuxer to inform the transport ([`ByteSource`]) of upcoming I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportHint {
    /// Bytes the demuxer will read next, in this order. Ranges are absolute file offsets.
    WillRead {
        offset: u64,
        len: u64,
        priority: HintPriority,
    },
    /// Where the seek index lives (fMP4 `sidx`, or the `mfro`/`mfra` tail), so the host can fetch or cache it.
    IndexAt { offset: u64, len: u64 },
    /// The exact range a seek just chose: reads start here.
    SeekTarget { offset: u64, len: u64 },
    /// Reading resumes here once the announced index bytes arrive, and surely takes `len` bytes.
    /// Cancels nothing.
    Landing { offset: u64, len: u64 },
    /// No more random access is expected; the host may prefetch ahead aggressively.
    Sequential,
    /// Needed repeatedly. Load behind other work and keep while the source is open.
    Keep { offset: u64, len: u64 },
}

/// Positional byte source provided by the host.
///
/// Returning `Ok(0)` from [`ByteSource::read_at`] indicates end of stream.
/// When [`ByteSource::seekable`] returns `false`, callers must never request
/// an offset below the end of what they have already consumed.
pub trait ByteSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError>;
    fn size(&self) -> Option<u64>;
    fn seekable(&self) -> bool;
    fn aborted(&self) -> bool {
        false
    }
    /// Would this range read without waiting? Return true when unknown.
    fn resident(&self, _offset: u64, _len: u64) -> bool {
        true
    }
    fn hint(&mut self, _hint: TransportHint) {}
}

/// Exclusive storage. Dropping it returns the allocation to its owner.
pub trait HostBuffer: std::any::Any + Send {
    /// Initialized payload bytes.
    fn bytes(&self) -> &[u8];
    /// Same payload, exclusively borrowed.
    fn bytes_mut(&mut self) -> &mut [u8];
}

/// Owned packet payload returned by an allocator.
pub enum PacketBuf {
    /// Rust-owned bytes.
    Vec(Vec<u8>),
    /// Host allocation, recoverable by the originating allocator via downcast.
    Host(Box<dyn HostBuffer>),
}
impl Clone for PacketBuf {
    fn clone(&self) -> Self {
        Self::Vec(self.to_vec())
    }
}
impl PartialEq for PacketBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}
impl Eq for PacketBuf {}
impl fmt::Debug for PacketBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PacketBuf").field(&self.as_slice()).finish()
    }
}

impl PacketBuf {
    /// Creates a `PacketBuf` from an existing `Vec<u8>`.
    #[must_use]
    pub fn from_vec(vec: Vec<u8>) -> Self {
        Self::Vec(vec)
    }

    /// Consumes the `PacketBuf` and copies host storage or returns the underlying `Vec<u8>`.
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Vec(v) => v,
            Self::Host(b) => b.bytes().to_vec(),
        }
    }

    /// Returns the buffer contents as a byte slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Vec(v) => v,
            Self::Host(b) => b.bytes(),
        }
    }

    /// Returns the buffer contents as a mutable byte slice.
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Vec(v) => v,
            Self::Host(b) => b.bytes_mut(),
        }
    }

    /// Returns the number of bytes in the buffer.
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Returns `true` if the buffer has length 0.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl Deref for PacketBuf {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for PacketBuf {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

/// Packet payload allocator provided by the host.
pub trait Allocator {
    fn alloc(&mut self, size: usize) -> Result<PacketBuf, AllocError>;
    /// Allocate a packet initialized with exactly these bytes.
    fn alloc_copy(&mut self, bytes: &[u8]) -> Result<PacketBuf, AllocError> {
        let mut buf = self.alloc(bytes.len())?;
        buf.as_mut_slice()
            .get_mut(..bytes.len())
            .ok_or(AllocError::OutOfMemory {
                requested: bytes.len(),
            })?
            .copy_from_slice(bytes);
        Ok(buf)
    }
}

/// Default heap allocator using fallible `Vec::try_reserve_exact`.
#[derive(Debug, Default, Clone, Copy)]
pub struct HeapAllocator;

impl Allocator for HeapAllocator {
    fn alloc_copy(&mut self, bytes: &[u8]) -> Result<PacketBuf, AllocError> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(bytes.len())
            .map_err(|_| AllocError::OutOfMemory {
                requested: bytes.len(),
            })?;
        buf.extend_from_slice(bytes);
        Ok(PacketBuf::Vec(buf))
    }
    fn alloc(&mut self, size: usize) -> Result<PacketBuf, AllocError> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(size)
            .map_err(|_| AllocError::OutOfMemory { requested: size })?;
        buf.resize(size, 0);
        Ok(PacketBuf::Vec(buf))
    }
}

/// Rational time base (`num / den` seconds per tick).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rational {
    pub num: u32,
    pub den: u32,
}

impl Rational {
    #[must_use]
    pub const fn new(num: u32, den: u32) -> Self {
        Self { num, den }
    }
}

/// High-level media kind of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

/// Codec identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecId {
    H264,
    Hevc,
    Av1,
    Vp9,
    Aac,
    Ac3,
    Eac3,
    Opus,
    Flac,
    Unknown([u8; 4]),
    Mpeg1Video,
    Mpeg2Video,
    Mpeg4Visual,
    Vc1,
    Mp1,
    Mp2,
    Mp3,
    AacLatm,
    Dts,
    TrueHd,
    PcmBluray,
    DvbSubtitle,
    DvbTeletext,
    HdmvPgs,
    HdmvText,
    BinData,
    Vp8,
    Theora,
    Mjpeg,
    MsMpeg4V3,
    Wmv3,
    Vorbis,
    Mlp,
    Alac,
    Pcm {
        bits: u8,
        float: bool,
        big_endian: bool,
    },
    SubRip,
    Ass,
    WebVtt,
    DvdSubtitle,
    Png,
    Gif,
    Tiff,
    Ttf,
    Otf,
    /// Closed captions in a track of their own. A packet is a QuickTime sample: boxes with byte pairs, `cdat` for the
    /// first field and `cdt2` for the second.
    Cea608,
    /// Signed 8-bit linear PCM (e.g. QuickTime/MOV `sowt`/`twos`/`lpcm` 8-bit audio).
    PcmS8,
}

/// NAL unit framing format for H.264/HEVC streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalFormat {
    /// Start-code delimited Annex B byte stream (e.g. MPEG-TS).
    AnnexB,
    /// Length-prefixed NAL units with the given length field size in bytes (typically 4, e.g. ISOBMFF).
    LengthPrefixed(u8),
}

/// CICP colour parameters (from `colr` nclx/nclc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorInfo {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: Option<bool>,
}

/// SMPTE ST 2086 mastering display colour volume (from `mdcv`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MasteringDisplay {
    /// Green, blue, red in units of 1/50000.
    pub primaries_xy: [(u16, u16); 3],
    pub white_point_xy: (u16, u16),
    pub max_luminance: u32,
    pub min_luminance: u32,
}

/// Content light level information (from `clli`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentLightLevel {
    pub max_cll: u16,
    pub max_fall: u16,
}

/// Display order, independent of how the fields are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldOrder {
    Progressive,
    TopFirst,
    BottomFirst,
    /// Interlaced, with no stated display order.
    Interlaced,
}

/// Video-specific track parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoParams {
    pub width: u16,
    pub height: u16,
    pub color: Option<ColorInfo>,
    pub mastering_display: Option<MasteringDisplay>,
    pub content_light: Option<ContentLightLevel>,
    pub dolby_vision_config: Option<Vec<u8>>,
    pub frame_rate: Option<Rational>,
    /// None when neither the container nor the bitstream indicates scan type.
    pub field_order: Option<FieldOrder>,
    pub sample_aspect_ratio: Option<Rational>,
    pub rotation_degrees: Option<u16>,
    /// Container four-character code (e.g. `b"XVID"`, `b"DIVX"`, `b"mp4v"`), when known.
    pub fourcc: Option<[u8; 4]>,
}

/// Codec profile of an audio stream, when known. Append-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioProfile {
    DtsCore,
    DtsEs,
    Dts9624,
    DtsHdHra,
    DtsHdMa,
    DtsExpress,
    /// DTS:X carried with HD Master Audio.
    DtsX,
    DtsUhd,
    TrueHd,
    TrueHdAtmos,
    Eac3,
    Eac3Atmos,
}

/// Audio-specific track parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioParams {
    pub profile: Option<AudioProfile>,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: Option<u8>,
}

/// Codec configuration for a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecConfig {
    pub codec: CodecId,
    pub extradata: Vec<u8>,
    pub video: Option<VideoParams>,
    pub audio: Option<AudioParams>,
    pub nal_format: Option<NalFormat>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideDataKind {
    BlockAdditional,
    Hdr10Plus,
    /// CUVA T/UWA 005.1 (HDR Vivid) dynamic metadata payload.
    HdrVivid,
    /// Per-frame Dolby Vision RPU payload.
    DolbyVisionRpu,
    /// Replacement decoder configuration for this track (HLS-D32).
    NewExtradata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideData {
    pub kind: SideDataKind,
    /// Stored BlockAddID, defaulting to one.
    pub id: u64,
    /// Matching BlockAddIDType, or zero.
    pub mapping_type: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockAdditionMapping {
    /// Zero when the mapping has no associated BlockAddIDValue.
    pub id: u64,
    pub mapping_type: u64,
    pub extra_data: Vec<u8>,
}

/// Stream/track metadata discovered at open time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub block_addition_mappings: Vec<BlockAdditionMapping>,
    pub id: u32,
    pub kind: TrackKind,
    pub time_base: Rational,
    pub codec: CodecConfig,
    pub language: Option<String>,
    pub default: bool,
    pub duration: Option<i64>,
    pub name: Option<String>,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub visual_impaired: bool,
    pub original: bool,
    pub commentary: bool,
    pub codec_delay_ns: Option<u64>,
    pub seek_preroll_ns: Option<u64>,
}

/// Chapter marker discovered in a container (e.g. Matroska `ChapterAtom`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter {
    pub uid: u64,
    pub start_ns: u64,
    pub end_ns: Option<u64>,
    pub title: Option<String>,
}

/// Embedded attachment discovered in a container (e.g. Matroska `AttachedFile`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub media_type: String,
    pub offset: u64,
    pub length: u64,
}

/// A single demuxed media packet (sample).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub side_data: Vec<SideData>,
    pub track_id: u32,
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub duration: i64,
    pub keyframe: bool,
    pub pos: u64,
    pub data: PacketBuf,
    /// Samples per channel to cut off at the front, counted at the rate of the decoded sound.
    pub trim_start_samples: u32,
    /// The same at the end.
    pub trim_end_samples: u32,
}

/// Configured resource limits for parsing and allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum size in bytes for buffered container boxes (`moov`, `moof`). Default: 16 MiB.
    pub max_box_size: u64,
    /// Maximum size in bytes for a single packet payload. Default: 32 MiB.
    pub max_packet_size: u64,
    /// Maximum additions per packet (default 16). Combined payloads also obey max_packet_size.
    pub max_block_additions: usize,
    /// Maximum encoded text sidecar size in bytes (16 MiB).
    pub max_text_subtitle_bytes: u64,
    /// Maximum nonempty events in a text sidecar (200,000).
    pub max_text_subtitle_events: usize,
    /// Maximum number of tracks allowed in a container. Default: 64.
    pub max_tracks: usize,
    /// Maximum number of samples allowed in a single fragment. Default: 100_000.
    pub max_samples_per_fragment: usize,
    /// Maximum bytes to scan forward while attempting to resync after damage. Default: 16 MiB.
    pub max_resync_scan: u64,
    /// Maximum bytes retained in the look-behind reorder buffer on non-seekable sources
    /// when a track's samples are stored out of file order. Default: 32 MiB.
    pub max_reorder_buffer: u64,
    /// Maximum total bytes held across in-flight MPEG-TS PES, AU, and audio carry buffers. Default: 8 MiB.
    pub max_ts_assembly_bytes: u64,
    /// Maximum bytes scanned during MPEG-TS `open()` probing. Default: 4 MiB.
    pub max_ts_open_probe_bytes: u64,
    /// Maximum bytes scanned from the tail of a seekable MPEG-TS file for duration estimation. Default: 512 KiB.
    pub max_ts_tail_window_bytes: u64,
    /// Maximum bytes scanned per timestamp probe during MPEG-TS seek bisection. Default: 2 MiB.
    pub max_ts_seek_probe_bytes: u64,
    /// Maximum number of timestamp probes per MPEG-TS seek. Default: 32.
    pub max_ts_seek_probes: usize,
    /// Total bytes and windows per SUP seek.
    pub max_sup_seek_bytes: u64,
    pub max_sup_seek_probes: usize,
    /// Maximum packets dropped while advancing to the landed keyframe inside MPEG-TS `seek()`. Default: 4096.
    pub max_ts_seek_drop_packets: usize,
    /// Maximum total packet payload bytes held while advancing to the landed keyframe inside MPEG-TS `seek()`. Default: 32 MiB.
    pub max_ts_seek_hold_bytes: u64,
    /// Maximum number of programs tracked from an MPEG-TS PAT. Default: 64.
    pub max_ts_programs: usize,
    /// Maximum leading bytes buffered before the first Annex B start code in an MPEG-TS video AU splitter. Default: 256 KiB.
    pub max_ts_au_leading_garbage: usize,
    /// Maximum size in bytes for the EBML header element in Matroska/WebM. Default: 64 KiB.
    pub max_mkv_ebml_header_size: u64,
    /// Maximum total bytes of level-1 header master elements read during Matroska open. Default: 16 MiB.
    pub max_mkv_header_bytes: u64,
    /// Maximum size in bytes of a Matroska `Cues` element. Default: 16 MiB.
    pub max_mkv_cues_size: u64,
    /// Maximum number of seek index entries (Cues or no-Cues cluster index) in Matroska. Default: 200_000.
    pub max_mkv_index_entries: usize,
    /// Maximum size in bytes of a single Matroska attachment read via `read_attachment`. Default: 32 MiB.
    pub max_mkv_attachment_size: u64,
    /// Maximum number of attachments recorded in a Matroska file. Default: 256.
    pub max_mkv_attachments: usize,
    /// Maximum number of `SeekHead` entries followed during Matroska open. Default: 64.
    pub max_mkv_seekhead_entries: usize,
    /// Maximum bytes scanned forward from a chosen cluster while looking for a primary keyframe during Matroska `seek()`. Default: 32 MiB.
    pub max_mkv_seek_scan_bytes: u64,
    /// Maximum size in bytes of an HLS playlist. Default: 16 MiB.
    pub max_hls_playlist_bytes: u64,
    /// Maximum total bytes produced by `EXT-X-DEFINE` substitution and relative segment URI base
    /// expansion while parsing an HLS playlist. Default: 32 MiB.
    pub max_hls_expanded_bytes: u64,
    /// Maximum number of segments in an HLS media playlist. Default: 100_000.
    pub max_hls_segments: usize,
    /// Maximum length in bytes of a single line in an HLS playlist. Default: 64 KiB.
    pub max_hls_line_bytes: usize,
    /// Maximum number of `EXT-X-DEFINE` variables in an HLS playlist. Default: 256.
    pub max_hls_defines: usize,
    /// Maximum number of segment step-backs during an HLS seek when `EXTINF` is nominal. Default: 8.
    pub max_hls_seek_step_backs: usize,
    /// Maximum number of packets held from the latest candidate keyframe during an HLS seek. Default: 4096.
    pub max_hls_seek_hold_packets: usize,
    /// Maximum total packet payload bytes held during an HLS seek or base-offset probe. Default: 32 MiB.
    pub max_hls_seek_hold_bytes: u64,
    /// Maximum stream bytes traversed by lazy raw audio indexing. Default: 1 GiB.
    pub max_raw_index_scan_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_box_size: 16 * 1024 * 1024,
            max_text_subtitle_bytes: 16 * 1024 * 1024,
            max_text_subtitle_events: 200_000,
            max_block_additions: 16,
            max_packet_size: 32 * 1024 * 1024,
            max_tracks: 64,
            max_samples_per_fragment: 100_000,
            max_resync_scan: 16 * 1024 * 1024,
            max_reorder_buffer: 32 * 1024 * 1024,
            max_ts_assembly_bytes: 8 * 1024 * 1024,
            max_ts_open_probe_bytes: 4 * 1024 * 1024,
            max_ts_tail_window_bytes: 512 * 1024,
            max_ts_seek_probe_bytes: 2 * 1024 * 1024,
            max_ts_seek_probes: 32,
            max_sup_seek_bytes: 16 * 1024 * 1024,
            max_sup_seek_probes: 64,
            max_ts_seek_drop_packets: 4096,
            max_ts_seek_hold_bytes: 32 * 1024 * 1024,
            max_ts_programs: 64,
            max_ts_au_leading_garbage: 256 * 1024,
            max_mkv_ebml_header_size: 64 * 1024,
            max_mkv_header_bytes: 16 * 1024 * 1024,
            max_mkv_cues_size: 16 * 1024 * 1024,
            max_mkv_index_entries: 200_000,
            max_mkv_attachment_size: 32 * 1024 * 1024,
            max_mkv_attachments: 256,
            max_mkv_seekhead_entries: 64,
            max_mkv_seek_scan_bytes: 32 * 1024 * 1024,
            max_hls_playlist_bytes: 16 * 1024 * 1024,
            max_hls_expanded_bytes: 32 * 1024 * 1024,
            max_hls_segments: 100_000,
            max_hls_line_bytes: 64 * 1024,
            max_hls_defines: 256,
            max_hls_seek_step_backs: 8,
            max_hls_seek_hold_packets: 4096,
            max_hls_seek_hold_bytes: 32 * 1024 * 1024,
            max_raw_index_scan_bytes: 1 << 30,
        }
    }
}

/// Diagnostic event emitted when a named tolerance or recovery rule fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diagnostic {
    pub rule: &'static str,
    pub offset: u64,
    pub track: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_heap_alloc_copy() {
        struct DefaultCopy;
        impl Allocator for DefaultCopy {
            fn alloc(&mut self, size: usize) -> Result<PacketBuf, AllocError> {
                HeapAllocator.alloc(size)
            }
        }
        for allocator in [&mut DefaultCopy as &mut dyn Allocator, &mut HeapAllocator] {
            for bytes in [&[][..], &[1, 2, 3]] {
                assert_eq!(allocator.alloc_copy(bytes).unwrap().as_slice(), bytes);
            }
        }
    }
    #[test]
    fn heap_allocator_allocates_exact_zeroed_buf() {
        let mut alloc = HeapAllocator;
        let buf = alloc.alloc(128).expect("alloc should succeed");
        assert_eq!(buf.len(), 128);
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn limits_default_values() {
        let limits = Limits::default();
        assert_eq!(limits.max_box_size, 16 * 1024 * 1024);
        assert_eq!(limits.max_packet_size, 32 * 1024 * 1024);
    }
}
