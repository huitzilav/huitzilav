// SPDX-License-Identifier: MPL-2.0
//! HTTP-D65. Takes complete TLS records from the socket, as many as are here.
use crate::gather::Flow;
use std::io;

const HEADER: usize = 5;
const LARGEST: usize = HEADER + 16_384 + 2048;
const BUFFER: usize = 64 << 10;

pub(crate) struct Records {
    buf: Box<[u8]>,
    /// What lies in `buf` and was not taken yet.
    start: usize,
    end: usize,
    /// So much of it, from `start` on, is known to be complete records.
    whole: usize,
    pub flow: Flow,
}

impl Records {
    /// `fresh`: so many bytes are read as they come, see `Flow`.
    pub fn new(fresh: usize) -> Self {
        Self {
            buf: vec![0; BUFFER].into(),
            start: 0,
            end: 0,
            whole: 0,
            flow: Flow::new(fresh),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// The complete records that are here.
    pub fn ready(&mut self) -> io::Result<&[u8]> {
        if self.whole == 0 {
            self.whole = complete(&self.buf[self.start..self.end])?;
        }
        Ok(&self.buf[self.start..][..self.whole])
    }

    /// Not always whole records.
    pub fn taken(&mut self, n: usize) {
        self.start += n;
        self.whole -= n;
    }

    /// Reads once. `patient`: nobody waits for these bytes.
    pub fn fill(
        &mut self,
        patient: bool,
        mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> io::Result<()> {
        self.buf.copy_within(self.start..self.end, 0);
        (self.start, self.end) = (0, self.end - self.start);
        let room = &mut self.buf[self.end..];
        let n = match self.flow.read(patient, room.len(), || read(room)) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(()),
            other => other?,
        };
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.end += n;
        Ok(())
    }
}

/// How many bytes at the start of `data` are complete records.
fn complete(data: &[u8]) -> io::Result<usize> {
    let mut at = 0;
    while let Some(header) = data[at..].first_chunk::<HEADER>() {
        let size = HEADER + u16::from_be_bytes([header[3], header[4]]) as usize;
        if size > LARGEST && at == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if size > LARGEST || size > data.len() - at {
            break;
        }
        at += size;
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(len: usize) -> Vec<u8> {
        let mut r = vec![23, 3, 3];
        r.extend((len as u16).to_be_bytes());
        r.resize(HEADER + len, len as u8);
        r
    }
    /// What the records say after these parts, one for each read.
    fn next(r: &mut Records, parts: &mut Vec<Vec<u8>>) -> io::Result<Vec<u8>> {
        loop {
            let ready = r.ready()?.to_vec();
            if !ready.is_empty() {
                r.taken(ready.len());
                return Ok(ready);
            }
            r.fill(true, |out| {
                if parts.is_empty() {
                    return Ok(0);
                }
                let mut part = parts.remove(0);
                let n = part.len().min(out.len());
                out[..n].copy_from_slice(&part[..n]);
                if n < part.len() {
                    parts.insert(0, part.split_off(n));
                }
                Ok(n)
            })?;
        }
    }

    #[test]
    fn only_complete_records_in_order() {
        for (size, rounds) in [(1, 1), (4, 1), (1460, 10), (30_000, 10), (1 << 20, 10)] {
            let all = [0, 1, 700, 16_401, 18_432, 3, 9000].map(record);
            let all = all.concat().repeat(rounds);
            let mut r = Records::new(1 << 20);
            let mut parts = all.chunks(size).map(<[u8]>::to_vec).collect();
            let mut got = vec![];
            while let Ok(records) = next(&mut r, &mut parts) {
                assert_eq!(complete(&records).unwrap(), records.len());
                got.extend_from_slice(&records);
            }
            assert!(got == all, "parts of {size}");
            assert!(r.is_empty());
        }
    }

    /// rustls takes a few KiB at a time.
    #[test]
    fn a_record_can_be_taken_in_parts() {
        let all = [record(9000), record(100)].concat();
        let mut r = Records::new(1 << 20);
        r.fill(true, |out| {
            out[..all.len()].copy_from_slice(&all);
            Ok(all.len())
        })
        .unwrap();
        let mut got = vec![];
        while !r.is_empty() {
            let ready = r.ready().unwrap();
            let n = ready.len().min(4096);
            assert!(n > 0);
            got.extend_from_slice(&ready[..n]);
            r.taken(n);
        }
        assert!(got == all);
    }

    #[test]
    fn rejects_long_records_after_the_good_ones() {
        let mut data = record(10);
        data.extend(record(18_433));
        let (mut r, mut parts) = (Records::new(1 << 20), vec![data]);
        assert_eq!(next(&mut r, &mut parts).unwrap(), record(10));
        let e = next(&mut r, &mut parts).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_record_that_breaks_off_is_an_end() {
        let (mut r, mut parts) = (Records::new(1 << 20), vec![record(10)[..12].to_vec()]);
        let e = next(&mut r, &mut parts).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert!(!r.is_empty());
    }
}
