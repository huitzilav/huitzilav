// SPDX-License-Identifier: MPL-2.0
//! ISOBMFF (MP4 and fragmented MP4) demuxer with sample table support and seeking.

mod beside;
pub mod boxes;
mod first;
mod first_fragments;
mod fragment_seek;
mod moov_walk;
mod packed_runs;
mod paged_index;
#[cfg(test)]
mod paged_tests;
mod playback_index;
mod scout;
mod start_hint;
mod track_choice;

#[allow(unexpected_cfgs)]
fn tiny_index() -> bool {
    #[cfg(test)]
    {
        paged_tests::TINY.get()
    }
    #[cfg(not(test))]
    {
        cfg!(fuzzing)
    }
}

/// Whether a small `moov` is read in parts too. Tests choose. Fuzz builds let the parity of the
/// source size decide, so the fuzzer reaches both this path and the complete read.
#[allow(unexpected_cfgs)]
fn pages_small_movies(source: &impl ByteSource) -> bool {
    tiny_index() && (!cfg!(fuzzing) || source.size().is_none_or(|n| n % 2 == 0))
}
mod runs;
mod seek_index;
pub mod stbl;

use std::collections::{HashMap, VecDeque};
use std::fmt;

use huitzil_core::{
    AllocError, Allocator, ByteSource, Diagnostic, HintPriority, IoError, Limits, Packet, Track,
    TrackKind, TransportHint,
};

use self::boxes::{
    BoxHeader, MoofData, SidxBox, TfraBox, Trex, parse_mfra, parse_mfro_tail, parse_moof,
    parse_sidx,
};
use self::packed_runs::List;
use self::stbl::{Compact, Index as SampleTable, IndexCursor as StblCursor};

/// Bounded index window shared by open and seek.
const MFRA_TAIL_BYTES: u64 = 64 * 1024;

const OPEN_PROBE_SIZE: usize = 64 * 1024;

/// Progress threshold between periodic `WillRead(Soon)` hints (1 MiB, rule `MP4-D26`).
const WILL_READ_PROGRESS_BYTES: u64 = 1024 * 1024;

/// Maximum lookahead window for a `WillRead` hint (4 MiB, rule `MP4-D26`).
const WILL_READ_LOOKAHEAD_BYTES: u64 = 4 * 1024 * 1024;

/// Bytes read without a seek before emitting `Sequential` on a seekable source (2 MiB, rule `MP4-D27`).
const SEQUENTIAL_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;

/// Backwards-compatible alias for [`Mp4Demuxer`].
pub type FragmentedMp4Demuxer<S, A> = Mp4Demuxer<S, A>;

pub use crate::{SeekOutcome, Timeline};

/// Errors returned by [`Mp4Demuxer`].
#[derive(Debug)]
pub enum Error {
    Io(IoError),
    Alloc(AllocError),
    /// The stream ended before a `moov` box was found.
    MissingMoov,
    /// A required header box (`moov`) was malformed or exceeded configured limits.
    InvalidHeader(String),
    /// A configured resource limit was exceeded.
    LimitExceeded {
        what: &'static str,
        limit: u64,
        actual: u64,
    },
    /// The resumed stream is not a continuation of the original stream.
    NotContinuation,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Alloc(e) => write!(f, "allocation error: {e}"),
            Self::MissingMoov => write!(f, "stream ended without a moov box"),
            Self::InvalidHeader(msg) => write!(f, "invalid header: {msg}"),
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

/// Reader over a [`ByteSource`] with a small read-ahead buffer for `open()` probing.
///
/// On non-seekable sources, guarantees that `source.read_at(offset, ...)` is never called
/// with an `offset` smaller than the end of what has already been read from `source`.
struct StreamReader<S> {
    source: S,
    pos: u64,
    eof: bool,
    /// Optional buffered bytes from a prior probe read, starting at `buf_offset`.
    buf: Vec<u8>,
    buf_offset: u64,
    buf_pos: usize,
    resync_remaining: Option<u64>,
    scan_refill: usize,
    // MP4-D41. Replacing the reader also discards any pending retry.
    retry_box: Option<(u64, BoxHeader)>,
    retry_sample: Option<PlannedSample>,
    discard_gap: bool,
}

impl<S: ByteSource> StreamReader<S> {
    fn new(source: S) -> Self {
        Self {
            source,
            pos: 0,
            eof: false,
            buf: Vec::new(),
            buf_offset: 0,
            buf_pos: 0,
            resync_remaining: None,
            scan_refill: 65536,
            retry_box: None,
            retry_sample: None,
            discard_gap: false,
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

    fn buf_end_offset(&self) -> u64 {
        if self.buf_pos < self.buf.len() {
            self.buf_offset.saturating_add(self.buf.len() as u64)
        } else {
            self.pos
        }
    }

    fn emit_hint(&mut self, hint: TransportHint) {
        let size = self.source.size();
        let clamped = match hint {
            TransportHint::WillRead {
                offset,
                len,
                priority,
            } => {
                let Some(len) = clamp_hint_range(offset, len, size) else {
                    return;
                };
                TransportHint::WillRead {
                    offset,
                    len,
                    priority,
                }
            }
            TransportHint::Landing { offset, len } => {
                let Some(len) = clamp_hint_range(offset, len, size) else {
                    return;
                };
                TransportHint::Landing { offset, len }
            }
            TransportHint::Keep { offset, len } => {
                let Some(len) = clamp_hint_range(offset, len, size) else {
                    return;
                };
                TransportHint::Keep { offset, len }
            }
            TransportHint::IndexAt { offset, len } => {
                let Some(len) = clamp_hint_range(offset, len, size) else {
                    return;
                };
                TransportHint::IndexAt { offset, len }
            }
            TransportHint::SeekTarget { offset, len } => {
                let Some(len) = clamp_hint_range(offset, len, size) else {
                    return;
                };
                TransportHint::SeekTarget { offset, len }
            }
            TransportHint::Sequential => TransportHint::Sequential,
        };
        self.source.hint(clamped);
    }

    /// Repositions the cursor on a seekable source, discarding any buffered read-ahead.
    fn seek_to(&mut self, offset: u64) {
        debug_assert!(self.source.seekable());
        self.buf.clear();
        self.buf_pos = 0;
        self.resync_remaining = None;
        self.buf_offset = offset;
        self.pos = offset;
        self.eof = false;
    }

    /// Seeds the read-ahead buffer with bytes already read from `source`.
    fn set_buffer(&mut self, data: Vec<u8>, base_offset: u64, cursor_in_buf: usize) {
        self.pos = base_offset.saturating_add(cursor_in_buf as u64);
        self.buf = data;
        self.buf_offset = base_offset;
        self.buf_pos = cursor_in_buf;
        self.eof = false;
    }

    fn check_aborted(&self) -> Result<(), Error> {
        if self.source.aborted() {
            return Err(Error::Io(IoError::Aborted));
        }
        Ok(())
    }

    /// Reads exactly `buf.len()` bytes at an arbitrary `offset` on a seekable source,
    /// without moving the top-level box cursor `self.pos`.
    fn read_exact_at_seekable(&mut self, offset: u64, buf: &mut [u8]) -> Result<bool, Error> {
        self.check_aborted()?;
        let mut filled = 0;
        while filled < buf.len() {
            let n = self
                .source
                .read_at(offset.saturating_add(filled as u64), &mut buf[filled..])?;
            if n == 0 {
                return Ok(false);
            }
            filled += n;
        }
        Ok(true)
    }

    // MP4-D10: retain candidate bytes until validation completes, even on interruption.
    fn append_scan_bytes(&mut self, len: usize) -> Result<(), Error> {
        self.check_aborted()?;
        // Bound zero filling on short reads, doubling back up after a temporary shortfall.
        let len = len.min(self.scan_refill);
        let old = self.buf.len();
        self.buf
            .try_reserve(len)
            .map_err(|_| AllocError::OutOfMemory { requested: len })?;
        self.buf.resize(old + len, 0);
        let result = self.source.read_at(
            self.buf_offset.saturating_add(old as u64),
            &mut self.buf[old..],
        );
        self.buf
            .truncate(old + result.as_ref().copied().unwrap_or(0));
        let n = result?;
        if n > 0 && (n < len || len == self.scan_refill) {
            self.scan_refill = n.saturating_mul(2).min(65536);
        }
        self.eof = n == 0;
        Ok(())
    }

    // Keep the last seven bytes across refills. Only header search bytes count
    // against the budget, never the payload of a rejected candidate.
    fn scan_moof(&mut self, limits: &Limits) -> Result<Option<(u64, MoofData)>, Error> {
        let mut left = *self.resync_remaining.get_or_insert(limits.max_resync_scan);
        loop {
            self.check_aborted()?;
            self.resync_remaining = Some(left);
            let available = self.buf.len() - self.buf_pos;
            if available < 8 && !self.eof && (available as u64) < left {
                self.buf.drain(..self.buf_pos);
                self.buf_pos = 0;
                self.buf_offset = self.pos;
                self.append_scan_bytes((left - available as u64).min(65536) as usize)?;
                continue;
            }
            let n = left.min(available as u64) as usize;
            if n < 8 {
                self.skip_forward(n as u64)?;
                self.resync_remaining = None;
                return Ok(None);
            }
            let bytes = &self.buf[self.buf_pos..self.buf_pos + n];
            let candidate = bytes.windows(8).enumerate().find_map(|(i, h)| {
                if &h[4..] != b"moof" {
                    return None;
                }
                let size = u32::from_be_bytes(h[..4].try_into().unwrap()) as usize;
                (size >= 24 && (size - 8) as u64 <= limits.max_box_size).then_some((i, size))
            });
            let skip = candidate.map_or(n - 7, |(i, _)| i);
            self.buf_pos += skip;
            self.pos += skip as u64;
            left -= skip as u64;
            self.resync_remaining = Some(left);
            let Some((_, size)) = candidate else { continue };
            while self.buf.len() - self.buf_pos < size && !self.eof {
                self.append_scan_bytes((size - (self.buf.len() - self.buf_pos)).min(65536))?;
            }
            if self.buf.len() - self.buf_pos < size {
                self.skip_forward((self.buf.len() - self.buf_pos) as u64)?;
                self.resync_remaining = None;
                return Ok(None);
            }
            let offset = self.pos;
            let parsed = parse_moof(&self.buf[self.buf_pos + 8..self.buf_pos + size], limits);
            self.buf_pos += size;
            self.pos += size as u64;
            left -= 8;
            self.resync_remaining = Some(left);
            if let Ok(moof) = parsed {
                return Ok(Some((offset, moof)));
            }
        }
    }

    /// Reads up to `buf.len()` bytes at `self.pos`, advancing `self.pos`.
    fn read_some(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        self.check_aborted()?;
        if out.is_empty() {
            return Ok(0);
        }
        if self.resync_remaining.is_some() && self.buf_pos == self.buf.len() && !self.eof {
            self.append_scan_bytes(out.len())?;
        }
        if self.buf_pos < self.buf.len() {
            let avail = self.buf.len() - self.buf_pos;
            let n = avail.min(out.len());
            out[..n].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + n]);
            self.buf_pos += n;
            self.pos = self.pos.saturating_add(n as u64);
            if self.buf_pos >= self.buf.len() && self.resync_remaining.is_none() {
                self.buf.clear();
                self.buf_pos = 0;
            }
            return Ok(n);
        }
        if self.eof {
            return Ok(0);
        }
        let n = self.source.read_at(self.pos, out)?;
        if n == 0 {
            self.eof = true;
        } else {
            self.pos = self.pos.saturating_add(n as u64);
        }
        Ok(n)
    }

    // MP4-D41. Replay a partial read without moving the underlying source.
    // The resync scanner already retains the entire candidate (MP4-D10).
    #[cold]
    fn replay(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.is_empty() || self.resync_remaining.is_some() {
            return Ok(());
        }
        if self.seekable() {
            self.seek_to(self.pos - bytes.len() as u64);
            return Ok(());
        }
        self.buf.drain(..self.buf_pos);
        self.buf
            .try_reserve(bytes.len())
            .map_err(|_| AllocError::OutOfMemory {
                requested: bytes.len(),
            })?;
        self.buf.extend_from_slice(bytes);
        self.buf.rotate_right(bytes.len());
        self.pos -= bytes.len() as u64;
        self.buf_offset = self.pos;
        self.buf_pos = 0;
        Ok(())
    }

    /// Reads exactly `out.len()` bytes. Returns `Ok(true)` if all bytes were read,
    /// `Ok(false)` if EOF was reached before filling `out`.
    fn read_exact_or_eof(&mut self, out: &mut [u8]) -> Result<bool, Error> {
        let mut filled = 0;
        while filled < out.len() {
            let n = match self.read_some(&mut out[filled..]) {
                Ok(n) => n,
                Err(err) => {
                    self.replay(&out[..filled])?;
                    return Err(err);
                }
            };
            if n == 0 {
                return Ok(false);
            }
            filled += n;
        }
        Ok(true)
    }

    /// Reads the content of a box, `None` if the file ends first. A damaged size only costs as much
    /// as there is to read.
    fn read_payload(&mut self, len: usize) -> Result<Option<Vec<u8>>, Error> {
        const STEP: usize = 64 * 1024;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| AllocError::OutOfMemory { requested: len })?;
        let left = self.source.size().map_or(0, |n| n.saturating_sub(self.pos));
        out.resize(
            usize::try_from(left)
                .unwrap_or(len)
                .clamp(STEP.min(len), len),
            0,
        );
        let mut filled = 0;
        while filled < len {
            if filled == out.len() {
                out.resize(len.min(filled + filled.max(STEP)), 0);
            }
            match self.read_some(&mut out[filled..]) {
                Ok(0) => return Ok(None),
                Ok(n) => filled += n,
                Err(err) => {
                    self.replay(&out[..filled])?;
                    return Err(err);
                }
            }
        }
        Ok(Some(out))
    }

    /// Advances forward by `count` bytes. On a non-seekable source, consumes from buffer
    /// then reads and discards bytes sequentially.
    fn skip_forward(&mut self, mut count: u64) -> Result<bool, Error> {
        if count == 0 {
            return Ok(true);
        }
        if self.buf_pos < self.buf.len() {
            let avail = (self.buf.len() - self.buf_pos) as u64;
            if count <= avail {
                self.buf_pos += count as usize;
                self.pos = self.pos.saturating_add(count);
                if self.buf_pos >= self.buf.len() {
                    self.buf.clear();
                    self.buf_pos = 0;
                }
                return Ok(true);
            }
            self.pos = self.pos.saturating_add(avail);
            count -= avail;
            self.buf.clear();
            self.buf_pos = 0;
        }
        if self.source.seekable() {
            if let Some(size) = self.source.size()
                && self.pos.saturating_add(count) > size
            {
                self.pos = size;
                self.eof = true;
                return Ok(false);
            }
            self.pos = self.pos.saturating_add(count);
            return Ok(true);
        }
        let mut scratch = [0u8; 4096];
        while count > 0 {
            let to_read = (count as usize).min(scratch.len());
            let n = self.read_some(&mut scratch[..to_read])?;
            if n == 0 {
                return Ok(false);
            }
            count -= n as u64;
        }
        Ok(true)
    }

    /// Reads the next top-level box header. Returns `Ok(None)` on clean EOF.
    fn read_box_header(&mut self) -> Result<Option<(u64, BoxHeader)>, Error> {
        let box_offset = self.pos;
        let mut hdr = [0u8; 8];
        if !self.read_exact_or_eof(&mut hdr)? {
            return Ok(None);
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let extra = usize::from(size32 == 1) * 8 + usize::from(&box_type == b"uuid") * 16;
        let mut tail = [0; 24];
        if extra != 0 {
            match self.read_exact_or_eof(&mut tail[..extra]) {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(err) => {
                    self.replay(&hdr)?;
                    return Err(err);
                }
            }
        }
        let header_size = 8 + extra as u64;
        let total_size = match size32 {
            0 => None,
            1 => Some(u64::from_be_bytes(tail[..8].try_into().unwrap())),
            s => Some(u64::from(s)),
        };
        Ok(Some((
            box_offset,
            BoxHeader {
                box_type,
                total_size,
                header_size,
            },
        )))
    }
}

/// Parses a box header from an in-memory slice at `rel`.
/// Returns `Some(BoxHeader)` if enough bytes are present in `slice[rel..]`.
fn parse_box_header_slice(slice: &[u8], rel: usize) -> Option<BoxHeader> {
    let rem = slice.get(rel..)?;
    if rem.len() < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([rem[0], rem[1], rem[2], rem[3]]);
    let box_type = [rem[4], rem[5], rem[6], rem[7]];
    let mut header_size = 8u64;
    let total_size = match size32 {
        0 => None,
        1 => {
            if rem.len() < 16 {
                return None;
            }
            header_size += 8;
            Some(u64::from_be_bytes([
                rem[8], rem[9], rem[10], rem[11], rem[12], rem[13], rem[14], rem[15],
            ]))
        }
        s => Some(u64::from(s)),
    };
    if &box_type == b"uuid" {
        if rem.len() < (header_size as usize) + 16 {
            return None;
        }
        header_size += 16;
    }
    Some(BoxHeader {
        box_type,
        total_size,
        header_size,
    })
}

/// Reads up to `max_len` bytes starting at `offset` in a single `read_at` call.
fn read_chunk_once<S: ByteSource>(
    source: &mut S,
    offset: u64,
    max_len: usize,
) -> Result<Vec<u8>, Error> {
    if source.aborted() {
        return Err(Error::Io(IoError::Aborted));
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(max_len)
        .map_err(|_| AllocError::OutOfMemory { requested: max_len })?;
    buf.resize(max_len, 0);
    let n = source.read_at(offset, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Reads the start of a box behind one that was skipped. The film does not go on there, so a source
/// should not read ahead from it.
fn read_box_start<S: ByteSource>(
    source: &mut S,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, Error> {
    source.hint(TransportHint::WillRead {
        offset,
        len: len as u64,
        priority: HintPriority::Now,
    });
    read_chunk_once(source, offset, len)
}

/// Reads exactly `out.len()` bytes starting at `offset`, looping only on short reads.
fn read_exact_at<S: ByteSource>(
    source: &mut S,
    offset: u64,
    out: &mut [u8],
) -> Result<bool, Error> {
    Ok(read_available_at(source, offset, out)? == out.len())
}

/// Fills `out` from `offset` on as far as the source goes and returns how much that is.
fn read_available_at<S: ByteSource>(
    source: &mut S,
    offset: u64,
    out: &mut [u8],
) -> Result<usize, Error> {
    let mut filled = 0;
    while filled < out.len() {
        if source.aborted() {
            return Err(Error::Io(IoError::Aborted));
        }
        let n = source.read_at(offset.saturating_add(filled as u64), &mut out[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

struct TrackState {
    runs: runs::Runs,
    kind: TrackKind,
    timescale: u32,
    trex: Option<Trex>,
    edit_offset: i64,
    next_decode_time: u64,
    sample_table: SampleTable,
    stbl_cursor: StblCursor,
}

#[derive(Debug, Clone, Copy)]
struct PlannedSample {
    track_id: u32,
    pos: u64,
    size: usize,
    dts: i64,
    pts: i64,
    duration: i64,
    keyframe: bool,
}

impl PlannedSample {
    /// Takes in the sample after this one if the two may form a packet of at
    /// most `most` bytes (`MP4-D53`).
    fn join(&mut self, next: Self, most: usize) -> bool {
        let fits = self.size.saturating_add(next.size) <= most
            && Some(next.pos) == self.pos.checked_add(self.size as u64)
            && next.keyframe == self.keyframe
            && Some(next.dts) == self.dts.checked_add(self.duration)
            && Some(next.pts) == self.pts.checked_add(self.duration);
        if fits {
            self.size += next.size;
            self.duration = self.duration.saturating_add(next.duration);
        }
        fits
    }
}

/// Bounded look-behind buffer used only on non-seekable sources when a track's
/// samples are stored out of file order (rule `MP4-D14`).
#[derive(Default)]
struct ReorderBuffer {
    base_offset: u64,
    data: Vec<u8>,
}

impl ReorderBuffer {
    fn clear(&mut self) {
        self.data.clear();
        self.base_offset = 0;
    }

    fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    fn end_offset(&self) -> u64 {
        self.base_offset.saturating_add(self.data.len() as u64)
    }

    fn get_slice(&self, offset: u64, len: usize) -> Option<&[u8]> {
        if self.data.is_empty() || offset < self.base_offset {
            return None;
        }
        let rel = usize::try_from(offset - self.base_offset).ok()?;
        let end = rel.checked_add(len)?;
        self.data.get(rel..end)
    }

    fn trim_before(&mut self, keep_from: u64) {
        if self.data.is_empty() || keep_from <= self.base_offset {
            return;
        }
        let drop_len = (keep_from - self.base_offset).min(self.data.len() as u64) as usize;
        self.data.drain(..drop_len);
        self.base_offset = self.base_offset.saturating_add(drop_len as u64);
    }
}

/// Intermediate result of probing and parsing `ftyp`/`moov` from a [`ByteSource`].
struct OpenedStream<S> {
    remaining: u64,
    cursors: HashMap<u32, (StblCursor, runs::Runs)>,
    reader: StreamReader<S>,
    moov: boxes::Movie<Compact>,
    moov_after_mdat: bool,
    moov_end: u64,
    /// `(offset, total_size)` of a `sidx` box observed during open without extra reads.
    seen_sidx: Option<(u64, u64)>,
    /// Diagnostics emitted while probing/parsing `moov`.
    diagnostics: Vec<Diagnostic>,
}

/// Probes `source` for `moov` with minimal `read_at` calls and parses it.
fn parse_open_stream<S: ByteSource>(
    mut source: S,
    limits: &Limits,
    start_time: Option<i64>,
    wait_for_fragments: bool,
) -> Result<OpenedStream<S>, Error> {
    let mut diagnostics = Vec::new();
    let seekable = source.seekable();
    let file_size = source.size();

    // Step 1: single initial probe read (up to 64 KiB) at offset 0.
    let probe_len = match file_size {
        Some(sz) => (sz as usize).min(OPEN_PROBE_SIZE),
        None => OPEN_PROBE_SIZE,
    };
    let mut buf = read_chunk_once(&mut source, 0, probe_len)?;
    // Up to where a source that can seek was asked for bytes. It may have handed over fewer.
    let mut asked = probe_len as u64;
    let mut buf_offset = 0u64;
    let mut rel = 0usize;
    let mut pages = HashMap::new();
    let mut remaining = limits.max_box_size;
    let mut moov_after_mdat = false;
    let mut seen_sidx: Option<(u64, u64)> = None;

    let (moov_payload, moov_end, mut leftover_buf, leftover_base, leftover_rel) = loop {
        if rel >= buf.len() {
            if !seekable {
                // On a non-seekable source, read the next chunk sequentially.
                let next_off = buf_offset.saturating_add(buf.len() as u64);
                buf = read_chunk_once(&mut source, next_off, OPEN_PROBE_SIZE)?;
                if buf.is_empty() {
                    return Err(Error::MissingMoov);
                }
                buf_offset = next_off;
                rel = 0;
                continue;
            }
            return Err(Error::MissingMoov);
        }

        // Ensure we have enough bytes in `buf` for the box header at `rel`.
        let header = match parse_box_header_slice(&buf, rel) {
            Some(h) => h,
            None => {
                let box_offset = buf_offset.saturating_add(rel as u64);
                if !seekable {
                    // Append more bytes to parse the header.
                    let next_off = buf_offset.saturating_add(buf.len() as u64);
                    let more = read_chunk_once(&mut source, next_off, OPEN_PROBE_SIZE)?;
                    if more.is_empty() {
                        return Err(Error::MissingMoov);
                    }
                    let mut combined = Vec::new();
                    let tail_len = buf.len() - rel;
                    combined
                        .try_reserve_exact(tail_len + more.len())
                        .map_err(|_| AllocError::OutOfMemory {
                            requested: tail_len + more.len(),
                        })?;
                    combined.extend_from_slice(&buf[rel..]);
                    combined.extend_from_slice(&more);
                    buf = combined;
                    buf_offset = box_offset;
                    rel = 0;
                    continue;
                }
                // Seekable: read a fresh window at `box_offset`.
                let fetch_len = match file_size {
                    Some(sz) if sz > box_offset => {
                        let rem = sz - box_offset;
                        if rem <= limits.max_box_size.min(moov_walk::THRESHOLD) {
                            rem as usize
                        } else {
                            OPEN_PROBE_SIZE
                        }
                    }
                    Some(_) => return Err(Error::MissingMoov),
                    None => OPEN_PROBE_SIZE,
                };
                buf = read_box_start(&mut source, box_offset, fetch_len)?;
                asked = box_offset.saturating_add(fetch_len as u64);
                if buf.is_empty() {
                    return Err(Error::MissingMoov);
                }
                buf_offset = box_offset;
                rel = 0;
                // Even a header can arrive in pieces. That of a `uuid` has up to 32 bytes.
                let have = buf.len();
                if have < 32 {
                    buf.resize(32, 0);
                    let more = box_offset.saturating_add(have as u64);
                    let more = read_available_at(&mut source, more, &mut buf[have..])?;
                    buf.truncate(have + more);
                }
                match parse_box_header_slice(&buf, 0) {
                    Some(h) => h,
                    None => return Err(Error::MissingMoov),
                }
            }
        };

        let box_offset = buf_offset.saturating_add(rel as u64);

        if &header.box_type == b"moov" {
            let payload_size = match header.payload_size() {
                Some(sz) if header.total_size.unwrap_or(0) >= header.header_size => sz,
                _ => {
                    return Err(Error::InvalidHeader(format!(
                        "invalid moov size at offset {box_offset}"
                    )));
                }
            };
            if seekable
                && (payload_size > moov_walk::THRESHOLD
                    || (pages_small_movies(&source) && payload_size > 64))
            {
                let start = box_offset
                    .checked_add(header.header_size)
                    .ok_or(Error::MissingMoov)?;
                let movie = moov_walk::walk(
                    &mut source,
                    start,
                    payload_size,
                    limits,
                    (buf_offset, buf),
                    start_time,
                    moov_after_mdat,
                )?;
                pages = movie.pages;
                remaining = movie.remaining;
                let payload = movie.payload;
                let end = start + payload_size;
                break (payload, end, Vec::new(), end, 0);
            }
            if payload_size > limits.max_box_size {
                return Err(Error::LimitExceeded {
                    what: "moov box size",
                    limit: limits.max_box_size,
                    actual: payload_size,
                });
            }
            let payload_len = usize::try_from(payload_size).map_err(|_| Error::LimitExceeded {
                what: "moov box size",
                limit: limits.max_box_size,
                actual: payload_size,
            })?;
            let payload_rel = rel + header.header_size as usize;
            let payload_end_rel = payload_rel.saturating_add(payload_len);
            let moov_end = box_offset
                .saturating_add(header.header_size)
                .saturating_add(payload_size);

            if payload_end_rel <= buf.len() {
                let payload = buf[payload_rel..payload_end_rel].to_vec();
                break (payload, moov_end, buf, buf_offset, payload_end_rel);
            }

            // moov extends past our current buffer: fetch the remaining bytes in one read.
            let mut payload = Vec::new();
            payload
                .try_reserve_exact(payload_len)
                .map_err(|_| AllocError::OutOfMemory {
                    requested: payload_len,
                })?;
            let have = buf.len().saturating_sub(payload_rel);
            if have > 0 {
                payload.extend_from_slice(&buf[payload_rel..]);
            }
            let need = payload_len - have;
            let old_len = payload.len();
            payload.resize(old_len + need, 0);
            let read_off = box_offset
                .saturating_add(header.header_size)
                .saturating_add(have as u64);
            let complete = if let Some(time) = start_time {
                start_hint::finish_movie(
                    &mut source,
                    read_off,
                    &mut payload,
                    old_len,
                    time,
                    limits,
                )?
            } else {
                read_exact_at(&mut source, read_off, &mut payload[old_len..])?
            };
            if !complete {
                return Err(Error::InvalidHeader("truncated moov box".into()));
            }
            break (payload, moov_end, Vec::new(), moov_end, 0);
        }

        // Non-moov top-level box.
        if &header.box_type == b"sidx"
            && seen_sidx.is_none()
            && let Some(total) = header.total_size
            && total >= header.header_size
        {
            seen_sidx = Some((box_offset, total));
        }
        if &header.box_type == b"mdat" {
            moov_after_mdat = true;
            if !seekable {
                return Err(Error::InvalidHeader(
                    "moov box after mdat on non-seekable source".into(),
                ));
            }
        }

        let total_size = match header.total_size {
            Some(total) if total >= header.header_size => total,
            Some(_) => {
                // Rule MP4-D01: malformed top-level box size before moov.
                diagnostics.push(Diagnostic {
                    rule: "MP4-D01",
                    offset: box_offset,
                    track: None,
                });
                return Err(Error::InvalidHeader(format!(
                    "invalid box size at offset {box_offset}"
                )));
            }
            None => {
                // size == 0 extends to EOF, so no moov follows.
                return Err(Error::MissingMoov);
            }
        };

        let next_box_offset = box_offset.saturating_add(total_size);
        let buf_end = buf_offset.saturating_add(buf.len() as u64);
        if next_box_offset < buf_end {
            rel = (next_box_offset - buf_offset) as usize;
            continue;
        }

        if !seekable {
            // Skip forward sequentially on non-seekable source (only for non-mdat boxes).
            let mut cur_off = buf_end;
            let mut scratch = [0u8; 4096];
            while cur_off < next_box_offset {
                let to_read = ((next_box_offset - cur_off) as usize).min(scratch.len());
                let n = source.read_at(cur_off, &mut scratch[..to_read])?;
                if n == 0 {
                    return Err(Error::MissingMoov);
                }
                cur_off += n as u64;
            }
            buf = read_chunk_once(&mut source, next_box_offset, OPEN_PROBE_SIZE)?;
            if buf.is_empty() {
                return Err(Error::MissingMoov);
            }
            buf_offset = next_box_offset;
            rel = 0;
            continue;
        }

        // Seekable source: jump directly to `next_box_offset`.
        if let Some(sz) = file_size
            && next_box_offset >= sz
        {
            return Err(Error::MissingMoov);
        }
        let fetch_len = match file_size {
            Some(sz) => {
                let rem = sz - next_box_offset;
                if rem <= limits.max_box_size.min(moov_walk::THRESHOLD) {
                    rem as usize
                } else {
                    OPEN_PROBE_SIZE
                }
            }
            None => OPEN_PROBE_SIZE,
        };
        buf = read_box_start(&mut source, next_box_offset, fetch_len)?;
        asked = next_box_offset.saturating_add(fetch_len as u64);
        if buf.is_empty() {
            return Err(Error::MissingMoov);
        }
        buf_offset = next_box_offset;
        rel = 0;
    };

    // Inspect leftover buffer right after `moov` for a `sidx` header without extra reads.
    if seen_sidx.is_none() && !leftover_buf.is_empty() && leftover_rel < leftover_buf.len() {
        let mut scan_rel = leftover_rel;
        while let Some(hdr) = parse_box_header_slice(&leftover_buf, scan_rel) {
            let off = leftover_base.saturating_add(scan_rel as u64);
            if &hdr.box_type == b"sidx" {
                if let Some(total) = hdr.total_size
                    && total >= hdr.header_size
                {
                    seen_sidx = Some((off, total));
                }
                break;
            }
            if &hdr.box_type == b"moof" {
                break;
            }
            let Some(total) = hdr.total_size else {
                break;
            };
            if total < hdr.header_size {
                break;
            }
            let next_rel = (scan_rel as u64).saturating_add(total);
            if next_rel >= leftover_buf.len() as u64 {
                break;
            }
            scan_rel = next_rel as usize;
        }
    }

    let mut moov = boxes::parse_movie::<Compact>(&moov_payload, limits, &mut remaining)?;
    // MP4-D30, MP4-D63. A source that can seek is asked for the first times later (MP4-D46).
    let default = |id| {
        let mut defaults = moov.trex_defaults.iter().filter(|t| t.track_id == id);
        defaults.next().map(|t| t.default_sample_duration)
    };
    let wanted = moov.tracks.iter().filter(|pt| {
        let kind = pt.track.kind;
        pt.sample_table.stts.entries().all(|run| run.count == 0)
            && (kind == TrackKind::Video || kind == TrackKind::Audio && !seekable)
    });
    let wanted = wanted.map(|pt| (pt.track.id, default(pt.track.id).unwrap_or(0)));
    let mut behind = first_fragments::Behind {
        source: &mut source,
        buf: &mut leftover_buf,
        base: leftover_base,
        until: match wait_for_fragments && !moov.trex_defaults.is_empty() {
            true if seekable => asked,
            true => u64::MAX,
            false => 0,
        },
    };
    let durations = behind.durations(leftover_rel, wanted.collect(), limits)?;
    for pt in &mut moov.tracks {
        if let Some(video) = &mut pt.track.codec.video {
            let (id, scale) = (pt.track.id, pt.track.time_base.den);
            crate::video_stream::fill_config(
                video,
                pt.track.codec.codec,
                &pt.track.codec.extradata,
            );
            let rate = match durations.iter().find(|(track, _)| *track == id) {
                Some((_, durations)) => first_fragments::rate(scale, durations, video.frame_rate),
                None => rate_from_entries(scale, pt.sample_table.stts.entries(), default(id)),
            };
            video.frame_rate = rate.or(video.frame_rate);
        }
    }
    diagnostics.extend(moov.diagnostics.iter().copied());

    let cursors = playback_index::open_cursors(
        &mut moov.tracks,
        pages,
        &mut source,
        &mut diagnostics,
        &mut remaining,
        limits.max_box_size,
        start_time.is_some_and(|t| t > 0),
    )?;
    let mut reader = StreamReader::new(source);
    if !leftover_buf.is_empty() && leftover_rel < leftover_buf.len() {
        reader.set_buffer(leftover_buf, leftover_base, leftover_rel);
    } else {
        reader.pos = moov_end;
    }

    Ok(OpenedStream {
        remaining,
        cursors,
        reader,
        moov,
        moov_after_mdat,
        moov_end,
        seen_sidx,
        diagnostics,
    })
}

/// ISOBMFF (MP4 and fragmented MP4) demuxer.
pub struct Mp4Demuxer<S, A> {
    remaining: u64,
    reader: StreamReader<S>,
    allocator: A,
    limits: Limits,
    tracks: Vec<Track>,
    pub(crate) pending_keyframes: crate::video_stream::PendingKeyframes,
    pts_repairers: Vec<(u32, crate::video_stream::pts_repair::PtsRepairer)>,
    track_order: Vec<u32>,
    track_states: HashMap<u32, TrackState>,
    track_queues: Vec<VecDeque<PlannedSample>>,
    reorder_buf: ReorderBuffer,
    beside: beside::Beside,
    diagnostics: Vec<Diagnostic>,
    last_good_seq: Option<u32>,
    /// True once all `stbl` samples have been emitted (or if there were none).
    stbl_done: bool,
    /// File offset where fragment (`moof`/`sidx`) scanning starts (right after `moov` if
    /// `moov` is at the start, or 0 if `moov` was at the end).
    first_fragment_offset: u64,
    first_times: Option<crate::FirstTimes>,
    pub(crate) ignored: Vec<u32>,
    /// Cached `sidx` box if found.
    sidx_checked: bool,
    sidx: Option<SidxBox>,
    /// Cached `mfra` `tfra` boxes if found.
    mfra_checked: bool,
    seek_history: fragment_seek::History,
    mfra: Vec<TfraBox>,
    /// After a fragmented seek, drop non-primary track samples with `pts_us < landed_us`
    /// until each non-primary track reaches `landed_us` (handles separate audio/video moofs).
    seek_floor: Option<(u32, i64)>,
    /// End offset of the current fragment's `mdat` box (when known).
    current_mdat_end: Option<u64>,
    /// End offset of the last `WillRead` hint emitted since open/seek/resume.
    last_will_read_end: u64,
    /// True once the initial `WillRead(Now)` after open/seek/resume has been emitted.
    initial_will_read_emitted: bool,
    /// Payload bytes read since the last `WillRead` hint.
    bytes_since_will_read: u64,
    /// Payload bytes read since open/seek/resume (for `Sequential` hint).
    bytes_since_reset: u64,
    merge: track_choice::Merge,
    playback: playback_index::Playback,
    expected_seek: Option<i64>,
    /// True once `Sequential` has been emitted since open/seek/resume.
    sequential_emitted: bool,
    eof: bool,
}

impl<S: ByteSource, A: Allocator> Mp4Demuxer<S, A> {
    /// Opens an MP4 or fragmented MP4 stream, reading `moov` with minimal `read_at` calls.
    pub fn open(source: S, allocator: A, limits: Limits) -> Result<Self, Error> {
        Self::open_with(source, allocator, limits, &Default::default())
    }

    /// Open with a prediction about the first operation. Playback still starts at zero.
    pub fn open_with(
        source: S,
        allocator: A,
        limits: Limits,
        options: &crate::any::OpenOptions,
    ) -> Result<Self, Error> {
        let start_time = options.start_time_us.filter(|_| source.seekable());
        let mut opened = parse_open_stream(source, &limits, start_time, !options.late_fragments)?;
        let has_mvex = !opened.moov.trex_defaults.is_empty();

        let mut tracks = Vec::with_capacity(opened.moov.tracks.len());
        let mut track_order = Vec::with_capacity(opened.moov.tracks.len());
        let mut track_states = HashMap::with_capacity(opened.moov.tracks.len());
        let mut any_stbl_samples = false;

        for pt in opened.moov.tracks {
            let id = pt.track.id;
            let kind = pt.track.kind;
            let timescale = pt.track.time_base.den;
            let trex = opened
                .moov
                .trex_defaults
                .iter()
                .copied()
                .find(|t| t.track_id == id);
            let (stbl_cursor, runs) = opened
                .cursors
                .remove(&id)
                .unwrap_or_else(|| (StblCursor::new(&pt.sample_table), runs::Runs::default()));
            if !stbl_cursor.is_exhausted() {
                any_stbl_samples = true;
            }
            let next_decode_time = pt.sample_table.total_duration;
            track_states.insert(
                id,
                TrackState {
                    runs,
                    kind,
                    timescale,
                    trex,
                    edit_offset: pt.edit_offset,
                    next_decode_time,
                    sample_table: pt.sample_table,
                    stbl_cursor,
                },
            );
            // A repeated id still has only one cursor and one cached head.
            if !track_order.contains(&id) {
                track_order.push(id);
            }
            tracks.push(pt.track);
        }

        let first_fragment_offset = if opened.moov_after_mdat {
            0
        } else {
            opened.moov_end
        };

        let mut pts_repairers = Vec::new();
        for t in &tracks {
            if matches!(
                t.codec.codec,
                huitzil_core::CodecId::H264 | huitzil_core::CodecId::Hevc
            ) && track_states
                .get(&t.id)
                .is_some_and(|ts| !ts.sample_table.is_empty() && ts.sample_table.ctts.is_none())
                && let Some(cfg) = crate::video_stream::pts_repair::PocConfig::from_extradata(
                    t.codec.codec,
                    &t.codec.extradata,
                )
            {
                pts_repairers.push((
                    t.id,
                    crate::video_stream::pts_repair::PtsRepairer::new(cfg, t.codec.nal_format),
                ));
            }
        }

        let mut demuxer = Self {
            reader: opened.reader,
            remaining: opened.remaining,
            allocator,
            limits,
            pending_keyframes: crate::video_stream::PendingKeyframes::new(&tracks),
            pts_repairers,
            tracks,
            track_order,
            track_states,
            track_queues: Vec::new(),
            reorder_buf: ReorderBuffer::default(),
            beside: Default::default(),
            diagnostics: opened.diagnostics,
            last_good_seq: None,
            stbl_done: !any_stbl_samples,
            first_fragment_offset,
            first_times: None,
            ignored: Vec::new(),
            sidx_checked: false,
            sidx: None,
            mfra_checked: false,
            seek_history: Default::default(),
            mfra: Vec::new(),
            seek_floor: None,
            current_mdat_end: None,
            last_will_read_end: 0,
            initial_will_read_emitted: false,
            bytes_since_will_read: 0,
            bytes_since_reset: 0,
            merge: Default::default(),
            playback: Default::default(),
            expected_seek: start_time.filter(|&t| t > 0 && any_stbl_samples),
            sequential_emitted: false,
            eof: false,
        };

        demuxer.predict_seek();
        demuxer.emit_post_open_hints(has_mvex || !any_stbl_samples, opened.seen_sidx);
        if !demuxer.reader.seekable() {
            demuxer.first_times()?;
        }
        Ok(demuxer)
    }

    /// Replaces the underlying source with a new stream that continues this presentation
    /// (e.g. after [`SeekOutcome::NeedsReopen`]), applying `timeline` to all subsequent packets.
    ///
    /// If the new stream fails to open or does not match the original tracks (count, ids, kinds,
    /// codec ids), returns an error (`Error::NotContinuation` on mismatch) and leaves the
    /// demuxer's state unchanged.
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error> {
        let mut opened = parse_open_stream(source, &self.limits, None, false)?;

        // Continuation check: same track count, ids, kinds, and codec ids.
        if opened.moov.tracks.len() != self.tracks.len() {
            return Err(Error::NotContinuation);
        }
        for (orig, new_pt) in self.tracks.iter().zip(&opened.moov.tracks) {
            if orig.id != new_pt.track.id
                || orig.kind != new_pt.track.kind
                || orig.codec.codec != new_pt.track.codec.codec
            {
                return Err(Error::NotContinuation);
            }
        }

        let has_mvex = !opened.moov.trex_defaults.is_empty();
        let mut new_track_states = HashMap::with_capacity(opened.moov.tracks.len());
        let mut any_stbl_samples = false;

        for pt in opened.moov.tracks {
            let id = pt.track.id;
            let kind = pt.track.kind;
            let timescale = pt.track.time_base.den;
            let trex = opened
                .moov
                .trex_defaults
                .iter()
                .copied()
                .find(|t| t.track_id == id);
            let (stbl_cursor, runs) = opened
                .cursors
                .remove(&id)
                .unwrap_or_else(|| (StblCursor::new(&pt.sample_table), runs::Runs::default()));
            if !stbl_cursor.is_exhausted() {
                any_stbl_samples = true;
            }
            let timeline_offset = match timeline {
                Timeline::Continues => 0,
                Timeline::StartsAt(us) => us_to_ticks_floor(us, timescale),
            };
            let next_decode_time = pt.sample_table.total_duration;
            new_track_states.insert(
                id,
                TrackState {
                    runs,
                    kind,
                    timescale,
                    trex,
                    edit_offset: pt.edit_offset.saturating_add(timeline_offset),
                    next_decode_time,
                    sample_table: pt.sample_table,
                    stbl_cursor,
                },
            );
        }

        // Commit state atomically.
        self.reader = opened.reader;
        self.drop_waiting_packets();
        self.remaining = opened.remaining;
        self.track_states = new_track_states;
        self.track_queues.clear();
        self.reorder_buf.clear();
        self.diagnostics.extend(opened.diagnostics);
        self.last_good_seq = None;
        self.stbl_done = !any_stbl_samples;
        self.first_fragment_offset = if opened.moov_after_mdat {
            0
        } else {
            opened.moov_end
        };
        self.sidx_checked = false;
        self.sidx = None;
        self.mfra_checked = false;
        self.seek_history = Default::default();
        self.mfra.clear();
        self.seek_floor = None;
        self.current_mdat_end = None;
        self.last_will_read_end = 0;
        self.initial_will_read_emitted = false;
        self.bytes_since_will_read = 0;
        self.bytes_since_reset = 0;
        self.playback = Default::default();
        self.sequential_emitted = false;
        self.eof = false;

        self.expected_seek = None;
        self.emit_post_open_hints(has_mvex || !any_stbl_samples, opened.seen_sidx);
        Ok(())
    }

    fn emit_post_open_hints(&mut self, is_fragmented: bool, seen_sidx: Option<(u64, u64)>) {
        self.reset_merge(!is_fragmented && self.reader.seekable());
        // Rule MP4-D24: IndexAt after open/resume when known without extra reads.
        if is_fragmented
            && let Some((offset, len)) = seen_sidx.or_else(|| {
                let size = self.reader.size()?;
                let len = size.min(MFRA_TAIL_BYTES);
                (self.reader.seekable() && size >= 16).then_some((size - len, len))
            })
        {
            self.reader
                .emit_hint(TransportHint::IndexAt { offset, len });
        }

        // Rule MP4-D27: Sequential immediately after open/resume on non-seekable sources.
        if !self.reader.seekable() {
            self.sequential_emitted = true;
            self.reader.emit_hint(TransportHint::Sequential);
        }

        // Rule MP4-D26: Initial WillRead(Now) for the first known bytes to read.
        if !self.stbl_done && self.expected_seek.is_none() {
            self.emit_stbl_will_read(HintPriority::Now);
        }
        if !is_fragmented && self.reader.seekable() {
            self.keep_index();
        }
    }

    /// Returns the tracks discovered in the `moov` box.
    /// The first returned AVC or HEVC keyframe can fill missing colour and HDR fields.
    #[must_use]
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Drains and returns all queued diagnostic events.
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }

    /// Seeks to `target_us` (microseconds, on the packet PTS scale after `elst`).
    ///
    /// On a non-seekable source, returns `Ok(SeekOutcome::NeedsReopen { time_us: target_us })`
    /// without changing the demuxer's state.
    ///
    /// On a seekable source, lands on the primary track's last sync sample with `pts <= target_us`
    /// (or its first sync sample if none), and repositions every other track to its first sample
    /// with `pts >= landed_us`.
    pub fn seek(&mut self, target_us: i64) -> Result<SeekOutcome, Error> {
        if !self.reader.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: target_us });
        }
        let Some(primary_id) = self.primary_track_id() else {
            return Ok(SeekOutcome::Done { landed_us: 0 });
        };

        let has_stbl = self
            .track_states
            .get(&primary_id)
            .is_some_and(|ts| !ts.sample_table.is_empty());

        if has_stbl {
            return self.seek_stbl(primary_id, target_us);
        }
        self.seek_fragmented(primary_id, target_us)
    }

    /// MP4-D58. Forgets the packets on their way, once it's certain that reading goes on elsewhere.
    fn drop_waiting_packets(&mut self) {
        self.reader.retry_sample = None;
        self.reader.retry_box = None;
        self.beside = Default::default();
        for (_, r) in &mut self.pts_repairers {
            r.reset();
        }
    }

    fn reset_hint_tracking_for_seek(&mut self) {
        self.merge.reset();
        self.last_will_read_end = 0;
        self.initial_will_read_emitted = false;
        self.bytes_since_will_read = 0;
        self.bytes_since_reset = 0;
        self.playback = Default::default();
        self.sequential_emitted = false;
    }

    /// Computes and emits a `WillRead` hint for the current fragment's `mdat` (rule `MP4-D26`).
    fn emit_fragment_will_read(&mut self, priority: HintPriority) {
        let mut min_pos = u64::MAX;
        let mut max_end = 0u64;
        for q in &self.track_queues {
            for s in q {
                if s.size == 0 {
                    continue;
                }
                if s.pos < min_pos {
                    min_pos = s.pos;
                }
                let end = s.pos.saturating_add(s.size as u64);
                if end > max_end {
                    max_end = end;
                }
            }
        }
        if min_pos == u64::MAX || max_end <= min_pos {
            return;
        }
        // Never hint bytes already buffered in `StreamReader` (on non-seekable sources)
        // or already hinted since the last seek.
        let floor = if self.reader.seekable() {
            self.last_will_read_end
        } else {
            self.last_will_read_end.max(self.reader.buf_end_offset())
        };
        let start = min_pos.max(floor);
        if max_end <= start {
            return;
        }
        let len = (max_end - start).min(WILL_READ_LOOKAHEAD_BYTES);
        if len == 0 {
            return;
        }
        self.last_will_read_end = start.saturating_add(len);
        self.initial_will_read_emitted = true;
        self.bytes_since_will_read = 0;
        self.reader.emit_hint(TransportHint::WillRead {
            offset: start,
            len,
            priority,
        });
    }

    fn record_payload_bytes_read(&mut self, n: usize) {
        let n = n as u64;
        self.bytes_since_reset = self.bytes_since_reset.saturating_add(n);
        self.bytes_since_will_read = self.bytes_since_will_read.saturating_add(n);

        // Rule MP4-D27: Sequential after 2 MiB read without a seek on a seekable source.
        if !self.sequential_emitted && self.bytes_since_reset >= SEQUENTIAL_THRESHOLD_BYTES {
            self.sequential_emitted = true;
            self.reader.emit_hint(TransportHint::Sequential);
        }

        // Rule MP4-D26: periodic WillRead(Soon) at most once per 1 MiB of progress.
        if !self.stbl_done
            && self.initial_will_read_emitted
            && self.bytes_since_will_read >= WILL_READ_PROGRESS_BYTES
        {
            self.emit_stbl_will_read(HintPriority::Soon);
        }
    }

    fn primary_track_id(&self) -> Option<u32> {
        self.tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .or_else(|| self.tracks.first())
            .map(|t| t.id)
    }

    /// Seeks using `moov`'s compact sample tables (`stss` + `stts` run-skipping).
    fn seek_stbl(&mut self, primary_id: u32, target_us: i64) -> Result<SeekOutcome, Error> {
        let mut batch = seek_index::Batch::new(self.expected_seek.take() == Some(target_us));
        // With all prefixes resident, the exact pages are known before any I/O.
        let estimate = self.track_states.values().any(|ts| ts.runs.pending());
        let order = std::iter::once(primary_id)
            .chain(
                self.track_order
                    .iter()
                    .copied()
                    .filter(|&id| id != primary_id),
            )
            .collect::<Vec<_>>();
        if estimate {
            for &id in &order {
                batch.plan(
                    self.track_states.get_mut(&id).unwrap(),
                    target_us,
                    id == primary_id,
                );
            }
        }
        batch.announce_guess(&mut self.reader.source, &self.track_states[&primary_id])?;
        self.load_composition(primary_id, target_us, true, &mut batch)?;
        let (landed_sample_idx, landed_us) = {
            let ts = self
                .track_states
                .get(&primary_id)
                .ok_or_else(|| Error::InvalidHeader("seek: primary track has no state".into()))?;
            let target_ticks = us_to_ticks_floor(target_us, ts.timescale);
            let Some((s_idx, landed_pts)) = ts
                .sample_table
                .find_sync_at_or_before(target_ticks, ts.edit_offset)
            else {
                return Ok(SeekOutcome::Done { landed_us: 0 });
            };
            (s_idx, ticks_to_us(landed_pts, ts.timescale))
        };

        let mut pending = Vec::new();
        for tid in order {
            if tid != primary_id {
                self.load_composition(tid, landed_us, false, &mut batch)?;
            }
            let ts = self.track_states.get_mut(&tid).unwrap();
            if ts.sample_table.is_empty() {
                continue;
            }
            let idx = if tid == primary_id {
                landed_sample_idx
            } else {
                ts.sample_table.find_first_at_or_after(
                    us_to_ticks_ceil(landed_us, ts.timescale),
                    ts.edit_offset,
                )
            };
            let mut ctx = runs::Context {
                background: false,
                batch: Some(&mut batch),
                source: &mut self.reader.source,
                diagnostics: &mut self.diagnostics,
                remaining: &mut self.remaining,
                limit: self.limits.max_box_size,
                id: tid,
            };
            ts.runs.chunks_to(&mut ctx, &mut ts.sample_table, idx)?;
            let guess = (tid == primary_id).then(|| batch.take_guess()).flatten();
            let mut cursor = guess.unwrap_or_else(|| ts.stbl_cursor.clone());
            cursor.seek_to_sample(&ts.sample_table, idx);
            for range in cursor.missing_pages() {
                batch.exact(&mut self.reader.source, range);
            }
            if estimate && tid == primary_id {
                // Secondary prefixes may themselves require reads.
                batch.prepare_primary(&mut self.reader.source, &mut cursor, ts)?;
            }
            pending.push((tid, cursor));
        }
        for (tid, cursor) in &mut pending {
            if *tid != primary_id {
                cursor.prepare(&mut self.reader.source, true)?;
            } else if !estimate {
                batch.prepare_primary(&mut self.reader.source, cursor, &self.track_states[tid])?;
            }
        }
        for (tid, cursor) in pending {
            self.track_states.get_mut(&tid).unwrap().stbl_cursor = cursor;
        }

        self.drop_waiting_packets();
        self.track_queues.clear();
        self.reorder_buf.clear();
        self.stbl_done = false;
        self.eof = false;
        self.last_good_seq = None;
        self.seek_floor = Some((primary_id, landed_us));
        self.reset_hint_tracking_for_seek();

        // Rule MP4-D25: SeekTarget from lowest next offset to at least primary keyframe end.
        let mut min_pos = u64::MAX;
        let mut target_end = 0u64;
        for (&tid, ts) in &self.track_states {
            if let Some(s) = ts.stbl_cursor.peek(&ts.sample_table, ts.edit_offset) {
                if s.pos < min_pos {
                    min_pos = s.pos;
                }
                let end = s.pos.saturating_add(u64::from(s.size));
                if tid == primary_id && end > target_end {
                    target_end = end;
                }
            }
        }
        if min_pos != u64::MAX && target_end > min_pos {
            self.reader.emit_hint(TransportHint::SeekTarget {
                offset: min_pos,
                len: target_end - min_pos,
            });
            // MP4-D26: only the landing window is urgent. Further contiguous
            // samples belong to the periodic Soon hints during playback.
            self.last_will_read_end = target_end;
            self.initial_will_read_emitted = true;
            self.reader.emit_hint(TransportHint::WillRead {
                offset: min_pos,
                len: target_end - min_pos,
                priority: HintPriority::Now,
            });
        } else {
            self.emit_stbl_will_read(HintPriority::Now);
        }

        Ok(SeekOutcome::Done { landed_us })
    }

    /// Where the next packet will be read.
    pub(crate) fn announce_playback(&mut self, len: u64) {
        let offset = self.min_pending_pos().unwrap_or(self.reader.pos);
        self.reader
            .emit_hint(TransportHint::Landing { offset, len });
    }

    /// Seeks in a fragmented MP4 using `sidx` (MP4-D21), `mfra` (MP4-D22), or top-level
    /// box-header hopping (MP4-D23).
    fn seek_fragmented(&mut self, primary_id: u32, target_us: i64) -> Result<SeekOutcome, Error> {
        self.drop_waiting_packets();
        self.track_queues.clear();
        self.reorder_buf.clear();
        self.stbl_done = true;
        self.eof = false;
        self.last_good_seq = None;

        // 1. Try sidx (rule MP4-D21).
        if !self.sidx_checked {
            self.try_load_sidx()?;
            self.sidx_checked = true;
        }
        if let Some(sidx) = self.sidx.clone()
            && sidx.timescale > 0
            && !sidx.references.is_empty()
        {
            let target_sidx = us_to_ticks_floor(target_us, sidx.timescale).max(0) as u64;
            let mut chosen = &sidx.references[0];
            for r in &sidx.references {
                if !r.is_sidx && r.start_time <= target_sidx {
                    chosen = r;
                } else if !r.is_sidx && r.start_time > target_sidx {
                    break;
                }
            }
            let outcome = self.land_on_moof_offset(chosen.offset, primary_id)?;
            self.finish_fragment_seek();
            return Ok(outcome);
        }

        // 2. Try mfra via mfro in the last 16 bytes (rule MP4-D22).
        if !self.mfra_checked {
            self.try_load_mfra()?;
            self.mfra_checked = true;
        }
        if let Some(tfra) = self.mfra.iter().find(|t| t.track_id == primary_id).cloned()
            && !tfra.entries.is_empty()
        {
            let (ts_scale, edit_off) = {
                let ts = self.track_states.get(&primary_id).ok_or_else(|| {
                    Error::InvalidHeader("seek: primary track has no state".into())
                })?;
                (ts.timescale, ts.edit_offset)
            };
            let target_ticks = us_to_ticks_floor(target_us, ts_scale);
            let mut idx = 0usize;
            for (i, entry) in tfra.entries.iter().enumerate() {
                let entry_pts = (entry.time as i64).saturating_add(edit_off);
                if entry_pts <= target_ticks {
                    idx = i;
                } else {
                    break;
                }
            }
            return self.seek_tfra(&tfra, idx, primary_id, target_ticks, edit_off);
        }

        // 3. Fallback: hop forward over top-level box headers from first_fragment_offset (rule MP4-D23).
        let (ts_scale, edit_off) = {
            let ts = self
                .track_states
                .get(&primary_id)
                .ok_or_else(|| Error::InvalidHeader("seek: primary track has no state".into()))?;
            (ts.timescale, ts.edit_offset)
        };
        let target_ticks = us_to_ticks_floor(target_us, ts_scale);

        self.reader.seek_to(self.first_fragment_offset);
        let mut best_moof_offset: Option<u64> = None;
        let mut first_moof_offset: Option<u64> = None;

        while let Some((box_offset, header)) = self.reader.read_box_header()? {
            if &header.box_type == b"moof" {
                let Some(total_size) = header.total_size else {
                    break;
                };
                if total_size < header.header_size
                    || total_size - header.header_size > self.limits.max_box_size
                {
                    break;
                }
                let payload_len = (total_size - header.header_size) as usize;
                let Some(payload) = self.reader.read_payload(payload_len)? else {
                    break;
                };
                if let Ok(moof) = parse_moof(&payload, &self.limits) {
                    if first_moof_offset.is_none() {
                        first_moof_offset = Some(box_offset);
                    }
                    if let Some(pts) = Self::moof_primary_first_pts(&moof, primary_id, edit_off) {
                        if pts <= target_ticks {
                            best_moof_offset = Some(box_offset);
                        } else {
                            break;
                        }
                    }
                }
                continue;
            }
            if self.damaged_top_level(box_offset, &header) {
                let Some((offset, _)) = self.reader.scan_moof(&self.limits)? else {
                    break;
                };
                self.reader.seek_to(offset);
                continue;
            }
            match header.total_size {
                Some(total) if total >= header.header_size => {
                    if !self.reader.skip_forward(total - header.header_size)? {
                        break;
                    }
                }
                _ => break,
            }
        }

        let Some(target_offset) = best_moof_offset.or(first_moof_offset) else {
            self.eof = true;
            self.reset_hint_tracking_for_seek();
            return Ok(SeekOutcome::Done { landed_us: 0 });
        };
        let outcome = self.land_on_moof_offset(target_offset, primary_id)?;
        self.finish_fragment_seek();
        Ok(outcome)
    }

    fn finish_fragment_seek(&mut self) {
        self.reset_hint_tracking_for_seek();
        // Rule MP4-D25: SeekTarget from lowest next offset to end of landing fragment's mdat.
        if let Some(min_pos) = self.min_pending_pos() {
            let max_sample_end = self
                .track_queues
                .iter()
                .flat_map(|q| q.iter())
                .map(|s| s.pos.saturating_add(s.size as u64))
                .max()
                .unwrap_or(0);
            let target_end = self.current_mdat_end.unwrap_or(0).max(max_sample_end);
            if target_end > min_pos {
                self.reader.emit_hint(TransportHint::SeekTarget {
                    offset: min_pos,
                    len: target_end - min_pos,
                });
            }
        }
        // Rule MP4-D26: WillRead(Now) after seek.
        self.emit_fragment_will_read(HintPriority::Now);
    }

    fn moof_primary_first_pts(moof: &MoofData, primary_id: u32, edit_offset: i64) -> Option<i64> {
        let first = |t: &boxes::TrafData| {
            let mut samples = t.truns.iter().flat_map(|run| &run.samples);
            samples.next().map(|s| s.composition_time_offset)
        };
        let trafs = || moof.trafs.iter().filter(|t| t.tfhd.track_id == primary_id);
        // There can be an empty one in front of that with the samples.
        let traf = (trafs().find(|t| first(t).is_some())).or_else(|| trafs().next())?;
        let dts_raw = traf.base_media_decode_time.unwrap_or(0);
        let cto = first(traf).unwrap_or(0);
        Some(
            (dts_raw as i64)
                .saturating_add(edit_offset)
                .saturating_add(cto),
        )
    }

    /// Positions the reader at `moof_offset`, loads that fragment, computes `landed_us`
    /// from the primary track's first sync sample, and trims other tracks to `pts >= landed_us`.
    fn land_on_moof_offset(
        &mut self,
        moof_offset: u64,
        primary_id: u32,
    ) -> Result<SeekOutcome, Error> {
        self.announce_landing(moof_offset);
        self.read_landing(moof_offset, primary_id)
    }

    fn announce_landing(&mut self, moof_offset: u64) {
        self.reader.emit_hint(TransportHint::SeekTarget {
            offset: moof_offset,
            len: 512 * 1024,
        });
    }

    fn read_landing(&mut self, moof_offset: u64, primary_id: u32) -> Result<SeekOutcome, Error> {
        self.reader.seek_to(moof_offset);
        let Some((off, hdr)) = self.reader.read_box_header()? else {
            self.eof = true;
            return Ok(SeekOutcome::Done { landed_us: 0 });
        };
        if &hdr.box_type != b"moof" {
            self.eof = true;
            return Ok(SeekOutcome::Done { landed_us: 0 });
        }
        match self.try_load_moof(off, hdr, false)? {
            MoofLoad::Loaded => {}
            MoofLoad::Damaged | MoofLoad::Eof => {
                self.eof = true;
                return Ok(SeekOutcome::Done { landed_us: 0 });
            }
        }

        let primary_timescale = self
            .track_states
            .get(&primary_id)
            .map_or(1, |ts| ts.timescale);

        let mut landed_us = 0i64;
        for q in &self.track_queues {
            if let Some(first) = q.front()
                && first.track_id == primary_id
            {
                let kf = q.iter().find(|s| s.keyframe).unwrap_or(first);
                landed_us = ticks_to_us(kf.pts, primary_timescale);
                break;
            }
        }

        // Trim non-primary tracks to start at pts >= landed_us.
        for q in &mut self.track_queues {
            let Some(tid) = q.front().map(|s| s.track_id) else {
                continue;
            };
            if tid == primary_id {
                continue;
            }
            let ts_scale = self.track_states.get(&tid).map_or(1, |ts| ts.timescale);
            let min_pts = us_to_ticks_ceil(landed_us, ts_scale);
            while let Some(front) = q.front() {
                if front.pts < min_pts {
                    q.pop_front();
                } else {
                    break;
                }
            }
        }

        self.seek_floor = Some((primary_id, landed_us));
        Ok(SeekOutcome::Done { landed_us })
    }

    fn try_load_sidx(&mut self) -> Result<(), Error> {
        self.reader.seek_to(self.first_fragment_offset);
        for _ in 0..8 {
            let Some((box_offset, header)) = self.reader.read_box_header()? else {
                break;
            };
            if &header.box_type == b"sidx" {
                let Some(total) = header.total_size else {
                    break;
                };
                if total < header.header_size
                    || total - header.header_size > self.limits.max_box_size
                {
                    break;
                }
                let payload_len = (total - header.header_size) as usize;
                if let Some(payload) = self.reader.read_payload(payload_len)?
                    && let Ok(sidx) = parse_sidx(&payload, box_offset.saturating_add(total))
                {
                    self.sidx = Some(sidx);
                }
                break;
            }
            if &header.box_type == b"moof" {
                break;
            }
            match header.total_size {
                Some(total) if total >= header.header_size => {
                    if !self.reader.skip_forward(total - header.header_size)? {
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn try_load_mfra(&mut self) -> Result<(), Error> {
        let Some(file_size) = self.reader.size() else {
            return Ok(());
        };
        if file_size < 16 {
            return Ok(());
        }
        // Join the post-open pin, or refill the window if it expired.
        let tail_start = file_size.saturating_sub(MFRA_TAIL_BYTES);
        self.reader.emit_hint(TransportHint::WillRead {
            offset: tail_start,
            len: file_size - tail_start,
            priority: HintPriority::Now,
        });
        let mut tail16 = [0u8; 16];
        if !self
            .reader
            .read_exact_at_seekable(file_size - 16, &mut tail16)?
        {
            return Ok(());
        }
        let Some(mfra_size) = parse_mfro_tail(&tail16) else {
            return Ok(());
        };
        let mfra_size_u64 = u64::from(mfra_size);
        if mfra_size_u64 > file_size || mfra_size_u64 > self.limits.max_box_size {
            return Ok(());
        }
        let mfra_offset = file_size - mfra_size_u64;
        if mfra_offset < tail_start {
            self.reader.emit_hint(TransportHint::WillRead {
                offset: mfra_offset,
                len: tail_start - mfra_offset,
                priority: HintPriority::Now,
            });
        }
        let mut mfra_buf = Vec::new();
        mfra_buf
            .try_reserve_exact(mfra_size as usize)
            .map_err(|_| AllocError::OutOfMemory {
                requested: mfra_size as usize,
            })?;
        mfra_buf.resize(mfra_size as usize, 0);
        if !self
            .reader
            .read_exact_at_seekable(mfra_offset, &mut mfra_buf)?
        {
            return Ok(());
        }
        if let Some(hdr) = parse_box_header_slice(&mfra_buf, 0)
            && &hdr.box_type == b"mfra"
            && (hdr.header_size as usize) <= mfra_buf.len()
            && let Ok(tfras) = parse_mfra(&mfra_buf[hdr.header_size as usize..])
        {
            self.mfra = tfras;
        }
        Ok(())
    }

    fn advance_stbl(&mut self, id: u32) {
        if !self.stbl_done
            && let Some(ts) = self.track_states.get_mut(&id)
        {
            ts.stbl_cursor.advance(&ts.sample_table);
            if ts.stbl_cursor.needs_check() {
                self.playback.schedule(id);
            }
        }
    }

    /// Whether consecutive pending non-sync samples of this track reach a
    /// presentation timestamp satisfying `past`. Timestamps are in packet
    /// ticks, including edits and composition offsets. Never looks beyond
    /// this fragment or reads payload. A false result is inconclusive.
    pub fn fragment_non_sync_reaches(&self, track_id: u32, past: impl Fn(i64) -> bool) -> bool {
        if !self.stbl_done {
            return false;
        }
        // A second traf (even of this track) may win the offset merge.
        // Stop before it to preserve packet order and other-track filtering.
        let mut primary = None;
        let mut boundary = u64::MAX;
        for queue in &self.track_queues {
            let Some(front) = queue.front() else { continue };
            if front.track_id == track_id && primary.is_none() {
                primary = Some(queue);
            } else {
                boundary = boundary.min(front.pos);
            }
        }
        let Some(queue) = primary else { return false };
        let mut pos = self.reader.pos();
        for sample in queue {
            if sample.keyframe
                || sample.pos < pos
                || sample.pos >= boundary
                || sample.size as u64 > self.limits.max_packet_size
            {
                break;
            }
            if past(sample.pts) {
                return true;
            }
            pos = sample.pos.saturating_add(sample.size as u64);
        }
        false
    }

    /// Picks the next fragment sample across all per-track queues: preserves decode order
    /// within each track, and chooses across tracks by lowest file offset (rule `MP4-D09`).
    fn pop_next_fragment_sample(&mut self) -> Option<PlannedSample> {
        if let Some(sample) = self.pop_beside() {
            return Some(sample);
        }
        let mut best_idx: Option<usize> = None;
        let mut best_pos = u64::MAX;
        for (idx, q) in self.track_queues.iter().enumerate() {
            if let Some(front) = q.front()
                && front.pos < best_pos
            {
                best_pos = front.pos;
                best_idx = Some(idx);
            }
        }
        best_idx.and_then(|idx| self.track_queues[idx].pop_front())
    }

    fn min_pending_pos(&self) -> Option<u64> {
        let frag_min = self
            .track_queues
            .iter()
            .flat_map(|q| q.iter().map(|s| s.pos))
            .min();
        if self.stbl_done {
            return frag_min;
        }
        let stbl_min = self
            .track_states
            .values()
            .filter_map(|ts| ts.stbl_cursor.peek(&ts.sample_table, ts.edit_offset))
            .map(|s| s.pos)
            .min();
        match (frag_min, stbl_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Returns counts of automatic packet/timestamp repairs performed so far.
    #[must_use]
    pub fn repair_stats(&self) -> crate::RepairStats {
        crate::RepairStats {
            packets_sanitized: self.pending_keyframes.packets_sanitized(),
            pts_repaired: self
                .pts_repairers
                .iter()
                .map(|(_, r)| r.repaired_count())
                .sum(),
        }
    }

    /// Reads the next packet. Within each track, packets are always emitted in decode order.
    /// Returns `Ok(None)` at end of stream.
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        self.read_bounded(usize::MAX)
    }
    pub(crate) fn read_bounded(&mut self, budget: usize) -> Result<Option<Packet>, Error> {
        if self.pts_repairers.is_empty() {
            return self.read_one_bounded(budget);
        }
        loop {
            if let Some(packet) = self.pop_repaired(budget) {
                return Ok(packet);
            }
            match self.read_one_bounded(budget)? {
                Some(p) => {
                    if let Some((_, r)) = self
                        .pts_repairers
                        .iter_mut()
                        .find(|(id, _)| *id == p.track_id)
                    {
                        r.push(p);
                    } else {
                        return Ok(Some(p));
                    }
                }
                None => {
                    if self.reader.retry_sample.is_none() {
                        for (_, r) in &mut self.pts_repairers {
                            r.finish();
                        }
                        return Ok(self.pop_repaired(budget).flatten());
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// MP4-D59. The first packet whose time is settled, or `Some(None)` if it's above the budget.
    fn pop_repaired(&mut self, budget: usize) -> Option<Option<Packet>> {
        let (_, r) = self
            .pts_repairers
            .iter_mut()
            .find(|(_, r)| r.peek_ready().is_some())?;
        let fits = r.peek_ready()?.data.len() <= budget;
        Some(if fits { r.pop_ready() } else { None })
    }

    fn read_one_bounded(&mut self, budget: usize) -> Result<Option<Packet>, Error> {
        let mut packet = self.next_packet(budget)?;
        if let Some(p) = &mut packet {
            self.pending_keyframes
                .observe(&mut self.tracks, p, &mut self.allocator)?;
            if p.pts.is_some_and(|pts| pts < 0) {
                p.trim_start_samples = self.lead_in(p);
            }
        }
        Ok(packet)
    }
    /// MP4-D50. How many samples of a sound packet the edit list puts before the start of the film, at the decoded rate.
    fn lead_in(&self, p: &Packet) -> u32 {
        let Some(track) = self.tracks.iter().find(|t| t.id == p.track_id) else {
            return 0;
        };
        let (Some(audio), Some(pts)) = (track.codec.audio, p.pts) else {
            return 0;
        };
        let config = match track.codec.codec {
            huitzil_core::CodecId::Aac => track.codec.extradata.as_slice(),
            _ => &[],
        };
        let rate = crate::aac::output_rate(config)
            .or_else(|| crate::aac::lc_rate(config))
            .unwrap_or(audio.sample_rate);
        let ticks = pts.saturating_neg().min(p.duration).max(0);
        let samples = i128::from(ticks) * i128::from(track.time_base.num) * i128::from(rate)
            / i128::from(track.time_base.den.max(1));
        u32::try_from(samples).unwrap_or(u32::MAX)
    }

    fn next_packet(&mut self, budget: usize) -> Result<Option<Packet>, Error> {
        self.expected_seek = None;
        self.playback_index()?;
        loop {
            let next_sample = if let Some(sample) = self.reader.retry_sample.take() {
                Some(sample)
            } else if !self.stbl_done {
                self.prepare_playback()?;
                self.pop_next_stbl_sample()
            } else {
                self.pop_next_fragment_sample()
            };

            if let Some(sample) = next_sample {
                if self.reader.seekable() && self.ignored.contains(&sample.track_id) {
                    // MP4-D62. What waits for the next pictures would come much later otherwise.
                    let mut repairers = self.pts_repairers.iter_mut();
                    if let Some((_, r)) = repairers.find(|(id, _)| *id == sample.track_id) {
                        r.reset();
                    }
                    self.advance_stbl(sample.track_id);
                    self.reader.check_aborted()?;
                    continue;
                }
                if let Some((primary_id, floor_us)) = self.seek_floor
                    && sample.track_id != primary_id
                {
                    let ts_scale = self
                        .track_states
                        .get(&sample.track_id)
                        .map_or(1, |ts| ts.timescale);
                    if ticks_to_us(sample.pts, ts_scale) < floor_us {
                        if self.reader.seekable() {
                            self.advance_stbl(sample.track_id);
                        }
                        self.reader.check_aborted()?;
                        continue;
                    }
                }
                if (sample.size as u64) > self.limits.max_packet_size {
                    self.diagnostics.push(Diagnostic {
                        rule: "MP4-D02",
                        offset: sample.pos,
                        track: Some(sample.track_id),
                    });
                    if !self.stbl_done
                        && let Some(ts) = self.track_states.get_mut(&sample.track_id)
                        && ts.stbl_cursor.constant_size(&ts.sample_table)
                    {
                        ts.stbl_cursor.mark_exhausted();
                    } else if self.reader.seekable() {
                        self.advance_stbl(sample.track_id);
                    }
                    // Finish the skip before aborting, including on forward-only sources.
                    self.reader.check_aborted()?;
                    continue;
                }

                // Rule MP4-D20: stbl chunk/sample offset past known EOF.
                if !self.stbl_done
                    && let Some(file_size) = self.reader.size()
                    && sample.pos.saturating_add(sample.size as u64) > file_size
                {
                    self.diagnostics.push(Diagnostic {
                        rule: "MP4-D20",
                        offset: sample.pos,
                        track: Some(sample.track_id),
                    });
                    if let Some(ts) = self.track_states.get_mut(&sample.track_id) {
                        ts.stbl_cursor.mark_exhausted();
                    }
                    continue;
                }

                if sample.size > budget {
                    self.reader.retry_sample = Some(sample);
                    return Ok(None);
                }
                if self.reader.seekable() {
                    let mut buf = self.allocator.alloc(sample.size)?;
                    if !self
                        .reader
                        .read_exact_at_seekable(sample.pos, buf.as_mut_slice())
                        .inspect_err(|_| self.reader.retry_sample = Some(sample))?
                    {
                        self.diagnostics.push(Diagnostic {
                            rule: "MP4-D05",
                            offset: sample.pos,
                            track: Some(sample.track_id),
                        });
                        if !self.stbl_done {
                            if let Some(ts) = self.track_states.get_mut(&sample.track_id) {
                                ts.stbl_cursor.mark_exhausted();
                            }
                            continue;
                        }
                        self.track_queues.clear();
                        self.eof = true;
                        return Ok(None);
                    }
                    self.advance_stbl(sample.track_id);
                    self.record_payload_bytes_read(sample.size);
                    return Ok(Some(Packet {
                        side_data: Vec::new(),
                        track_id: sample.track_id,
                        pts: Some(sample.pts),
                        dts: Some(sample.dts),
                        duration: sample.duration,
                        keyframe: sample.keyframe,
                        pos: sample.pos,
                        data: buf,
                        trim_start_samples: 0,
                        trim_end_samples: 0,
                    }));
                }

                // Non-seekable forward-only path.
                if let Some(bytes) = self.beside.take(&sample) {
                    let data = self.allocator.alloc_copy(bytes)?;
                    self.record_payload_bytes_read(sample.size);
                    return Ok(Some(Packet {
                        side_data: Vec::new(),
                        track_id: sample.track_id,
                        pts: Some(sample.pts),
                        dts: Some(sample.dts),
                        duration: sample.duration,
                        keyframe: sample.keyframe,
                        pos: sample.pos,
                        data,
                        trim_start_samples: 0,
                        trim_end_samples: 0,
                    }));
                }
                let cur_pos = self.reader.pos();
                if sample.pos < cur_pos {
                    if let Some(bytes) = self.reorder_buf.get_slice(sample.pos, sample.size) {
                        let buf = self.allocator.alloc_copy(bytes)?;
                        if let Some(min_p) = self.min_pending_pos() {
                            self.reorder_buf.trim_before(min_p);
                        } else {
                            self.reorder_buf.clear();
                        }
                        self.record_payload_bytes_read(sample.size);
                        return Ok(Some(Packet {
                            side_data: Vec::new(),
                            track_id: sample.track_id,
                            pts: Some(sample.pts),
                            dts: Some(sample.dts),
                            duration: sample.duration,
                            keyframe: sample.keyframe,
                            pos: sample.pos,
                            data: buf,
                            trim_start_samples: 0,
                            trim_end_samples: 0,
                        }));
                    }
                    // Rule MP4-D14: sample was not retained (reorder buffer limit exceeded).
                    self.diagnostics.push(Diagnostic {
                        rule: "MP4-D14",
                        offset: sample.pos,
                        track: Some(sample.track_id),
                    });
                    continue;
                }

                let min_pending = self.min_pending_pos();
                let gap = sample.pos - cur_pos;
                if gap > 0 {
                    // An interrupted MP4-D14 discard must finish even if the
                    // remaining gap would now fit. Its diagnostic was already emitted.
                    let need_retain =
                        !self.reader.discard_gap && min_pending.is_some_and(|mp| mp < sample.pos);
                    if need_retain {
                        let keep_from = min_pending.unwrap().max(cur_pos);
                        if self.reorder_buf.is_empty() {
                            let skip_before = keep_from - cur_pos;
                            if skip_before > 0 && !self.skip_sample_gap(sample, skip_before)? {
                                self.diagnostics.push(Diagnostic {
                                    rule: "MP4-D05",
                                    offset: self.reader.pos(),
                                    track: Some(sample.track_id),
                                });
                                self.track_queues.clear();
                                self.reorder_buf.clear();
                                self.eof = true;
                                return Ok(None);
                            }
                            self.reorder_buf.base_offset = self.reader.pos();
                        } else if self.reorder_buf.end_offset() < cur_pos {
                            self.reorder_buf.clear();
                            self.reorder_buf.base_offset = cur_pos;
                        }
                        let to_buffer = sample.pos - self.reader.pos();
                        let new_len =
                            (self.reorder_buf.data.len() as u64).saturating_add(to_buffer);
                        if new_len <= self.limits.max_reorder_buffer {
                            let add = to_buffer as usize;
                            let old_len = self.reorder_buf.data.len();
                            self.reorder_buf
                                .data
                                .try_reserve_exact(add)
                                .map_err(|_| AllocError::OutOfMemory { requested: add })?;
                            self.reorder_buf.data.resize(old_len + add, 0);
                            if !self
                                .reader
                                .read_exact_or_eof(&mut self.reorder_buf.data[old_len..])
                                .inspect_err(|_| {
                                    self.reorder_buf.data.truncate(old_len);
                                    self.reader.retry_sample = Some(sample);
                                })?
                            {
                                self.diagnostics.push(Diagnostic {
                                    rule: "MP4-D05",
                                    offset: self.reader.pos(),
                                    track: Some(sample.track_id),
                                });
                                self.track_queues.clear();
                                self.reorder_buf.clear();
                                self.eof = true;
                                return Ok(None);
                            }
                        } else {
                            // Rule MP4-D14: reorder buffer limit exceeded; discard gap.
                            self.diagnostics.push(Diagnostic {
                                rule: "MP4-D14",
                                offset: self.reader.pos(),
                                track: Some(sample.track_id),
                            });
                            self.reader.discard_gap = true;
                            if !self.skip_sample_gap(sample, to_buffer)? {
                                self.diagnostics.push(Diagnostic {
                                    rule: "MP4-D05",
                                    offset: self.reader.pos(),
                                    track: Some(sample.track_id),
                                });
                                self.track_queues.clear();
                                self.reorder_buf.clear();
                                self.eof = true;
                                return Ok(None);
                            }
                        }
                    } else if !self.skip_sample_gap(sample, gap)? {
                        // Rule MP4-D05: stream truncated mid-sample/gap.
                        self.diagnostics.push(Diagnostic {
                            rule: "MP4-D05",
                            offset: self.reader.pos(),
                            track: Some(sample.track_id),
                        });
                        self.track_queues.clear();
                        self.reorder_buf.clear();
                        self.eof = true;
                        return Ok(None);
                    }
                }

                let mut buf = self.allocator.alloc(sample.size)?;
                if !self
                    .reader
                    .read_exact_or_eof(buf.as_mut_slice())
                    .inspect_err(|_| self.reader.retry_sample = Some(sample))?
                {
                    // Rule MP4-D05: stream truncated mid-sample.
                    self.diagnostics.push(Diagnostic {
                        rule: "MP4-D05",
                        offset: self.reader.pos(),
                        track: Some(sample.track_id),
                    });
                    self.track_queues.clear();
                    self.reorder_buf.clear();
                    self.eof = true;
                    return Ok(None);
                }

                if let Some(min_p) = self.min_pending_pos() {
                    self.reorder_buf.trim_before(min_p);
                } else {
                    self.reorder_buf.clear();
                }

                self.record_payload_bytes_read(sample.size);
                return Ok(Some(Packet {
                    side_data: Vec::new(),
                    track_id: sample.track_id,
                    pts: Some(sample.pts),
                    dts: Some(sample.dts),
                    duration: sample.duration,
                    keyframe: sample.keyframe,
                    pos: sample.pos,
                    data: buf,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                }));
            }

            if self.eof {
                return Ok(None);
            }

            if !self.load_next_fragment()? {
                self.eof = true;
                return Ok(None);
            }
        }
    }

    fn skip_sample_gap(&mut self, sample: PlannedSample, count: u64) -> Result<bool, Error> {
        let complete = self
            .reader
            .skip_forward(count)
            .inspect_err(|_| self.reader.retry_sample = Some(sample))?;
        self.reader.discard_gap = false;
        Ok(complete)
    }

    // MP4-D03: preserve printable extensions, but don't trust arbitrary bytes
    // as a skip distance. A final mdat can legitimately be cut short.
    fn damaged_top_level(&self, offset: u64, h: &BoxHeader) -> bool {
        let known = matches!(
            &h.box_type,
            b"ftyp"
                | b"styp"
                | b"moov"
                | b"mdat"
                | b"free"
                | b"skip"
                | b"wide"
                | b"sidx"
                | b"ssix"
                | b"emsg"
                | b"prft"
                | b"pdin"
                | b"meta"
                | b"mfra"
                | b"uuid"
                | b"udta"
                | b"pssh"
                | b"imda"
                | b"otyp"
                | b"bloc"
        );
        let Some(size) = h.total_size else {
            return !known;
        };
        size < h.header_size
            || (!known
                && (size > self.limits.max_box_size
                    || !h.box_type.iter().all(|b| (32..=126).contains(b))))
            || (&h.box_type != b"mdat"
                && self
                    .reader
                    .size()
                    .is_some_and(|end| size > end.saturating_sub(offset)))
    }

    /// Scans top-level boxes until the next valid `moof` fragment is loaded into `track_queues`.
    fn load_next_fragment(&mut self) -> Result<bool, Error> {
        if self.reader.resync_remaining.is_some() {
            return self.resync_to_next_moof();
        }
        if !self.leave_beside()? {
            return Ok(false);
        }
        loop {
            let (box_offset, header) = if let Some(saved) = self.reader.retry_box.take() {
                saved
            } else if let Some(next) = self.reader.read_box_header()? {
                next
            } else {
                return Ok(false);
            };

            if &header.box_type == b"moof" {
                match self
                    .try_load_moof(box_offset, header, true)
                    .inspect_err(|err| {
                        if matches!(err, Error::Io(_)) {
                            self.reader.retry_box = Some((box_offset, header));
                        }
                    })? {
                    MoofLoad::Loaded => return Ok(true),
                    MoofLoad::Eof => return Ok(false),
                    MoofLoad::Damaged => {
                        if self.resync_to_next_moof()? {
                            return Ok(true);
                        }
                        return Ok(false);
                    }
                }
            }

            if self.damaged_top_level(box_offset, &header) {
                self.diagnostics.push(Diagnostic {
                    rule: "MP4-D03",
                    offset: box_offset,
                    track: None,
                });
                return self.resync_to_next_moof();
            }
            let Some(total) = header.total_size else {
                return Ok(false);
            };
            let remaining = total - (self.reader.pos() - box_offset);
            if !self.reader.skip_forward(remaining).inspect_err(|_| {
                self.reader.retry_box = Some((box_offset, header));
            })? {
                return Ok(false);
            }
        }
    }

    fn try_load_moof(
        &mut self,
        moof_offset: u64,
        header: BoxHeader,
        emit_hints: bool,
    ) -> Result<MoofLoad, Error> {
        let Some(total_size) = header.total_size else {
            // Rule MP4-D01: moof with size == 0 or invalid size.
            self.diagnostics.push(Diagnostic {
                rule: "MP4-D01",
                offset: moof_offset,
                track: None,
            });
            return Ok(MoofLoad::Damaged);
        };
        if total_size < header.header_size
            || total_size - header.header_size > self.limits.max_box_size
        {
            // Rule MP4-D01: moof box size invalid or exceeds max_box_size.
            self.diagnostics.push(Diagnostic {
                rule: "MP4-D01",
                offset: moof_offset,
                track: None,
            });
            return Ok(MoofLoad::Damaged);
        }
        let payload_len = (total_size - header.header_size) as usize;
        let Some(payload) = self.reader.read_payload(payload_len)? else {
            // Rule MP4-D05: truncated moof at EOF.
            self.diagnostics.push(Diagnostic {
                rule: "MP4-D05",
                offset: moof_offset,
                track: None,
            });
            return Ok(MoofLoad::Eof);
        };

        let moof = match parse_moof(&payload, &self.limits) {
            Ok(m) => m,
            Err(_) => {
                // Rule MP4-D02: malformed moof/traf/trun structure.
                self.diagnostics.push(Diagnostic {
                    rule: "MP4-D02",
                    offset: moof_offset,
                    track: None,
                });
                return Ok(MoofLoad::Damaged);
            }
        };

        // The following mdat header is part of the same transaction.
        match self.accept_parsed_moof(moof_offset, moof, emit_hints) {
            Err(err @ Error::Io(_)) => {
                self.reader.replay(&payload)?;
                Err(err)
            }
            result => result,
        }
    }

    fn accept_parsed_moof(
        &mut self,
        moof_offset: u64,
        moof: MoofData,
        emit_hints: bool,
    ) -> Result<MoofLoad, Error> {
        let current_pos = self.reader.pos();
        let seekable = self.reader.seekable();
        let mut per_traf_queues: Vec<VecDeque<PlannedSample>> = Vec::new();
        let mut prev_traf_end: Option<u64> = None;
        let mut any_forward_sample = false;
        let mut max_forward_sample_end = 0u64;

        for traf in &moof.trafs {
            let track_id = traf.tfhd.track_id;
            let Some(ts) = self.track_states.get(&track_id) else {
                continue;
            };
            let trex = ts.trex;
            let default_dur = traf
                .tfhd
                .default_sample_duration
                .or_else(|| trex.map(|t| t.default_sample_duration))
                .unwrap_or(0);
            let default_size = traf
                .tfhd
                .default_sample_size
                .or_else(|| trex.map(|t| t.default_sample_size))
                .unwrap_or(0);
            let default_flags = traf
                .tfhd
                .default_sample_flags
                .or_else(|| trex.map(|t| t.default_sample_flags))
                .unwrap_or(0);

            // Rule MP4-D06: explicit base_data_offset wins; else if default_base_is_moof,
            // use moof_offset; else first traf uses moof_offset and subsequent trafs chain
            // from the end of the previous traf's data.
            let base_offset = if let Some(bdo) = traf.tfhd.base_data_offset {
                bdo
            } else if traf.tfhd.default_base_is_moof {
                moof_offset
            } else {
                prev_traf_end.unwrap_or(moof_offset)
            };

            // Rule MP4-D07: if tfdt is absent, continue from the track's running decode time.
            let mut dts_raw = traf.base_media_decode_time.unwrap_or(ts.next_decode_time);
            let mut running_offset = base_offset;
            let mut queue: VecDeque<PlannedSample> = VecDeque::new();

            for trun in &traf.truns {
                if let Some(data_offset) = trun.data_offset {
                    let Some(off) = base_offset.checked_add_signed(i64::from(data_offset)) else {
                        self.diagnostics.push(Diagnostic {
                            rule: "MP4-D02",
                            offset: moof_offset,
                            track: Some(track_id),
                        });
                        return Ok(MoofLoad::Damaged);
                    };
                    running_offset = off;
                }

                // Rule MP4-D13: for trun version 1 with negative composition_time_offset,
                // shift pts by -min_cto so negative cto cancels the elst media_time shift.
                let cto_shift = if trun.version == 1 {
                    let min_cto = trun
                        .samples
                        .iter()
                        .map(|s| s.composition_time_offset)
                        .min()
                        .unwrap_or(0);
                    if min_cto < 0 { -min_cto } else { 0 }
                } else {
                    0
                };

                for (idx, s) in trun.samples.iter().enumerate() {
                    let dur = s.duration.unwrap_or(default_dur);
                    let size = s.size.unwrap_or(default_size);
                    if u64::from(size) > self.limits.max_packet_size {
                        self.diagnostics.push(Diagnostic {
                            rule: "MP4-D02",
                            offset: moof_offset,
                            track: Some(track_id),
                        });
                        return Ok(MoofLoad::Damaged);
                    }
                    let flags = if idx == 0 {
                        trun.first_sample_flags.or(s.flags).unwrap_or(default_flags)
                    } else {
                        s.flags.unwrap_or(default_flags)
                    };

                    // Rule MP4-D08: keyframe is true when sample_is_non_sync_sample (bit 16) is 0.
                    let keyframe = match ts.kind {
                        TrackKind::Audio => ((flags >> 16) & 1) == 0,
                        _ => ((flags >> 16) & 1) == 0,
                    };

                    if !seekable && running_offset < current_pos {
                        // Rule MP4-D11: sample offset points before current forward position.
                        self.diagnostics.push(Diagnostic {
                            rule: "MP4-D11",
                            offset: moof_offset,
                            track: Some(track_id),
                        });
                        return Ok(MoofLoad::Damaged);
                    }

                    if running_offset >= current_pos {
                        any_forward_sample = true;
                        let sample_end = running_offset.saturating_add(u64::from(size));
                        if sample_end > max_forward_sample_end {
                            max_forward_sample_end = sample_end;
                        }
                    }

                    let dts = (dts_raw as i64).saturating_add(ts.edit_offset);
                    let pts = dts
                        .saturating_add(s.composition_time_offset)
                        .saturating_add(cto_shift);

                    let sample = PlannedSample {
                        track_id,
                        pos: running_offset,
                        size: size as usize,
                        dts,
                        pts,
                        duration: i64::from(dur),
                        keyframe,
                    };
                    let most = ts.sample_table.joined_bytes as usize;
                    if !queue.back_mut().is_some_and(|last| last.join(sample, most)) {
                        queue.push_back(sample);
                    }

                    running_offset = running_offset.saturating_add(u64::from(size));
                    dts_raw = dts_raw.saturating_add(u64::from(dur));
                }
            }
            if !queue.is_empty() {
                per_traf_queues.push(queue);
            }
            prev_traf_end = Some(running_offset);
        }

        // Verify the following mdat box header when samples lie in it (at or after current_pos).
        let mut loaded_mdat_end: Option<u64> = None;
        if any_forward_sample {
            let Some((mdat_offset, mdat_hdr)) = self.reader.read_box_header()? else {
                self.diagnostics.push(Diagnostic {
                    rule: "MP4-D05",
                    offset: self.reader.pos(),
                    track: None,
                });
                return Ok(MoofLoad::Eof);
            };
            if &mdat_hdr.box_type != b"mdat"
                && &mdat_hdr.box_type != b"moof"
                && self.damaged_top_level(mdat_offset, &mdat_hdr)
            {
                self.diagnostics.push(Diagnostic {
                    rule: "MP4-D03",
                    offset: mdat_offset,
                    track: None,
                });
                return Ok(MoofLoad::Damaged);
            }
            if &mdat_hdr.box_type == b"mdat"
                && let Some(total) = mdat_hdr.total_size
            {
                if total < mdat_hdr.header_size {
                    // Rule MP4-D03: corrupt mdat box size.
                    self.diagnostics.push(Diagnostic {
                        rule: "MP4-D03",
                        offset: mdat_offset,
                        track: None,
                    });
                    return Ok(MoofLoad::Damaged);
                }
                let mdat_end = mdat_offset.saturating_add(total);
                if max_forward_sample_end > mdat_end {
                    // Rule MP4-D03: mdat size is smaller than the samples declared by moof.
                    self.diagnostics.push(Diagnostic {
                        rule: "MP4-D03",
                        offset: mdat_offset,
                        track: None,
                    });
                    return Ok(MoofLoad::Damaged);
                }
                loaded_mdat_end = Some(mdat_end);
                if seekable {
                    let _ = self.reader.skip_forward(total - mdat_hdr.header_size)?;
                }
            }
        }

        // Commit per-track running decode times only after fragment validation succeeds.
        for traf in &moof.trafs {
            if let Some(ts) = self.track_states.get_mut(&traf.tfhd.track_id) {
                let default_dur = traf
                    .tfhd
                    .default_sample_duration
                    .or_else(|| ts.trex.map(|t| t.default_sample_duration))
                    .unwrap_or(0);
                let mut dts_raw = traf.base_media_decode_time.unwrap_or(ts.next_decode_time);
                for trun in &traf.truns {
                    for s in &trun.samples {
                        dts_raw =
                            dts_raw.saturating_add(u64::from(s.duration.unwrap_or(default_dur)));
                    }
                }
                ts.next_decode_time = dts_raw;
            }
        }

        self.seek_history.moof_size = current_pos.saturating_sub(moof_offset);
        if let Some(id) = self.primary_track_id() {
            for q in &per_traf_queues {
                if q.front().is_some_and(|s| s.track_id == id) {
                    for sample in q.iter().filter(|s| s.keyframe) {
                        self.seek_history.observe(sample.pts);
                        self.seek_history.key_extent = sample
                            .pos
                            .saturating_add(sample.size as u64)
                            .saturating_sub(current_pos);
                    }
                }
            }
        }
        self.track_queues = per_traf_queues;
        self.last_good_seq = Some(moof.sequence_number);
        self.current_mdat_end = loaded_mdat_end;
        self.plan_beside();

        if emit_hints {
            // Rule MP4-D26: WillRead(Now) for the first fragment, or WillRead(Soon)
            // at most once per 1 MiB of progress.
            if !self.initial_will_read_emitted {
                self.emit_fragment_will_read(HintPriority::Now);
            } else if self.bytes_since_will_read >= WILL_READ_PROGRESS_BYTES {
                self.emit_fragment_will_read(HintPriority::Soon);
            }
        }

        Ok(MoofLoad::Loaded)
    }

    /// Scans forward for the next `moof` box header with a plausible `mfhd` sequence number
    /// (rule `MP4-D10`).
    fn resync_to_next_moof(&mut self) -> Result<bool, Error> {
        while let Some((offset, moof)) = self.reader.scan_moof(&self.limits)? {
            if self
                .last_good_seq
                .is_some_and(|last| moof.sequence_number <= last)
            {
                continue;
            }
            match self.accept_parsed_moof(offset, moof, true) {
                Ok(MoofLoad::Loaded) => {
                    self.reader.resync_remaining = None;
                    self.diagnostics.push(Diagnostic {
                        rule: "MP4-D10",
                        offset,
                        track: None,
                    });
                    return Ok(true);
                }
                Ok(_) => continue,
                Err(err) => {
                    // Replay the candidate and partial following header on retry.
                    self.reader.buf_pos = (offset - self.reader.buf_offset) as usize;
                    self.reader.pos = offset;
                    if let Some(left) = &mut self.reader.resync_remaining {
                        *left += 8;
                    }
                    return Err(err);
                }
            }
        }
        Ok(false)
    }
}

enum MoofLoad {
    Loaded,
    Damaged,
    Eof,
}

fn clamp_hint_range(offset: u64, len: u64, size: Option<u64>) -> Option<u64> {
    if len == 0 {
        return None;
    }
    let clamped = match size {
        Some(sz) => {
            if offset >= sz {
                return None;
            }
            len.min(sz - offset)
        }
        None => len,
    };
    (clamped > 0).then_some(clamped)
}

fn ticks_to_us(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    crate::sat_i64((i128::from(ticks) * 1_000_000) / i128::from(timescale))
}

fn us_to_ticks_floor(us: i64, timescale: u32) -> i64 {
    crate::sat_i64((i128::from(us) * i128::from(timescale)).div_euclid(1_000_000))
}

fn us_to_ticks_ceil(us: i64, timescale: u32) -> i64 {
    let prod = i128::from(us) * i128::from(timescale);
    if prod >= 0 {
        crate::sat_i64((prod + 999_999) / 1_000_000)
    } else {
        crate::sat_i64(prod / 1_000_000)
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    #[test]
    fn conversions_preserve_rounding_and_saturate() {
        for x in [i64::MIN, i64::MAX] {
            assert_eq!(ticks_to_us(x, 1), x);
            assert_eq!(us_to_ticks_floor(x, u32::MAX), x);
            assert_eq!(us_to_ticks_ceil(x, u32::MAX), x);
        }
        assert_eq!(ticks_to_us(3, 2), 1_500_000);
        assert_eq!(ticks_to_us(3, 0), 0);
        for (us, floor, ceil) in [(-1, -1, 0), (1, 0, 1)] {
            assert_eq!(us_to_ticks_floor(us, 1), floor);
            assert_eq!(us_to_ticks_ceil(us, 1), ceil);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_isobmff_ticks_to_us() {
        let ticks: i64 = kani::any();
        let scale: u32 = kani::any();
        let us = ticks_to_us(ticks, scale);
        if scale == 0 {
            assert_eq!(us, 0);
        }
        let _ = us_to_ticks_floor(ticks, scale);
        let _ = us_to_ticks_ceil(ticks, scale);

        kani::assume(
            (i64::MAX / 2 - 8..=i64::MAX / 2 + 8).contains(&ticks)
                || (i64::MIN / 2 - 8..=i64::MIN / 2 + 8).contains(&ticks),
        );
        // Exercise both doubling boundaries without symbolic 128-bit division.
        check(ticks, 0);
        check(ticks, 500_000);
        check(ticks, 2_000_000);
    }

    fn check(ticks: i64, timescale: u32) {
        let x = i128::from(ticks);
        let scale = i128::from(timescale);
        let expected = if timescale == 0 {
            0
        } else {
            (x * 1_000_000 / scale).clamp(i64::MIN.into(), i64::MAX.into()) as i64
        };
        assert_eq!(ticks_to_us(ticks, timescale), expected);
        let prod = x * scale;
        assert_eq!(
            us_to_ticks_floor(ticks, timescale),
            prod.div_euclid(1_000_000)
                .clamp(i64::MIN.into(), i64::MAX.into()) as i64
        );
        let ceil = if prod >= 0 {
            ((prod + 999_999) / 1_000_000).clamp(i64::MIN.into(), i64::MAX.into()) as i64
        } else {
            (prod / 1_000_000).clamp(i64::MIN.into(), i64::MAX.into()) as i64
        };
        assert_eq!(us_to_ticks_ceil(ticks, timescale), ceil);
    }
}

// MP4-D30. Check the starts of all frames, ignoring possible final padding.
#[cfg(test)]
fn sample_rate_from_runs(
    scale: u32,
    runs: &[stbl::SttsEntry],
    default: Option<u32>,
) -> Option<huitzil_core::Rational> {
    rate_from_entries(scale, runs.iter().copied(), default)
}

fn rate_from_entries(
    scale: u32,
    runs: impl Iterator<Item = stbl::SttsEntry> + Clone,
    default: Option<u32>,
) -> Option<huitzil_core::Rational> {
    if scale == 0 {
        return None;
    }
    let mut counts = HashMap::new();
    let mut samples = 0u128;
    for run in runs.clone().filter(|r| r.count > 0) {
        let count = u128::from(run.count);
        samples = samples.checked_add(count)?;
        if run.delta > 0 {
            let n = counts.entry(run.delta).or_insert(0u128);
            *n = n.checked_add(count)?;
        }
    }
    if samples == 0 {
        // A fragment default alone provides no evidence of quantization.
        let delta = default.filter(|&d| d > 0)?;
        return crate::best_rate(|num, den| {
            let error = (u128::from(delta) * num).abs_diff(u128::from(scale) * den);
            (error < num).then_some(error)
        })
        .or_else(|| crate::reduced_rate(scale, delta.into()));
    }

    // Use exactly the same prefix for the clock unit and the fit.
    let tested = samples.saturating_sub(1).max(1);
    let prefix = || {
        runs.clone()
            .filter(|r| r.count > 0)
            .scan(tested, |left, run| {
                let count = (*left).min(u128::from(run.count));
                *left -= count;
                (count > 0).then_some((count, run.delta))
            })
    };
    // A constant duration gives no evidence of a coarser clock.
    let mut positive = prefix()
        .map(|(_, delta)| u64::from(delta))
        .filter(|&d| d > 0);
    let first = positive.next().unwrap_or(0);
    let unit = match positive.find(|&d| d != first) {
        Some(second) => positive.fold(crate::gcd_u64(first, second), crate::gcd_u64),
        None => 1,
    };
    crate::best_rate(|num, den| {
        let period = u128::from(scale) * den;
        let limit = u128::from(unit) * num;
        let mut actual = 0u128;
        let mut expected = 0u128;
        let mut worst = 0;
        // Signed deviation is linear within each run. Its start was
        // checked at the previous end (the first starts at zero).
        for (count, delta) in prefix() {
            let step = u128::from(delta) * num;
            actual = actual.checked_add(count.checked_mul(step)?)?;
            expected = expected.checked_add(count.checked_mul(period)?)?;
            worst = worst.max(actual.abs_diff(expected));
            if worst > limit {
                return None;
            }
        }
        Some(worst)
    })
    .or_else(|| {
        let (delta, _) = counts
            .into_iter()
            .max_by_key(|&(d, n)| (n, std::cmp::Reverse(d)))?;
        crate::reduced_rate(scale, delta.into())
    })
}

#[test]
fn modal_video_rate() {
    use stbl::SttsEntry as Run;
    let runs = [
        Run { count: 3, delta: 7 },
        Run { count: 4, delta: 8 },
        Run { count: 2, delta: 7 },
    ];
    assert_eq!(
        sample_rate_from_runs(100, &runs, Some(1)),
        Some(huitzil_core::Rational::new(100, 7))
    );
    assert_eq!(
        sample_rate_from_runs(1_000_000, &[], Some(41708)),
        Some(huitzil_core::Rational::new(24000, 1001))
    );
    assert_eq!(sample_rate_from_runs(0, &[], Some(1)), None);
}

#[test]
fn average_video_rate() {
    use huitzil_core::Rational;
    use stbl::SttsEntry as Run;
    let run = |count, delta| Run { count, delta };
    let rate = |scale, runs: &[Run]| sample_rate_from_runs(scale, runs, None);
    let thirty = Some(Rational::new(30, 1));
    let jitter = [run(2, 528), run(1, 544)].repeat(200);
    assert_eq!(rate(16000, &jitter), thirty);
    assert_eq!(
        rate(90000, &[run(2, 2970), run(1, 3060)].repeat(200)),
        thirty
    );
    // Final padding cannot establish a second distinct tested duration.
    let exact = Some(Rational::new(1000, 33));
    assert_eq!(rate(16000, &[run(2, 528), run(1, 90001)]), exact);
    assert_eq!(rate(16000, &[run(2, 528), run(1, 90000)]), exact);
    assert_eq!(rate(16000, &[run(50, 528)]), exact);
    assert_eq!(rate(1000, &[run(50, 40)]), Some(Rational::new(25, 1)));
    assert_eq!(
        rate(90000, &[run(50, 3003)]),
        Some(Rational::new(30000, 1001))
    );
    // Round cumulative milliseconds, not each frame. The 24-frame
    // cycle contains seventeen 42 ms and seven 41 ms durations.
    let ms = |n: u32| (n * 1001 + 12) / 24;
    for factor in [1, 90] {
        let film: Vec<_> = (0..600)
            .map(|n| run(1, (ms(n + 1) - ms(n)) * factor))
            .collect();
        assert_eq!(rate(1000 * factor, &film), Some(Rational::new(24000, 1001)));
    }
    assert_eq!(rate(90000, &[run(50, 9000)]), Some(Rational::new(10, 1)));
    assert_eq!(rate(90000, &[run(5, 3000)]), thirty);
    assert_eq!(
        sample_rate_from_runs(90000, &[], Some(9000)),
        Some(Rational::new(10, 1))
    );
    assert_eq!(
        sample_rate_from_runs(90000, &[], Some(3001)),
        Some(Rational::new(90000, 3001))
    );
    // Run order matters: after 400 short samples the timeline is 2133 ticks early.
    assert_eq!(
        rate(16000, &[run(400, 528), run(200, 544)]),
        Some(Rational::new(1000, 33))
    );
    assert_eq!(rate(1000, &[run(2, 33), run(1, 34)].repeat(200)), thirty);
    assert_eq!(rate(1000, &[run(1, 33)]), thirty);
    assert_eq!(
        rate(90000, &[run(300, 2000), run(300, 4006)]),
        Some(Rational::new(45, 1))
    );
    assert_eq!(
        rate(60000, &[run(50, 1001)]),
        Some(Rational::new(60000, 1001))
    );
    assert_eq!(rate(90000, &[run(50, 750)]), Some(Rational::new(120, 1)));
    for scale in [48000, 120000] {
        assert_eq!(
            rate(scale, &[run(50, 1001)]),
            Some(Rational::new(scale, 1001))
        );
    }
    assert_eq!(sample_rate_from_runs(1000, &[run(0, 1)], Some(33)), thirty);
    assert_eq!(sample_rate_from_runs(1000, &[], Some(0)), None);
    let ntsc = [run(1, 3753), run(3, 3754)].repeat(100);
    assert_eq!(rate(90000, &ntsc), Some(Rational::new(24000, 1001)));
    assert_eq!(rate(90000, &[run(100, 3000)]), thirty);
    assert_eq!(
        rate(90000, &[run(10, 1000), run(10, 3000)]),
        Some(Rational::new(90, 1))
    );
    assert_eq!(rate(90000, &[run(1, 3000)]), thirty);
    assert_eq!(
        rate(90000, &[run(100, 3000), run(1, 90000), run(0, 1)]),
        thirty
    );
    assert_eq!(
        rate(u32::MAX, &[run(u32::MAX, u32::MAX); 3]),
        Some(Rational::new(1, 1))
    );
}
