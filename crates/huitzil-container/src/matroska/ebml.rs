// SPDX-License-Identifier: MPL-2.0
//! EBML binary framing, VINT decoding, scalar parsers, and buffered `ByteSource` reader.
//!
//! Implements RFC 8794 §4–§7, §11–§13 (MKV-D01..MKV-D04, MKV-D36).

use std::ops::Range;

use huitzil_core::{ByteSource, HintPriority, IoError, TransportHint};

/// Sequential I/O read buffer size (64 KiB, open choice §9).
pub(crate) const READ_BUF_SIZE: usize = 64 * 1024;
/// Bytes read without a seek before emitting `Sequential` on a seekable source (2 MiB, Decision 9).
pub(crate) const SEQUENTIAL_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;

// -----------------------------------------------------------------------------
// EBML & Matroska Element IDs (RFC 8794, RFC 9559)
// -----------------------------------------------------------------------------

pub(crate) const ID_EBML: u32 = 0x1A45_DFA3;
pub(crate) const ID_EBML_MAX_ID_LENGTH: u32 = 0x42F2;
pub(crate) const ID_EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
pub(crate) const ID_DOC_TYPE: u32 = 0x4282;

pub(crate) const ID_VOID: u32 = 0xEC;
pub(crate) const ID_CRC32: u32 = 0xBF;

pub(crate) const ID_SEGMENT: u32 = 0x1853_8067;

// Level 1 elements
pub(crate) const ID_SEEK_HEAD: u32 = 0x114D_9B74;
pub(crate) const ID_INFO: u32 = 0x1549_A966;
pub(crate) const ID_CLUSTER: u32 = 0x1F43_B675;
pub(crate) const ID_TRACKS: u32 = 0x1654_AE6B;
pub(crate) const ID_CUES: u32 = 0x1C53_BB6B;
pub(crate) const ID_ATTACHMENTS: u32 = 0x1941_A469;
pub(crate) const ID_CHAPTERS: u32 = 0x1043_A770;
pub(crate) const ID_TAGS: u32 = 0x1254_C367;

// SeekHead children
pub(crate) const ID_SEEK: u32 = 0x4DBB;
pub(crate) const ID_SEEK_ID: u32 = 0x53AB;
pub(crate) const ID_SEEK_POSITION: u32 = 0x53AC;

// Info children
pub(crate) const ID_TIMESTAMP_SCALE: u32 = 0x2AD7B1;
pub(crate) const ID_DURATION: u32 = 0x4489;
pub(crate) const ID_TITLE: u32 = 0x7BA9;

// Cluster children
pub(crate) const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
pub(crate) const ID_SILENT_TRACKS: u32 = 0x5854;
pub(crate) const ID_CLUSTER_POSITION: u32 = 0xA7;
pub(crate) const ID_CLUSTER_PREV_SIZE: u32 = 0xAB;
pub(crate) const ID_SIMPLE_BLOCK: u32 = 0xA3;
pub(crate) const ID_BLOCK_GROUP: u32 = 0xA0;
pub(crate) const ID_BLOCK: u32 = 0xA1;
pub(crate) const ID_BLOCK_DURATION: u32 = 0x9B;
pub(crate) const ID_REFERENCE_BLOCK: u32 = 0xFB;
pub(crate) const ID_DISCARD_PADDING: u32 = 0x75A2;
pub(crate) const ID_BLOCK_ADDITIONS: u32 = 0x75A1;
pub(crate) const ID_BLOCK_MORE: u32 = 0xA6;
pub(crate) const ID_BLOCK_ADD_ID: u32 = 0xEE;
pub(crate) const ID_BLOCK_ADDITIONAL: u32 = 0xA5;

// Tracks children
pub(crate) const ID_TRACK_ENTRY: u32 = 0xAE;
pub(crate) const ID_TRACK_NUMBER: u32 = 0xD7;
pub(crate) const ID_TRACK_TYPE: u32 = 0x83;
pub(crate) const ID_FLAG_DEFAULT: u32 = 0x88;
pub(crate) const ID_FLAG_FORCED: u32 = 0x55AA;
pub(crate) const ID_FLAG_HEARING_IMPAIRED: u32 = 0x55AB;
pub(crate) const ID_FLAG_VISUAL_IMPAIRED: u32 = 0x55AC;
pub(crate) const ID_FLAG_ORIGINAL: u32 = 0x55AE;
pub(crate) const ID_FLAG_COMMENTARY: u32 = 0x55AF;
pub(crate) const ID_DEFAULT_DURATION: u32 = 0x23E383;
pub(crate) const ID_TRACK_TIMESTAMP_SCALE: u32 = 0x23314F;
pub(crate) const ID_TRACK_NAME: u32 = 0x536E;
pub(crate) const ID_LANGUAGE: u32 = 0x22B59C;
pub(crate) const ID_CODEC_ID: u32 = 0x86;
pub(crate) const ID_CODEC_PRIVATE: u32 = 0x63A2;
pub(crate) const ID_CODEC_DELAY: u32 = 0x56AA;
pub(crate) const ID_SEEK_PREROLL: u32 = 0x56BB;
pub(crate) const ID_BLOCK_ADDITION_MAPPING: u32 = 0x41E4;
pub(crate) const ID_BLOCK_ADD_ID_VALUE: u32 = 0x41F0;
pub(crate) const ID_BLOCK_ADD_ID_TYPE: u32 = 0x41E7;
pub(crate) const ID_BLOCK_ADD_ID_EXTRA_DATA: u32 = 0x41ED;

// Video children
pub(crate) const ID_VIDEO: u32 = 0xE0;
pub(crate) const ID_FLAG_INTERLACED: u32 = 0x9A;
pub(crate) const ID_FIELD_ORDER: u32 = 0x9D;
pub(crate) const ID_PIXEL_WIDTH: u32 = 0xB0;
pub(crate) const ID_PIXEL_HEIGHT: u32 = 0xBA;
pub(crate) const ID_PIXEL_CROP_BOTTOM: u32 = 0x54AA;
pub(crate) const ID_PIXEL_CROP_TOP: u32 = 0x54BB;
pub(crate) const ID_PIXEL_CROP_LEFT: u32 = 0x54CC;
pub(crate) const ID_PIXEL_CROP_RIGHT: u32 = 0x54DD;
pub(crate) const ID_DISPLAY_WIDTH: u32 = 0x54B0;
pub(crate) const ID_DISPLAY_HEIGHT: u32 = 0x54BA;
pub(crate) const ID_DISPLAY_UNIT: u32 = 0x54B2;
pub(crate) const ID_COLOUR: u32 = 0x55B0;
pub(crate) const ID_MATRIX_COEFFICIENTS: u32 = 0x55B1;
pub(crate) const ID_RANGE: u32 = 0x55B9;
pub(crate) const ID_TRANSFER_CHARACTERISTICS: u32 = 0x55BA;
pub(crate) const ID_PRIMARIES: u32 = 0x55BB;
pub(crate) const ID_MAX_CLL: u32 = 0x55BC;
pub(crate) const ID_MAX_FALL: u32 = 0x55BD;
pub(crate) const ID_MASTERING_METADATA: u32 = 0x55D0;
pub(crate) const ID_PRIMARY_R_X: u32 = 0x55D1;
pub(crate) const ID_PRIMARY_R_Y: u32 = 0x55D2;
pub(crate) const ID_PRIMARY_G_X: u32 = 0x55D3;
pub(crate) const ID_PRIMARY_G_Y: u32 = 0x55D4;
pub(crate) const ID_PRIMARY_B_X: u32 = 0x55D5;
pub(crate) const ID_PRIMARY_B_Y: u32 = 0x55D6;
pub(crate) const ID_WHITE_POINT_X: u32 = 0x55D7;
pub(crate) const ID_WHITE_POINT_Y: u32 = 0x55D8;
pub(crate) const ID_LUMINANCE_MAX: u32 = 0x55D9;
pub(crate) const ID_LUMINANCE_MIN: u32 = 0x55DA;
pub(crate) const ID_PROJECTION: u32 = 0x7670;
pub(crate) const ID_PROJECTION_POSE_ROLL: u32 = 0x7675;

// Audio children
pub(crate) const ID_AUDIO: u32 = 0xE1;
pub(crate) const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
pub(crate) const ID_OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78B5;
pub(crate) const ID_CHANNELS: u32 = 0x9F;
pub(crate) const ID_BIT_DEPTH: u32 = 0x6264;

// ContentEncodings children
pub(crate) const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
pub(crate) const ID_CONTENT_ENCODING: u32 = 0x6240;
pub(crate) const ID_CONTENT_ENCODING_ORDER: u32 = 0x5031;
pub(crate) const ID_CONTENT_ENCODING_SCOPE: u32 = 0x5032;
pub(crate) const ID_CONTENT_ENCODING_TYPE: u32 = 0x5033;
pub(crate) const ID_CONTENT_COMPRESSION: u32 = 0x5034;
pub(crate) const ID_CONTENT_COMP_ALGO: u32 = 0x4254;
pub(crate) const ID_CONTENT_COMP_SETTINGS: u32 = 0x4255;

// Cues children
pub(crate) const ID_CUE_POINT: u32 = 0xBB;
pub(crate) const ID_CUE_TIME: u32 = 0xB3;
pub(crate) const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
pub(crate) const ID_CUE_TRACK: u32 = 0xF7;
pub(crate) const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;
pub(crate) const ID_CUE_RELATIVE_POSITION: u32 = 0xF0;
pub(crate) const ID_CUE_DURATION: u32 = 0xB2;

// Attachments children
pub(crate) const ID_ATTACHED_FILE: u32 = 0x61A7;
pub(crate) const ID_FILE_NAME: u32 = 0x466E;
pub(crate) const ID_FILE_MEDIA_TYPE: u32 = 0x4660;
pub(crate) const ID_FILE_DATA: u32 = 0x465C;

// Chapters children
pub(crate) const ID_EDITION_ENTRY: u32 = 0x45B9;
pub(crate) const ID_CHAPTER_ATOM: u32 = 0xB6;
pub(crate) const ID_CHAPTER_UID: u32 = 0x73C4;
pub(crate) const ID_CHAPTER_TIME_START: u32 = 0x91;
pub(crate) const ID_CHAPTER_TIME_END: u32 = 0x92;
pub(crate) const ID_CHAPTER_DISPLAY: u32 = 0x80;
pub(crate) const ID_CHAP_STRING: u32 = 0x85;

/// Returns `true` if `id` is a level-1 Matroska element or a new `EBML` header
/// (terminates an unknown-size `Cluster`, MKV-B02).
#[inline]
pub(crate) fn is_level1_or_ebml(id: u32) -> bool {
    matches!(
        id,
        ID_CLUSTER
            | ID_CUES
            | ID_TAGS
            | ID_CHAPTERS
            | ID_ATTACHMENTS
            | ID_SEEK_HEAD
            | ID_INFO
            | ID_TRACKS
            | ID_EBML
            | ID_SEGMENT
    )
}

/// Decodes a 1–4 byte EBML Element ID (keeping the VINT_MARKER bit, RFC 8794 §5).
/// Returns `Ok((id, byte_len))` or `Err(())` if malformed or truncated.
pub(crate) fn read_element_id(buf: &[u8]) -> Result<(u32, usize), ()> {
    let first = *buf.first().ok_or(())?;
    if first == 0 {
        return Err(());
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || buf.len() < len {
        return Err(());
    }
    let mut id: u32 = 0;
    for &b in &buf[..len] {
        id = (id << 8) | u32::from(b);
    }
    // RFC 8794 §5: all VINT_DATA bits 1 is invalid; all-0 is invalid except historical Matroska 0x80 (ChapterDisplay).
    let data_bits = 7 * len;
    let data_mask = (1u32 << data_bits) - 1;
    let data = id & data_mask;
    if data == data_mask || (data == 0 && id != ID_CHAPTER_DISPLAY) {
        return Err(());
    }
    Ok((id, len))
}

/// Decodes a 1–8 byte EBML Element Data Size (RFC 8794 §6).
/// Returns `Ok((Some(size), len))` for a known size, or `Ok((None, len))` for unknown size
/// (all VINT_DATA bits set to 1).
pub(crate) fn read_vint_size(buf: &[u8]) -> Result<(Option<u64>, usize), ()> {
    let first = *buf.first().ok_or(())?;
    if first == 0 {
        return Err(());
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || buf.len() < len {
        return Err(());
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut val: u64 = u64::from(first & mask);
    for &b in &buf[1..len] {
        val = (val << 8) | u64::from(b);
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    if val == all_ones {
        Ok((None, len))
    } else {
        Ok((Some(val), len))
    }
}

/// Decodes an unsigned VINT (used for TrackNumber and EBML lacing first frame size).
pub(crate) fn read_vint_uint(buf: &[u8]) -> Result<(u64, usize), ()> {
    let first = *buf.first().ok_or(())?;
    if first == 0 {
        return Err(());
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || buf.len() < len {
        return Err(());
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut val: u64 = u64::from(first & mask);
    for &b in &buf[1..len] {
        val = (val << 8) | u64::from(b);
    }
    Ok((val, len))
}

/// Decodes a signed VINT delta (used for EBML lacing subsequent frame sizes, RFC 9559 §10.3).
pub(crate) fn read_vint_sint(buf: &[u8]) -> Result<(i64, usize), ()> {
    let (u, len) = read_vint_uint(buf)?;
    let bias = (1i64 << (7 * len - 1)) - 1;
    Ok((u as i64 - bias, len))
}

/// Parses a big-endian unsigned integer of 0..=8 bytes (RFC 8794 §7.2).
pub(crate) fn parse_uint(bytes: &[u8]) -> Result<u64, ()> {
    if bytes.len() > 8 {
        return Err(());
    }
    let mut val: u64 = 0;
    for &b in bytes {
        val = (val << 8) | u64::from(b);
    }
    Ok(val)
}

/// Parses a big-endian signed two's-complement integer of 0..=8 bytes (RFC 8794 §7.1).
pub(crate) fn parse_sint(bytes: &[u8]) -> Result<i64, ()> {
    if bytes.is_empty() {
        return Ok(0);
    }
    if bytes.len() > 8 {
        return Err(());
    }
    let mut val: i64 = if (bytes[0] & 0x80) != 0 { -1 } else { 0 };
    for &b in bytes {
        val = (val << 8) | i64::from(b);
    }
    Ok(val)
}

/// Parses an IEEE 754 big-endian float of 0, 4, or 8 bytes (RFC 8794 §7.3).
pub(crate) fn parse_float(bytes: &[u8]) -> Result<f64, ()> {
    match bytes.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))),
        8 => Ok(f64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => Err(()),
    }
}

/// Parses a UTF-8 / ASCII EBML string, trimming trailing NUL octets (RFC 8794 §7.4).
pub(crate) fn parse_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Cursor over a bounded in-memory EBML master element payload.
pub(crate) struct EbmlCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> EbmlCursor<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(crate) fn next_element(&mut self) -> Option<Result<(u32, &'a [u8]), ()>> {
        if self.pos >= self.data.len() {
            return None;
        }
        let rem = &self.data[self.pos..];
        let (id, id_len) = match read_element_id(rem) {
            Ok(v) => v,
            Err(()) => return Some(Err(())),
        };
        let (size_opt, sz_len) = match read_vint_size(&rem[id_len..]) {
            Ok(v) => v,
            Err(()) => return Some(Err(())),
        };
        let hdr_len = id_len + sz_len;
        let Some(size) = size_opt else {
            return Some(Err(()));
        };
        let Ok(size_usize) = usize::try_from(size) else {
            return Some(Err(()));
        };
        let payload_start = self.pos + hdr_len;
        let Some(payload_end) = payload_start.checked_add(size_usize) else {
            return Some(Err(()));
        };
        if payload_end > self.data.len() {
            return Some(Err(()));
        }
        self.pos = payload_end;
        Some(Ok((id, &self.data[payload_start..payload_end])))
    }
}

/// Element header read from a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ElementHeader {
    pub(crate) id: u32,
    /// `None` if the element has an unknown size (all VINT_DATA bits set to 1).
    pub(crate) size: Option<u64>,
    /// File offset of the start of the element header.
    pub(crate) header_offset: u64,
    /// File offset of the start of the element payload.
    pub(crate) data_offset: u64,
}

impl ElementHeader {
    #[inline]
    pub(crate) fn end_offset(&self) -> Option<u64> {
        self.size.and_then(|s| self.data_offset.checked_add(s))
    }
}

/// Buffered reader over a [`ByteSource`] that never reads backwards on non-seekable sources.
pub(crate) struct StreamReader<S> {
    source: S,
    pos: u64,
    eof: bool,
    buf: Vec<u8>,
    buf_offset: u64,
    buf_pos: usize,
    buf_len: usize,
    bytes_read_since_reset: u64,
    sequential_emitted: bool,
}

impl<S: ByteSource> StreamReader<S> {
    pub(crate) fn new(source: S) -> Self {
        Self {
            source,
            pos: 0,
            eof: false,
            buf: Vec::new(),
            buf_offset: 0,
            buf_pos: 0,
            buf_len: 0,
            bytes_read_since_reset: 0,
            sequential_emitted: false,
        }
    }

    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    pub(crate) fn size(&self) -> Option<u64> {
        self.source.size()
    }

    pub(super) fn head(&mut self, end: u64) -> crate::first_times::Head<'_, S> {
        crate::first_times::Head {
            source: &mut self.source,
            offset: self.buf_offset,
            bytes: &self.buf[..self.buf_len],
            end,
        }
    }
    pub(crate) fn seekable(&self) -> bool {
        self.source.seekable()
    }

    pub(crate) fn hint(&mut self, h: TransportHint) {
        self.source.hint(h);
    }

    /// Whether the next `len` bytes are there without waiting, as far as the source can tell.
    pub(crate) fn ready(&self, len: u64) -> bool {
        let buffered = self.buf_offset + self.buf_len as u64;
        let from = self.pos.max(buffered);
        let end = self.pos.saturating_add(len);
        let end = self.size().map_or(end, |size| end.min(size));
        from >= end || self.source.resident(from, end - from)
    }

    /// Asks for the part of a range that is in the file.
    pub(crate) fn announce(&mut self, range: Range<u64>) {
        let end = self.size().map_or(range.end, |size| range.end.min(size));
        if range.start < end {
            self.source.hint(TransportHint::WillRead {
                offset: range.start,
                len: end - range.start,
                priority: HintPriority::Now,
            });
        }
    }

    /// Asks for the part of the next `len` bytes that the buffer does not have.
    pub(crate) fn announce_next(&mut self, len: u64) {
        let buffered = self.buf_offset + self.buf_len as u64;
        self.announce(self.pos.max(buffered)..self.pos.saturating_add(len));
    }

    pub(crate) fn emit_sequential_now(&mut self) {
        if !self.sequential_emitted {
            self.sequential_emitted = true;
            self.source.hint(TransportHint::Sequential);
        }
    }

    pub(crate) fn reset_sequential_counter(&mut self) {
        self.bytes_read_since_reset = 0;
        self.sequential_emitted = false;
    }

    /// Seeks the reader to `offset`. Caller must ensure `seekable()` is true if `offset < self.pos`.
    pub(crate) fn seek_to(&mut self, offset: u64) {
        if offset >= self.buf_offset && offset <= self.buf_offset + self.buf_len as u64 {
            self.buf_pos = (offset - self.buf_offset) as usize;
            self.pos = offset;
            self.eof = false;
        } else {
            self.buf_offset = offset;
            self.buf_pos = 0;
            self.buf_len = 0;
            self.pos = offset;
            self.eof = false;
        }
    }

    /// Goes elsewhere for a moment. `go_back` returns to this place with all that was read ahead.
    pub(super) fn go_aside(&mut self, offset: u64) -> StreamReader<()> {
        StreamReader {
            source: (),
            pos: std::mem::replace(&mut self.pos, offset),
            eof: std::mem::take(&mut self.eof),
            buf: std::mem::take(&mut self.buf),
            buf_offset: std::mem::replace(&mut self.buf_offset, offset),
            buf_pos: std::mem::take(&mut self.buf_pos),
            buf_len: std::mem::take(&mut self.buf_len),
            bytes_read_since_reset: self.bytes_read_since_reset,
            // What is read there says nothing about the film.
            sequential_emitted: std::mem::replace(&mut self.sequential_emitted, true),
        }
    }

    pub(super) fn go_back(&mut self, film: StreamReader<()>) {
        self.pos = film.pos;
        self.eof = film.eof;
        self.buf = film.buf;
        self.buf_offset = film.buf_offset;
        self.buf_pos = film.buf_pos;
        self.buf_len = film.buf_len;
        self.bytes_read_since_reset = film.bytes_read_since_reset;
        self.sequential_emitted = film.sequential_emitted;
    }

    /// Ensures at least `min_bytes` are available in the internal buffer (or EOF is reached).
    pub(crate) fn fill_buf(&mut self, min_bytes: usize) -> Result<usize, IoError> {
        let avail = self.buf_len.saturating_sub(self.buf_pos);
        if avail >= min_bytes || self.eof {
            return Ok(avail);
        }

        // Compact remaining unread bytes to the front.
        if self.buf_pos > 0 {
            self.buf.copy_within(self.buf_pos..self.buf_len, 0);
            self.buf_len = avail;
            self.buf_offset = self.pos;
            self.buf_pos = 0;
        }

        let target_len = READ_BUF_SIZE.max(min_bytes);
        if self.buf.len() < target_len {
            self.buf.resize(target_len, 0);
        }

        while self.buf_len < min_bytes {
            if self.source.aborted() {
                return Err(IoError::Aborted);
            }
            let read_off = self.buf_offset + self.buf_len as u64;
            let n = self
                .source
                .read_at(read_off, &mut self.buf[self.buf_len..target_len])?;
            if n == 0 {
                self.eof = true;
                break;
            }
            self.buf_len += n;
            self.account_read(n);
        }
        Ok(self.buf_len)
    }

    pub(super) fn aborted(&self) -> bool {
        self.source.aborted()
    }

    /// Where the bytes in the buffer end.
    pub(super) fn buffered_to(&self) -> u64 {
        self.buf_offset + self.buf_len as u64
    }

    /// Adds the bytes that come next to the buffer without moving on. `false` at the end of the film.
    pub(super) fn read_ahead(&mut self) -> Result<bool, IoError> {
        if self.eof {
            return Ok(false);
        }
        if self.source.aborted() {
            return Err(IoError::Aborted);
        }
        let end = self.buf_len + READ_BUF_SIZE;
        if self.buf.len() < end {
            self.buf.resize(end, 0);
        }
        let next = self.buffered_to();
        let n = (self.source).read_at(next, &mut self.buf[self.buf_len..end])?;
        self.buf_len += n;
        self.eof = n == 0;
        self.account_read(n);
        Ok(n > 0)
    }

    fn account_read(&mut self, n: usize) {
        self.bytes_read_since_reset = self.bytes_read_since_reset.saturating_add(n as u64);
        if !self.sequential_emitted && self.bytes_read_since_reset >= SEQUENTIAL_THRESHOLD_BYTES {
            self.sequential_emitted = true;
            self.source.hint(TransportHint::Sequential);
        }
    }

    /// Drain read-ahead first so a forward-only source never sees an overlapping read.
    pub(crate) fn read_packet_bytes(&mut self, mut out: &mut [u8]) -> Result<bool, IoError> {
        let take = out.len().min(self.buf_len - self.buf_pos);
        out[..take].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + take]);
        self.consume(take);
        out = &mut out[take..];
        while !out.is_empty() {
            if self.eof {
                return Ok(false);
            }
            if self.source.aborted() {
                return Err(IoError::Aborted);
            }
            let n = self.source.read_at(self.pos, out)?;
            if n == 0 {
                self.eof = true;
                return Ok(false);
            }
            self.pos += n as u64;
            self.buf_offset = self.pos;
            self.buf_len = 0;
            self.buf_pos = 0;
            self.account_read(n);
            out = &mut out[n..];
        }
        Ok(true)
    }

    /// Unlike a seek, consuming ignored group children must detect truncated input.
    pub(crate) fn discard_exact(&mut self, mut len: usize) -> Result<bool, IoError> {
        while len > 0 {
            let n = self.fill_buf(1)?.min(len);
            if n == 0 {
                return Ok(false);
            }
            self.consume(n);
            len -= n;
        }
        Ok(true)
    }

    /// Peeks up to `n` bytes at the current position without consuming them.
    pub(crate) fn peek(&mut self, n: usize) -> Result<&[u8], IoError> {
        let avail = self.fill_buf(n)?;
        let take = avail.min(n);
        Ok(&self.buf[self.buf_pos..self.buf_pos + take])
    }

    /// The next `n` bytes, if all of them are in the buffer.
    pub(crate) fn buffered(&self, n: usize) -> Option<&[u8]> {
        self.buf[self.buf_pos..self.buf_len].get(..n)
    }

    /// Consumes `n` bytes already in the buffer.
    pub(crate) fn consume(&mut self, n: usize) {
        let avail = self.buf_len.saturating_sub(self.buf_pos);
        let take = n.min(avail);
        self.buf_pos += take;
        self.pos += take as u64;
    }

    /// Reads exactly `out.len()` bytes. Returns `Ok(true)` if all bytes were read,
    /// `Ok(false)` on EOF before all bytes could be read.
    pub(crate) fn read_exact(&mut self, out: &mut [u8]) -> Result<bool, IoError> {
        let mut written = 0;
        while written < out.len() {
            let avail = self.buf_len.saturating_sub(self.buf_pos);
            if avail > 0 {
                let take = avail.min(out.len() - written);
                out[written..written + take]
                    .copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + take]);
                self.buf_pos += take;
                self.pos += take as u64;
                written += take;
            } else {
                if self.eof {
                    return Ok(false);
                }
                let need = (out.len() - written).min(READ_BUF_SIZE);
                if self.fill_buf(need)? == 0 {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Appends exactly `len` bytes to `out`. Caller must have reserved room fallibly first.
    /// Returns `Ok(true)` if all bytes were read, `Ok(false)` on EOF before `len` bytes could be read.
    pub(crate) fn read_exact_append(
        &mut self,
        out: &mut Vec<u8>,
        len: usize,
    ) -> Result<bool, IoError> {
        let mut remaining = len;
        while remaining > 0 {
            let avail = self.buf_len.saturating_sub(self.buf_pos);
            if avail > 0 {
                let take = avail.min(remaining);
                out.extend_from_slice(&self.buf[self.buf_pos..self.buf_pos + take]);
                self.buf_pos += take;
                self.pos += take as u64;
                remaining -= take;
            } else {
                if self.eof {
                    return Ok(false);
                }
                let need = remaining.min(READ_BUF_SIZE);
                if self.fill_buf(need)? == 0 {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Skips `count` bytes forward without reading backwards.
    pub(crate) fn skip(&mut self, count: u64) -> Result<(), IoError> {
        if count == 0 {
            return Ok(());
        }
        let target = self.pos.saturating_add(count);
        if self.source.seekable() {
            self.seek_to(target);
            return Ok(());
        }
        let mut remaining = count;
        while remaining > 0 {
            let avail = self.buf_len.saturating_sub(self.buf_pos);
            if avail > 0 {
                let take = (avail as u64).min(remaining) as usize;
                self.buf_pos += take;
                self.pos += take as u64;
                remaining -= take as u64;
            } else {
                if self.eof {
                    return Ok(());
                }
                let need = remaining.min(READ_BUF_SIZE as u64) as usize;
                if self.fill_buf(need)? == 0 {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    // A SimpleBlock header fits in 23 bytes. Only copy the payload on interruption.
    pub(super) fn read_payload(
        &mut self,
        out: &mut [u8],
        retry: Option<u64>,
    ) -> Result<bool, IoError> {
        let Some(start) = retry else {
            return self.read_packet_bytes(out);
        };
        let payload = self.pos;
        let n = (payload - start) as usize;
        let mut header = [0; 23];
        header[..n].copy_from_slice(&self.buf[self.buf_pos - n..self.buf_pos]);
        let result = self.read_packet_bytes(out);
        if matches!(result, Err(IoError::Interrupted)) {
            let read = (self.pos - payload) as usize;
            self.buf.clear();
            self.buf.extend_from_slice(&header[..n]);
            self.buf.extend_from_slice(&out[..read]);
            self.buf_offset = start;
            self.pos = start;
            self.buf_pos = 0;
            self.buf_len = self.buf.len();
        }
        result
    }

    pub(super) fn prepare_element(
        &mut self,
        limit: u64,
        direct: impl FnOnce(u32) -> bool,
    ) -> Result<(), IoError> {
        let header = self.peek(23)?;
        if let Ok((id, n)) = read_element_id(header)
            && matches!(id, ID_SIMPLE_BLOCK | ID_BLOCK_GROUP | ID_CLUSTER_TIMESTAMP)
            && let Ok((Some(size), m)) = read_vint_size(&header[n..])
            && size <= limit
            && let Ok(len) = usize::try_from(size.saturating_add((n + m) as u64))
        {
            // Keep the header contiguous for direct reads. Groups, laces and
            // encoded blocks need the complete element to replay their metadata.
            if id == ID_SIMPLE_BLOCK
                && let Ok((id, k)) = read_vint_uint(&header[n + m..])
                && let Ok(track) = u32::try_from(id)
                && direct(track)
                && header
                    .get(n + m + k + 2)
                    .is_some_and(|flags| flags & 6 == 0)
            {
                return Ok(());
            }
            self.fill_buf(len)?;
        }
        Ok(())
    }

    /// Reads an EBML element header (ID + size) at the current position.
    /// Returns `Ok(None)` on clean EOF at the element boundary, `Ok(Some(Ok(hdr)))` on success,
    /// or `Ok(Some(Err(())))` on malformed/truncated header.
    pub(crate) fn read_element_header(
        &mut self,
    ) -> Result<Option<Result<ElementHeader, ()>>, IoError> {
        let header_offset = self.pos;
        let peeked = self.peek(12)?;
        if peeked.is_empty() {
            return Ok(None);
        }
        let Ok((id, id_len)) = read_element_id(peeked) else {
            return Ok(Some(Err(())));
        };
        let Ok((size, sz_len)) = read_vint_size(&peeked[id_len..]) else {
            return Ok(Some(Err(())));
        };
        let hdr_len = id_len + sz_len;
        self.consume(hdr_len);
        Ok(Some(Ok(ElementHeader {
            id,
            size,
            header_offset,
            data_offset: header_offset + hdr_len as u64,
        })))
    }

    /// Reads a range directly at `offset` (for `read_attachment` on seekable sources).
    pub(crate) fn read_range_direct(
        &mut self,
        offset: u64,
        out: &mut [u8],
    ) -> Result<bool, IoError> {
        self.source.hint(TransportHint::WillRead {
            offset,
            len: out.len() as u64,
            priority: HintPriority::Now,
        });
        let mut done = 0usize;
        while done < out.len() {
            if self.source.aborted() {
                return Err(IoError::Aborted);
            }
            let n = self
                .source
                .read_at(offset + done as u64, &mut out[done..])?;
            if n == 0 {
                return Ok(false);
            }
            done += n;
        }
        Ok(true)
    }

    /// Scans forward up to `max_scan` bytes for the 4-byte `Cluster` ID (`1F 43 B6 75`).
    /// Positions the reader at the found `Cluster` ID and returns `Ok(Some(offset))`,
    /// or `Ok(None)` if not found before EOF or `max_scan` or `limit_end`.
    pub(crate) fn scan_for_cluster_id(
        &mut self,
        max_scan: u64,
        limit_end: Option<u64>,
    ) -> Result<Option<u64>, IoError> {
        const CLUSTER_BYTES: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
        let start = self.pos;
        let end_cap = start.saturating_add(max_scan);
        let hard_end = match limit_end {
            Some(lim) => end_cap.min(lim),
            None => end_cap,
        };

        while self.pos < hard_end {
            let avail = self.fill_buf(4)?;
            if avail < 4 {
                return Ok(None);
            }
            let slice = &self.buf[self.buf_pos..self.buf_len];
            let max_here = (hard_end - self.pos).min(slice.len() as u64) as usize;
            if max_here < 4 {
                return Ok(None);
            }
            let search = &slice[..max_here];
            // Skip chunks without the first ID byte using slice's bulk byte
            // search. Include three trailing bytes for cross-chunk matches.
            if let Some(rel) = search.chunks(32).enumerate().find_map(|(i, chunk)| {
                if !chunk.contains(&CLUSTER_BYTES[0]) {
                    return None;
                }
                let start = i * 32;
                search[start..search.len().min(start + 35)]
                    .windows(4)
                    .position(|w| w == CLUSTER_BYTES)
                    .map(|n| start + n)
            }) {
                self.consume(rel);
                return Ok(Some(self.pos));
            }
            // Keep last 3 bytes in case the 4-byte ID straddles the buffer boundary.
            let advance = max_here.saturating_sub(3).max(1);
            self.consume(advance);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ChunkedSource {
        data: Vec<u8>,
        max_chunk: usize,
        seekable: bool,
        interrupt_on_call: Option<usize>,
        calls: usize,
    }

    impl ChunkedSource {
        fn new(data: Vec<u8>, max_chunk: usize) -> Self {
            Self {
                data,
                max_chunk,
                seekable: true,
                interrupt_on_call: None,
                calls: 0,
            }
        }
    }

    impl ByteSource for ChunkedSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.calls += 1;
            if self.interrupt_on_call == Some(self.calls) {
                // Poison the caller's buffer on error to ensure stale bytes are never exposed.
                buf.fill(0xAA);
                return Err(IoError::Interrupted);
            }
            let off = offset as usize;
            if off >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - off).min(buf.len()).min(self.max_chunk);
            buf[..n].copy_from_slice(&self.data[off..off + n]);
            Ok(n)
        }

        fn size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }

        fn seekable(&self) -> bool {
            self.seekable
        }
    }

    fn pattern_bytes(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8)
            .collect()
    }

    #[test]
    fn sequential_at_two_mib() {
        let mut reader = StreamReader::new(ChunkedSource::new(vec![0; 2], 1));
        reader.bytes_read_since_reset = 2 * 1024 * 1024 - 2;
        reader.peek(1).unwrap();
        assert!(!reader.sequential_emitted);
        reader.peek(2).unwrap();
        assert!(reader.sequential_emitted);
    }

    #[test]
    fn direct_reads_count_only_new_bytes_and_resume_after_interruption() {
        let data = pattern_bytes(16);
        let mut source = ChunkedSource::new(data.clone(), 4);
        source.interrupt_on_call = Some(3);
        let mut reader = StreamReader::new(source);
        reader.bytes_read_since_reset = SEQUENTIAL_THRESHOLD_BYTES - 9;
        assert_eq!(reader.peek(2).unwrap(), &data[..2]);
        reader.consume(2);
        let mut out = [0; 10];
        assert!(matches!(
            reader.read_packet_bytes(&mut out),
            Err(IoError::Interrupted)
        ));
        assert_eq!(reader.pos(), 8);
        assert_eq!(
            reader.bytes_read_since_reset,
            SEQUENTIAL_THRESHOLD_BYTES - 1
        );
        assert!(!reader.sequential_emitted);
        assert!(reader.read_packet_bytes(&mut out[6..]).unwrap());
        assert_eq!(out, data[2..12]);
        assert!(reader.sequential_emitted);
        assert_eq!(reader.peek(4).unwrap(), &data[12..]);
    }

    #[test]
    fn stream_reader_operations_across_chunk_sizes() {
        let mut data = pattern_bytes(300);
        // Embed a Cluster ID at offset 200.
        data[200..204].copy_from_slice(&[0x1F, 0x43, 0xB6, 0x75]);

        for max_chunk in [1usize, 7, 65_536] {
            // peek + consume + read_exact + skip + read_exact_append
            let mut r = StreamReader::new(ChunkedSource::new(data.clone(), max_chunk));

            assert_eq!(r.peek(10).unwrap(), &data[0..10]);
            r.consume(4);
            assert_eq!(r.pos(), 4);

            let mut exact = [0u8; 25];
            assert!(r.read_exact(&mut exact).unwrap());
            assert_eq!(&exact[..], &data[4..29]);

            r.skip(21).unwrap();
            assert_eq!(r.pos(), 50);

            let mut appended = Vec::new();
            appended.try_reserve_exact(40).unwrap();
            assert!(r.read_exact_append(&mut appended, 40).unwrap());
            assert_eq!(&appended[..], &data[50..90]);

            // scan_for_cluster_id from offset 90 should find offset 200.
            assert_eq!(r.scan_for_cluster_id(200, None).unwrap(), Some(200));
            assert_eq!(r.pos(), 200);
            assert_eq!(r.peek(4).unwrap(), &[0x1F, 0x43, 0xB6, 0x75]);

            // Non-seekable skip
            let mut ns_src = ChunkedSource::new(data.clone(), max_chunk);
            ns_src.seekable = false;
            let mut r_ns = StreamReader::new(ns_src);
            r_ns.skip(100).unwrap();
            assert_eq!(r_ns.pos(), 100);
            let mut out = Vec::new();
            out.try_reserve_exact(50).unwrap();
            assert!(r_ns.read_exact_append(&mut out, 50).unwrap());
            assert_eq!(&out[..], &data[100..150]);
        }
    }

    #[test]
    fn stream_reader_no_stale_bytes_on_short_interrupt_eof_and_backward_seek() {
        let mut data = Vec::with_capacity(256);
        data.extend(std::iter::repeat_n(0x11u8, 64));
        data.extend(std::iter::repeat_n(0x22u8, 64));
        data.extend(std::iter::repeat_n(0x33u8, 32));

        for max_chunk in [1usize, 7, 65_536] {
            let mut src = ChunkedSource::new(data.clone(), max_chunk);
            src.interrupt_on_call = Some(1);
            let mut r = StreamReader::new(src);

            // Fill buffer with second half (0x22 / 0x33) first.
            r.seek_to(64);
            let mut out = Vec::new();
            match r.read_exact_append(&mut out, 64) {
                Err(IoError::Interrupted) => {
                    let rem = 64 - out.len();
                    assert!(r.read_exact_append(&mut out, rem).unwrap());
                }
                other => panic!("expected Interrupted on first read, got {other:?}"),
            }
            assert_eq!(out, vec![0x22u8; 64]);

            // Read up to and past EOF: must not return stale bytes.
            let peeked = r.peek(64).unwrap();
            assert_eq!(peeked, &vec![0x33u8; 32][..]);
            r.consume(32);
            assert!(r.peek(8).unwrap().is_empty());

            let mut eof_buf = Vec::new();
            assert!(!r.read_exact_append(&mut eof_buf, 1).unwrap());
            assert!(eof_buf.is_empty());

            // Backward seek outside the buffered window: must not expose old 0x22/0x33 bytes.
            r.seek_to(0);
            let mut first = [0u8; 64];
            assert!(r.read_exact(&mut first).unwrap());
            assert_eq!(first, [0x11u8; 64]);

            // scan_for_cluster_id after backward seek must not match stale bytes past buf_len.
            let mut cluster_data = vec![0x55u8; 16];
            cluster_data.extend_from_slice(&[0x1F, 0x43, 0xB6, 0x75]);
            let mut r2 = StreamReader::new(ChunkedSource::new(cluster_data, max_chunk));
            assert_eq!(r2.scan_for_cluster_id(32, None).unwrap(), Some(16));
            // Seek back to 0, then limit_end before 16: should not find it.
            r2.seek_to(0);
            assert_eq!(r2.scan_for_cluster_id(32, Some(16)).unwrap(), None);
        }
    }

    #[test]
    fn stream_reader_request_larger_than_read_buf_size() {
        let len = READ_BUF_SIZE + 12_345;
        let data = pattern_bytes(len);

        for max_chunk in [7usize, 65_536] {
            let mut r = StreamReader::new(ChunkedSource::new(data.clone(), max_chunk));
            let peek_len = READ_BUF_SIZE + 100;
            assert_eq!(r.peek(peek_len).unwrap(), &data[..peek_len]);

            let mut out = Vec::new();
            out.try_reserve_exact(len).unwrap();
            assert!(r.read_exact_append(&mut out, len).unwrap());
            assert_eq!(out, data);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves that `read_element_id` never panics for any byte slice of length `0..=9`,
    /// and on `Ok((id, len))` returns `1 <= len <= 4`, `len <= slice.len()`, and `id != 0`.
    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_read_element_id() {
        let buf: [u8; 9] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= buf.len());
        let slice = &buf[..n];

        if let Ok((id, len)) = read_element_id(slice) {
            assert!((1..=4).contains(&len));
            assert!(len <= slice.len());
            assert!(id != 0);
        }
    }

    /// Proves that `read_vint_size`, `read_vint_uint`, and `read_vint_sint` never panic for
    /// any byte slice of length `0..=9`; on `Ok`, `1 <= len <= 8` and `len <= slice.len()`;
    /// and `read_vint_size` returns `Ok((None, len))` if and only if all `7 * len` data bits
    /// are 1 (the EBML unknown-size encoding).
    #[kani::proof]
    #[kani::unwind(10)]
    fn kani_read_vint_size_uint_sint() {
        let buf: [u8; 9] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= buf.len());
        let slice = &buf[..n];

        if let Ok((opt_size, len)) = read_vint_size(slice) {
            assert!((1..=8).contains(&len));
            assert!(len <= slice.len());
            let (u, ulen) = read_vint_uint(slice).unwrap();
            assert_eq!(len, ulen);
            let all_ones = (1u64 << (7 * len)) - 1;
            assert_eq!(opt_size.is_none(), u == all_ones);
            if let Some(sz) = opt_size {
                assert_eq!(sz, u);
            }
        }

        if let Ok((val, len)) = read_vint_uint(slice) {
            assert!((1..=8).contains(&len));
            assert!(len <= slice.len());
            assert!(val < (1u64 << (7 * len)));
        }

        if let Ok((_val, len)) = read_vint_sint(slice) {
            assert!((1..=8).contains(&len));
            assert!(len <= slice.len());
        }
    }
}
