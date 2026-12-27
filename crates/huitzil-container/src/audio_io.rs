// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{AllocError, ByteSource, Diagnostic, IoError, Limits};
#[derive(Debug)]
pub enum Error {
    Io(IoError),
    Alloc(AllocError),
    NoSync,
    NotContinuation,
    LimitExceeded {
        what: &'static str,
        limit: u64,
        actual: u64,
    },
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Alloc(e) => write!(f, "allocation error: {e}"),
            Self::NoSync => write!(f, "invalid audio stream"),
            Self::NotContinuation => write!(f, "incompatible audio stream"),
            Self::LimitExceeded {
                what,
                limit,
                actual,
            } => write!(f, "{what} ({actual}) exceeds limit ({limit})"),
        }
    }
}
impl std::error::Error for Error {}
pub(crate) fn check(what: &'static str, actual: u64, limit: u64) -> Result<(), Error> {
    if actual > limit {
        Err(Error::LimitExceeded {
            what,
            actual,
            limit,
        })
    } else {
        Ok(())
    }
}

pub(crate) struct Reader<S> {
    pub(crate) source: S,
    chunk: Box<[u8]>,
    pub(crate) buf: Vec<u8>,
    pub(crate) start: usize,
    pub(crate) pos: u64,
    pub(crate) eof: bool,
    pub(crate) limits: Limits,
    pub(crate) diagnostics: Vec<Diagnostic>,
}
impl<S: ByteSource> Reader<S> {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.buf[self.start..]
    }
    pub(crate) fn advance(&mut self, n: usize) {
        self.start += n;
        self.pos = self.pos.saturating_add(n as u64)
    }
    pub(crate) fn jump(&mut self, pos: u64) {
        self.buf.clear();
        self.start = 0;
        self.pos = pos;
        self.eof = false
    }
    pub(crate) fn fill(&mut self, n: usize) -> Result<(), Error> {
        while !self.eof && self.bytes().len() < n {
            if self.source.aborted() {
                return Err(Error::Io(IoError::Aborted));
            }
            self.buf.drain(..self.start);
            self.start = 0;
            let offset = self
                .pos
                .checked_add(self.buf.len() as u64)
                .ok_or(Error::Io(IoError::UnexpectedEof))?;
            let count = self
                .source
                .read_at(offset, &mut self.chunk)
                .map_err(Error::Io)?;
            self.eof = count == 0;
            self.buf.extend_from_slice(
                self.chunk
                    .get(..count)
                    .ok_or(Error::Io(IoError::UnexpectedEof))?,
            );
        }
        Ok(())
    }
    pub(crate) fn skip_id3(&mut self) -> Result<(), Error> {
        self.fill(10)?;
        let d = self.bytes();
        if d.starts_with(b"ID3") {
            let size = d
                .get(6..10)
                .filter(|s| s.iter().all(|&x| x < 128))
                .ok_or(Error::NoSync)?
                .iter()
                .fold(0usize, |v, &x| v * 128 + x as usize);
            let len = size + 10 + if d[3] == 4 && d[5] & 16 != 0 { 10 } else { 0 };
            check("ID3", len as u64, self.limits.max_box_size)?;
            let mut left = len;
            while left > 0 {
                self.fill(1)?;
                let n = left.min(self.bytes().len());
                if n == 0 {
                    return Err(Error::NoSync);
                }
                self.advance(n);
                left -= n;
            }
        }
        Ok(())
    }
    pub(crate) fn new(source: S, limits: Limits) -> Self {
        Self {
            source,
            chunk: vec![0; 16384].into_boxed_slice(),
            limits,
            buf: vec![],
            start: 0,
            pos: 0,
            eof: false,
            diagnostics: vec![],
        }
    }
}
#[cfg(any(feature = "flac", feature = "wav", feature = "avi"))]
impl<S: ByteSource> Reader<S> {
    pub(crate) fn take(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        self.fill(n)?;
        let d = self.bytes().get(..n).ok_or(Error::NoSync)?.to_vec();
        self.advance(n);
        Ok(d)
    }
    /// Pass over bytes, without loading them where the source can seek.
    #[cfg(feature = "flac")]
    pub(crate) fn skip(&mut self, mut n: usize) -> Result<(), Error> {
        while n > 0 {
            let here = n.min(self.bytes().len());
            self.advance(here);
            n -= here;
            if n > 0 && self.source.seekable() {
                self.jump(self.pos.saturating_add(n as u64));
                return Ok(());
            }
            self.fill(1)?;
            if n > 0 && self.bytes().is_empty() {
                return Err(Error::NoSync);
            }
        }
        Ok(())
    }
    pub(crate) fn warn(&mut self, rule: &'static str) {
        if self.diagnostics.len() < 1024 {
            self.diagnostics.push(Diagnostic {
                rule,
                offset: self.pos,
                track: None,
            })
        }
    }
    pub(crate) fn seek_to(&mut self, pos: u64) {
        self.source.hint(huitzil_core::TransportHint::SeekTarget {
            offset: pos,
            len: 16384,
        });
        self.jump(pos)
    }
}
#[cfg(any(feature = "flac", feature = "wav", feature = "avi"))]
pub(crate) fn track(
    codec: huitzil_core::CodecId,
    rate: u32,
    channels: u16,
    bits: Option<u8>,
    extradata: Vec<u8>,
) -> Result<huitzil_core::Track, Error> {
    use huitzil_core::*;
    if rate == 0 || channels == 0 {
        return Err(Error::NoSync);
    }
    Ok(Track {
        block_addition_mappings: Vec::new(),
        id: 1,
        kind: TrackKind::Audio,
        time_base: Rational::new(1, rate),
        codec: CodecConfig {
            codec,
            extradata,
            video: None,
            nal_format: None,
            audio: Some(AudioParams {
                profile: None,
                sample_rate: rate,
                channels,
                bits_per_sample: bits,
            }),
        },
        duration: None,
        language: None,
        name: None,
        default: true,
        forced: false,
        hearing_impaired: false,
        visual_impaired: false,
        original: false,
        commentary: false,
        codec_delay_ns: None,
        seek_preroll_ns: None,
    })
}
#[cfg(any(feature = "flac", feature = "wav", feature = "avi"))]
pub(crate) fn packet(
    a: &mut impl huitzil_core::Allocator,
    d: &[u8],
    pos: u64,
    pts: i64,
    duration: i64,
) -> Result<huitzil_core::Packet, Error> {
    let data = a.alloc_copy(d).map_err(Error::Alloc)?;
    Ok(huitzil_core::Packet {
        side_data: Vec::new(),
        track_id: 1,
        pts: Some(pts),
        dts: Some(pts),
        duration,
        pos,
        keyframe: true,
        data,
        trim_start_samples: 0,
        trim_end_samples: 0,
    })
}
#[cfg(any(feature = "flac", feature = "wav", feature = "avi"))]
pub(crate) fn scale(t: i64, num: u32, den: u32) -> i64 {
    (i128::from(t.max(0)) * i128::from(num) / i128::from(den)).min(i64::MAX as i128) as i64
}
