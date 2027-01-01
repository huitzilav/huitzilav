// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! Shared harness: control header, in-memory `ByteSource`, and the demuxer driver.

pub mod sound;

use std::cell::Cell;
use std::rc::Rc;

use huitzil_container::{SeekOutcome, Timeline};
use huitzil_core::{ByteSource, IoError, Limits, Packet};

/// Number of control bytes at the start of every demuxer input.
pub const CONTROL_LEN: usize = 8;

/// Packets read before the first seek, and after each seek.
const MAX_PACKETS_FIRST: usize = 20_000;
const MAX_PACKETS_AFTER_SEEK: usize = 500;
/// Copies of the data a source with control bit 7 pretends to hold.
const REPEATS: usize = 16;
/// Failed calls tolerated per reading pass; a host may retry after an error.
const MAX_ERRORS: usize = 8;

/// Host behaviour chosen by the first [`CONTROL_LEN`] input bytes. All zeroes is a plain
/// seekable source with full reads and a known size.
///
/// - byte 0: bit 0 forward-only, bit 1 size unknown, bit 2 claimed size larger than the data
///   (with bit 1: smaller),
///   bit 3 occasional `Interrupted`, bit 4 short reads, bit 5 interrupts also during `open`,
///   bit 6 (HLS) the last part is the reloaded playlist, (files through the C interface) sound is decoded,
///   bit 7 the data repeats [`REPEATS`] times
///   (long files take other seek paths, such as the MPEG-TS bisection)
/// - byte 1: short reads return at most this many bytes plus one
/// - byte 2: every (n + 2)th read is interrupted
/// - byte 3: number of seeks (modulo 5); the quotient (modulo 4) picks the expected start
///   position: unknown, zero, the first seek target, or a wrong position
/// - bytes 4..8: seek target selectors
#[derive(Debug, Clone, Copy)]
pub struct Control([u8; CONTROL_LEN]);

impl Control {
    pub fn split(input: &[u8]) -> Option<(Self, &[u8])> {
        let (head, rest) = input.split_first_chunk::<CONTROL_LEN>()?;
        Some((Self(*head), rest))
    }

    fn flag(&self, bit: u8) -> bool {
        self.0[0] & (1 << bit) != 0
    }

    pub fn has_reload(&self) -> bool {
        self.flag(6)
    }

    /// The same bit, for files.
    pub fn decodes_sound(&self) -> bool {
        self.flag(6)
    }

    pub fn repeats(&self) -> usize {
        if self.flag(7) { REPEATS } else { 1 }
    }

    pub fn seek_targets(&self) -> impl Iterator<Item = i64> {
        let control = *self;
        (0..usize::from(self.0[3] % 5)).map(move |i| control.target(i))
    }

    /// Seek count and hint repeat every 20 values. Use the spare quotient
    /// without moving the payload or changing either existing choice.
    pub fn seek_tolerance_us(&self) -> u64 {
        match self.0[3] / 20 {
            1 => 1_000_000,
            2 => u64::MAX,
            _ => 0,
        }
    }

    /// HLS-D29. Reuse the four target selectors and the hint byte for up to five seeks.
    pub fn hls_tolerances(&self) -> [u64; 5] {
        std::array::from_fn(|i| match self.0[3 + i] % 4 {
            0 => self.seek_tolerance_us(),
            1 => 0,
            2 => 1_000_000,
            _ => u64::MAX,
        })
    }

    /// The start position the host announces at open, if any.
    pub fn start_hint(&self) -> Option<i64> {
        match self.0[3] / 5 % 4 {
            0 => None,
            1 => Some(0),
            2 => Some(self.target(0)),
            _ => Some(self.target(3).saturating_add(1)),
        }
    }

    /// A host that announced a resume position seeks before it reads anything.
    pub fn seeks_first(&self) -> bool {
        self.0[3] % 5 > 0 && self.start_hint().is_some_and(|t| t > 0)
    }

    /// Whether reads can fail, which makes two runs over the same data differ.
    pub fn interrupts(&self) -> bool {
        self.flag(3)
    }

    fn target(&self, i: usize) -> i64 {
        match self.0[4 + i] {
            255 => i64::MAX,
            254 => i64::MIN,
            253 => -1,
            252 => i64::MAX / 1_000,
            251 => 3_600_000_000,
            // 0..=2.5 s, the span of the seed fixtures is a few seconds.
            n @ 0..=125 => i64::from(n) * 20_000,
            n => i64::from(n - 125) * 500_000,
        }
    }
}

/// State shared by all sources of one run, so interrupts keep their rhythm across segments.
#[derive(Debug, Clone)]
pub struct Host {
    control: Control,
    reads: Rc<Cell<u32>>,
    opened: Rc<Cell<bool>>,
}

impl Host {
    pub fn new(control: Control) -> Self {
        Self {
            control,
            reads: Rc::new(Cell::new(0)),
            opened: Rc::new(Cell::new(false)),
        }
    }

    pub fn set_opened(&self) {
        self.opened.set(true);
    }

    pub fn source(&self, data: Rc<[u8]>) -> MemSource {
        MemSource {
            host: self.clone(),
            data,
            repeats: self.control.repeats(),
            consumed: 0,
        }
    }

    /// Data that never repeats, such as a playlist: with control bit 7 only its segments are long.
    pub fn source_once(&self, data: Rc<[u8]>) -> MemSource {
        MemSource {
            repeats: 1,
            ..self.source(data)
        }
    }

    fn interrupt_now(&self) -> bool {
        if !self.control.flag(3) || !(self.opened.get() || self.control.flag(5)) {
            return false;
        }
        let n = self.reads.get().wrapping_add(1);
        self.reads.set(n);
        n.is_multiple_of(u32::from(self.control.0[2]) + 2)
    }
}

/// In-memory [`ByteSource`] that also checks the forward-only contract.
#[derive(Debug)]
pub struct MemSource {
    host: Host,
    data: Rc<[u8]>,
    repeats: usize,
    consumed: u64,
}

impl MemSource {
    fn actual_len(&self) -> u64 {
        (self.data.len() * self.repeats) as u64
    }
}

impl ByteSource for MemSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable() {
            assert!(
                offset >= self.consumed,
                "backward read on a forward-only source: {offset} < {}",
                self.consumed
            );
        }
        if self.host.interrupt_now() {
            return Err(IoError::Interrupted);
        }
        if self.data.is_empty() || offset >= self.actual_len() {
            return Ok(0);
        }
        let in_copy = (offset % self.data.len() as u64) as usize;
        let avail = &self.data[in_copy..];
        let mut n = buf.len().min(avail.len());
        if self.host.control.flag(4) {
            n = n.min(usize::from(self.host.control.0[1]) + 1);
        }
        buf[..n].copy_from_slice(&avail[..n]);
        self.consumed = offset + n as u64;
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        let len = self.actual_len();
        match (self.host.control.flag(1), self.host.control.flag(2)) {
            (false, false) => Some(len),
            (false, true) => Some(len * 2 + 1_000),
            (true, false) => None,
            (true, true) => Some(len / 3),
        }
    }

    fn seekable(&self) -> bool {
        !self.host.control.flag(0)
    }
}

/// Separates the parts of an HLS input: the playlist, the segments, and with control bit 6 the
/// reloaded playlist.
const SEPARATOR: &[u8] = b"\xFFSEG\xFF";

/// An HLS input split into its parts.
#[derive(Debug)]
pub struct HlsParts {
    pub playlist: Vec<u8>,
    pub segments: Vec<Rc<[u8]>>,
    pub reload: Option<Vec<u8>>,
}

impl HlsParts {
    /// `None` if the input has a single part.
    pub fn split(mut rest: &[u8], control: Control) -> Option<Self> {
        let mut parts = Vec::new();
        while let Some(at) = rest.windows(SEPARATOR.len()).position(|w| w == SEPARATOR) {
            parts.push(&rest[..at]);
            rest = &rest[at + SEPARATOR.len()..];
        }
        if parts.is_empty() {
            return None;
        }
        parts.push(rest);
        let reload = control
            .has_reload()
            .then(|| parts.pop().map(<[u8]>::to_vec))
            .flatten();
        Some(Self {
            playlist: parts[0].to_vec(),
            segments: parts[1..].iter().map(|p| Rc::from(*p)).collect(),
            reload,
        })
    }

    /// The last number in the URI's file name selects the segment.
    pub fn segment(&self, uri: &str, range: Option<(u64, u64)>) -> Result<Rc<[u8]>, IoError> {
        let missing = || IoError::Other("HTTP 404 not found".into());
        let index = uri
            .bytes()
            .rev()
            .find(u8::is_ascii_digit)
            .map_or(0, |d| usize::from(d - b'0'));
        let full = self.segments.get(index).ok_or_else(missing)?;
        let Some((offset, len)) = range else {
            return Ok(full.clone());
        };
        let end = offset.saturating_add(len).min(full.len() as u64) as usize;
        let start = usize::try_from(offset).map_err(|_| missing())?;
        Ok(full.get(start..end).ok_or_else(missing)?.into())
    }
}

/// The calls every demuxer has in common.
pub trait Demux {
    fn read(&mut self) -> Result<Option<Packet>, ()>;
    fn seek_to(&mut self, target_us: i64) -> Result<SeekOutcome, ()>;
    fn resume_at(&mut self, time_us: i64) -> Result<(), ()>;
    fn drain_diagnostics(&mut self);
}

/// Implements [`Demux`] for a `huitzil-container` demuxer wrapped with its host and data.
#[macro_export]
macro_rules! container_target {
    ($demuxer:ident, $data:expr) => {
        $crate::container_target!($demuxer, $data, |source, _| $demuxer::open(
            source,
            huitzil_core::HeapAllocator,
            huitzil_core::Limits::default(),
        ))
    };
    ($demuxer:ident, $data:expr, $open:expr) => {{
        struct Wrapped {
            inner: $demuxer<$crate::MemSource, huitzil_core::HeapAllocator>,
            host: $crate::Host,
            data: std::rc::Rc<[u8]>,
        }
        impl $crate::Demux for Wrapped {
            fn read(&mut self) -> Result<Option<huitzil_core::Packet>, ()> {
                self.inner.read_packet().map_err(|e| drop(e.to_string()))
            }
            fn seek_to(&mut self, target_us: i64) -> Result<huitzil_container::SeekOutcome, ()> {
                self.inner.seek(target_us).map_err(|e| drop(e.to_string()))
            }
            fn resume_at(&mut self, time_us: i64) -> Result<(), ()> {
                let source = self.host.source(self.data.clone());
                self.inner
                    .resume(source, $crate::timeline_for(time_us))
                    .map_err(|e| drop(e.to_string()))
            }
            fn drain_diagnostics(&mut self) {
                self.inner.take_diagnostics();
            }
        }
        let input: &[u8] = $data;
        if let Some((control, rest)) = $crate::Control::split(input) {
            let host = $crate::Host::new(control);
            let data: std::rc::Rc<[u8]> = rest.into();
            if let Ok(inner) = $open(host.source(data.clone()), control.start_hint()) {
                for track in inner.tracks() {
                    for m in &track.block_addition_mappings {
                        for &byte in &m.extra_data {
                            std::hint::black_box(byte);
                        }
                    }
                }
                host.set_opened();
                $crate::drive(&mut Wrapped { inner, host, data }, control);
            }
        }
    }};
}

/// Picks either way of resuming, depending on the time a demuxer asked for.
pub fn timeline_for(time_us: i64) -> Timeline {
    if time_us % 40_000 == 0 {
        Timeline::StartsAt(time_us)
    } else {
        Timeline::Continues
    }
}

fn read_some<D: Demux>(demux: &mut D, max_packets: usize) {
    let max_packet = Limits::default().max_packet_size;
    let mut errors = 0;
    for _ in 0..max_packets {
        match demux.read() {
            Ok(Some(pkt)) => {
                assert!(pkt.data.len() as u64 <= max_packet);
                for entry in pkt.side_data {
                    for byte in entry.data {
                        std::hint::black_box(byte);
                    }
                }
            }
            Ok(None) => break,
            Err(()) => {
                errors += 1;
                if errors == MAX_ERRORS {
                    break;
                }
            }
        }
    }
    demux.drain_diagnostics();
}

/// Reads, seeks and reads again, the way a player would.
pub fn drive<D: Demux>(demux: &mut D, control: Control) {
    let first = if control.repeats() > 1 {
        MAX_PACKETS_AFTER_SEEK
    } else {
        MAX_PACKETS_FIRST
    };
    if !control.seeks_first() {
        read_some(demux, first);
    }
    for target in control.seek_targets() {
        if let Ok(SeekOutcome::NeedsReopen { time_us }) = demux.seek_to(target)
            && demux.resume_at(time_us).is_err()
        {
            continue;
        }
        read_some(demux, MAX_PACKETS_AFTER_SEEK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_hint_follows_the_seek_count_byte() {
        let control = |byte3| Control([0, 0, 0, byte3, 100, 0, 0, 50]);
        let hints = [0, 4, 5, 10, 11, 15, 20].map(|b| control(b).start_hint());
        let first = Some(2_000_000);
        let wrong = Some(1_000_001);
        assert_eq!(hints, [None, None, Some(0), first, first, wrong, None]);
        assert!(control(11).seeks_first());
        assert_eq!(control(11).seek_targets().next(), first);
        assert!(!control(10).seeks_first() && !control(6).seeks_first());
    }

    #[test]
    fn mem_source_repeat_mode_wraps_and_stops_at_actual_len() {
        let mut raw = [0u8; CONTROL_LEN];
        raw[0] = 1 << 7; // repeat mode
        let control = Control(raw);
        let host = Host::new(control);
        let pattern: Rc<[u8]> = Rc::from([1u8, 2, 3, 4, 5]);
        let mut src = host.source(pattern.clone());

        assert_eq!(src.size(), Some((pattern.len() * REPEATS) as u64));

        // Read all copies sequentially; each read_at must stop at the copy boundary.
        let mut collected = Vec::new();
        let mut off = 0u64;
        let mut buf = [0u8; 64];
        loop {
            let n = src.read_at(off, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            assert!(n <= pattern.len());
            collected.extend_from_slice(&buf[..n]);
            off += n as u64;
        }

        let expected: Vec<u8> = pattern
            .iter()
            .copied()
            .cycle()
            .take(pattern.len() * REPEATS)
            .collect();
        assert_eq!(collected, expected);

        // Reading at or past actual_len returns 0.
        assert_eq!(src.read_at(off, &mut buf).unwrap(), 0);
        assert_eq!(src.read_at(off + 100, &mut buf).unwrap(), 0);
    }

    #[test]
    fn mem_source_repeat_mode_empty_data() {
        let mut raw = [0u8; CONTROL_LEN];
        raw[0] = 1 << 7;
        let host = Host::new(Control(raw));
        let mut src = host.source(Rc::from([]));
        let mut buf = [0u8; 16];
        assert_eq!(src.size(), Some(0));
        assert_eq!(src.read_at(0, &mut buf).unwrap(), 0);
    }
}
