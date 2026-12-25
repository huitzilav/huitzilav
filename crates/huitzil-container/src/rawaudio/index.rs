// SPDX-License-Identifier: MPL-2.0
use super::*;

pub(super) struct Index {
    pub pos: u64,
    pub ticks: u64,
    prev: Frame,
    pub variable: bool,
    pub done: bool,
    stopped: bool,
    scanned: u64,
    keys: Vec<(u64, u64)>,
    count: u64,
    stride: u64,
}

impl Index {
    pub fn new(pos: u64, first: &Frame) -> Self {
        Self {
            pos,
            ticks: 0,
            prev: first.clone(),
            variable: false,
            done: false,
            stopped: false,
            scanned: 0,
            keys: Vec::new(),
            count: 0,
            stride: 1,
        }
    }
    pub fn add(&mut self, f: &Frame) {
        self.variable |= f.hd || f.codec == CodecId::TrueHd || !f.same_ratio(&self.prev);
        if f.key {
            if self.keys.len() == 1 << 20 {
                let mut even = false;
                self.keys.retain(|_| {
                    even = !even;
                    even
                });
                self.stride = self.stride.saturating_mul(2);
            }
            if self.count.is_multiple_of(self.stride) {
                self.keys.push((self.pos, self.ticks));
            }
            self.count += 1;
        }
        self.pos = self.pos.saturating_add(f.len as u64);
        self.ticks = self.ticks.saturating_add(f.samples);
        self.prev = f.clone();
    }
    pub fn lookup(&self, target: u64) -> Option<(u64, u64)> {
        if !self.done && target >= self.ticks {
            return None;
        }
        let end = self.keys.partition_point(|&(_, pts)| pts <= target);
        self.keys.get(end.checked_sub(1)?).copied()
    }
}

// Independent of the packet buffer. A short read may split any header.
fn read<S: ByteSource>(source: &mut S, mut pos: u64, mut out: &mut [u8]) -> Result<usize, IoError> {
    let len = out.len();
    while !out.is_empty() {
        if source.aborted() {
            return Err(IoError::Aborted);
        }
        let n = source.read_at(pos, out)?;
        if n == 0 {
            break;
        }
        out = out.get_mut(n..).ok_or(IoError::UnexpectedEof)?;
        pos = pos.checked_add(n as u64).ok_or(IoError::UnexpectedEof)?;
    }
    Ok(len - out.len())
}

impl<S: ByteSource, A: Allocator> RawAudioDemuxer<S, A> {
    fn header(&mut self) -> Result<Option<Frame>, IoError> {
        let source = &mut self.reader.source;
        let Index { pos, prev, .. } = &self.index;
        let pos = *pos;
        let bad = IoError::UnexpectedEof;
        let mut buf = [0; 5440]; // Maximum UHD FTOC size (5/8/10/12-bit field).
        let initial = match prev.codec {
            CodecId::TrueHd => 8,
            CodecId::Dts if prev.uhd.is_none() => 11,
            _ => 7,
        };
        let mut n = read(source, pos, &mut buf[..initial])?;
        if n == 7 && buf.starts_with(b"APETAGE") {
            n += read(
                source,
                pos.checked_add(7).ok_or(IoError::UnexpectedEof)?,
                &mut buf[7..8],
            )?;
        }
        if (n == 0 && source.size().is_none())
            || buf.starts_with(b"APETAGEX")
            || (buf.starts_with(b"TAG") && source.size() == pos.checked_add(128))
        {
            return Ok(None);
        }
        if n < initial {
            return Err(bad);
        }
        let mut f = loop {
            match frames::parse_mode::<true>(&buf[..n], Some(prev), true) {
                Some(Ok(f)) if prev.matches(&f) => break f,
                Some(Err(More(need))) if need > n => {
                    let out = buf.get_mut(n..need).ok_or(IoError::UnexpectedEof)?;
                    let offset = pos.checked_add(n as u64).ok_or(IoError::UnexpectedEof)?;
                    if read(source, offset, out)? != out.len() {
                        return Err(bad);
                    }
                    n = need;
                }
                _ => return Err(bad),
            }
        };
        if f.codec == CodecId::Dts && f.uhd.is_none() {
            for index in u8::from(f.extension)..4 {
                let offset = pos
                    .checked_add(f.len as u64)
                    .ok_or(IoError::UnexpectedEof)?;
                if source.size() == Some(offset) {
                    break;
                }
                let n = read(source, offset, &mut buf[..11])?;
                if n < 6 || !buf[..n].starts_with(&EXSS) || buf[5] >> 6 != index {
                    break;
                }
                f.len += frames::extension_len(&buf[..n]).ok_or(IoError::UnexpectedEof)?;
                f.hd = true;
            }
        }
        Ok(Some(f))
    }

    pub(super) fn scan(&mut self, target: u64) -> Result<(), Error> {
        while !self.index.done && !self.index.stopped && self.index.ticks <= target {
            let pos = self.index.pos;
            let size = self.reader.source.size();
            let budget = self.reader.limits.max_raw_index_scan_bytes - self.index.scanned;
            let result = if size == Some(pos) {
                Ok(None)
            } else if budget == 0 {
                Err(IoError::UnexpectedEof)
            } else {
                self.header()
            };
            match result {
                Ok(None) => {
                    self.index.done = true;
                    self.track.duration = Some(self.index.ticks.min(i64::MAX as u64) as i64);
                }
                Ok(Some(f))
                    if f.len as u64 <= budget
                        && f.len as u64 <= self.reader.limits.max_packet_size
                        && pos
                            .checked_add(f.len as u64)
                            .is_some_and(|end| size.is_none_or(|s| end <= s)) =>
                {
                    self.index.scanned += f.len as u64;
                    self.index.add(&f);
                }
                Err(e @ (IoError::Interrupted | IoError::Aborted)) => return Err(Error::Io(e)),
                _ => {
                    self.index.stopped = true;
                    self.reader.diagnostics.push(Diagnostic {
                        rule: "RAW-D09",
                        offset: pos,
                        track: Some(1),
                    });
                }
            }
        }
        Ok(())
    }
    /// Count samples without moving playback. None means only an estimate is available.
    pub fn scan_duration(&mut self) -> Result<Option<i64>, Error> {
        if self.reader.source.seekable() {
            self.scan(u64::MAX)?;
        }
        Ok(self.track.duration.filter(|_| self.index.done))
    }
}
