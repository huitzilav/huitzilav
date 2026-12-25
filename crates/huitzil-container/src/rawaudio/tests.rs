// SPDX-License-Identifier: MPL-2.0
use super::*;
thread_local! {pub(super) static CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };}

#[test]
fn candidate_coverage() {
    let mut seed = 12345u32;
    let words: &[&[u8]] = &[
        &[],
        &[255],
        &[11, 119],
        &[127, 254, 128, 1],
        &EXSS,
        &[64, 65, 27, 242],
        &[113, 196, 66, 232],
        &[248, 114, 111, 186],
        &[248, 114, 111, 187],
    ];
    for _ in 0..128 {
        let mut data = [0; 48];
        for b in &mut data {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = (seed >> 24) as u8;
        }
        for word in words {
            for at in 0..=data.len() - word.len() {
                let mut planted = data;
                planted[at..at + word.len()].copy_from_slice(word);
                for i in 0..=planted.len() - 11 {
                    let d = &planted[i..];
                    for eof in [false, true] {
                        if frames::parse(d, None, eof).is_some() {
                            assert!(frames::candidate(d), "{d:x?}");
                        }
                    }
                }
            }
        }
    }
}
#[test]
fn rejected_ff_headers_do_not_parse() {
    for pair in 0..=u16::MAX {
        let [second, third] = pair.to_be_bytes();
        for tail in [[0; 4], [0xff; 4], [0x80, 1, 0x3f, 0xfc]] {
            let mut d = [0; 11];
            d[..3].copy_from_slice(&[0xff, second, third]);
            d[3..7].copy_from_slice(&tail);
            if !frames::candidate(&d) {
                for eof in [false, true] {
                    assert!(frames::parse(&d, None, eof).is_none(), "{d:x?}");
                }
            }
        }
    }
}

struct Source {
    data: Vec<u8>,
    chunk: usize,
    interrupt: Option<u64>,
    reads: Vec<(u64, usize)>,
}
impl ByteSource for Source {
    fn size(&self) -> Option<u64> {
        None
    }
    fn seekable(&self) -> bool {
        true
    }
    fn read_at(&mut self, pos: u64, out: &mut [u8]) -> Result<usize, IoError> {
        self.reads.push((pos, out.len()));
        if self.chunk == 0 {
            return Ok(out.len() + 1);
        }
        if self.interrupt == Some(pos) {
            self.interrupt = None;
            return Err(IoError::Interrupted);
        }
        let rest = &self.data[pos as usize..];
        let n = rest.len().min(out.len()).min(self.chunk);
        out[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}
fn reader(data: Vec<u8>, chunk: usize) -> Reader<Source> {
    let source = Source {
        data,
        chunk,
        interrupt: None,
        reads: vec![],
    };
    Reader::new(
        source,
        Limits {
            max_resync_scan: 2 << 20,
            ..Limits::default()
        },
    )
}
fn padded(header: &[u8], len: usize) -> Vec<u8> {
    let mut f = header.to_vec();
    f.resize(len, 0);
    f
}
#[test]
fn recovery_work() {
    let frame = padded(&[11, 119], 128);
    // FF FF 0B at the boundary also passes the MPEG sync check.
    for (padding, calls) in [(0, 3), (0xff, 4)] {
        let mut r = reader(
            [frame.clone(), vec![padding; 1 << 20], frame.repeat(2)].concat(),
            usize::MAX,
        );
        let first = r.find(None, false).unwrap().unwrap();
        r.advance(first.len);
        CALLS.set(0);
        assert!(r.find(Some(&first), false).unwrap().is_some());
        assert_eq!(r.pos, 128 + (1 << 20));
        assert_eq!(CALLS.get(), calls);
    }
}

impl Reader<Source> {
    fn reference(
        &mut self,
        expected: Option<&Frame>,
        seeking: bool,
    ) -> Result<Option<Frame>, Error> {
        let start = self.pos;
        loop {
            let scan = seeking || self.pos != start;
            self.fill(11)?;
            if self.bytes().starts_with(b"TAG") {
                self.fill(129)?;
            }
            let d = self.bytes();
            if d.is_empty()
                || (d.starts_with(b"TAG") && self.eof && d.len() == 128)
                || d.starts_with(b"APETAGEX")
            {
                return Ok(None);
            }
            if let Some(f) = self.frame(0, if scan { None } else { expected })?
                && expected.is_none_or(|p| p.matches(&f))
                && (!scan || (f.key && self.frame(f.len, Some(&f))?.is_some()))
            {
                return Ok(Some(f));
            }
            if !scan && self.diagnostics.len() < 1024 {
                self.diagnostics.push(Diagnostic {
                    rule: "RAW-D03",
                    offset: start,
                    track: Some(1),
                })
            }
            check(
                "resync scan",
                (self.pos - start).saturating_add(1),
                self.limits.max_resync_scan,
            )?;
            self.advance(1);
        }
    }
}

fn compare(data: Vec<u8>, chunk: usize, limit: u64, interrupt: Option<u64>) -> u64 {
    let mut old = reader(data.clone(), chunk);
    let mut new = reader(data, chunk);
    for r in [&mut old, &mut new] {
        r.source.interrupt = interrupt;
        r.limits.max_resync_scan = limit;
    }
    let expected = old.frame(0, None).unwrap();
    if let Some(first) = &expected {
        assert_eq!(new.frame(0, None).unwrap().unwrap().len, first.len);
        old.advance(first.len);
        new.advance(first.len);
    }
    let describe = |result: Result<Option<Frame>, Error>| {
        result
            .map(|f| {
                f.map(|f| {
                    (
                        f.codec,
                        f.rate,
                        f.channels,
                        f.samples,
                        f.len,
                        f.key,
                        f.hd,
                        f.extension,
                        f.substreams,
                        f.uhd.is_some(),
                    )
                })
            })
            .map_err(|e| format!("{e:?}"))
    };
    loop {
        let a = old.reference(expected.as_ref(), false);
        let retry = matches!(a, Err(Error::Io(IoError::Interrupted)));
        assert_eq!(describe(a), describe(new.find(expected.as_ref(), false)));
        assert_eq!(old.pos, new.pos);
        assert_eq!(old.bytes(), new.bytes());
        assert_eq!(old.source.reads, new.source.reads);
        assert_eq!(
            format!("{:?}", old.diagnostics),
            format!("{:?}", new.diagnostics)
        );
        if !retry {
            return new.pos;
        }
    }
}

#[test]
fn recovery_matches_byte_scan() {
    let dts = padded(&[127, 254, 128, 1, 0, 60, 5, 240, 52, 0], 96);
    let exss = padded(&[100, 88, 32, 37, 0, 1, 96, 3, 248], 32);
    for frame in [
        padded(&[11, 119], 128),
        padded(&[11, 119, 0, 63, 48, 128], 128),
        vec![255, 241, 76, 128, 1, 31, 253, 0],
        padded(&[255, 251, 148, 0], 384),
        dts.clone(),
        [dts, exss.clone()].concat(),
        exss,
        padded(&[64, 65, 27, 242, 46, 8, 1, 32, 32], 17),
        padded(&[0, 16, 0, 0, 248, 114, 111, 186, 0, 0, 0, 0, 183, 82], 32),
    ] {
        for chunk in [1, usize::MAX] {
            let data = [frame.clone(), vec![0; 37], frame.repeat(2)].concat();
            for limit in 36..=38 {
                assert_eq!(
                    compare(data.clone(), chunk, limit, None),
                    frame.len() as u64 + limit.min(37),
                    "{frame:x?}"
                );
            }
            compare(data, chunk, 100, Some(frame.len() as u64 + 25));
        }
    }
}
#[test]
fn recovery_tags() {
    for chunk in [1, usize::MAX] {
        for tag in [padded(b"TAG", 128), b"APETAGEX".to_vec()] {
            for tail in [vec![], vec![0; 50]] {
                compare([vec![0; 33], tag.clone(), tail].concat(), chunk, 300, None);
            }
        }
    }
}

#[test]
fn fill_rejects_oversized_read_and_retries_at_same_offset() {
    let mut r = reader(vec![1, 2, 3], 0);
    assert!(matches!(r.fill(3), Err(Error::Io(IoError::UnexpectedEof))));
    assert!(r.bytes().is_empty());
    r.source.chunk = 1;
    r.fill(3).unwrap();
    assert_eq!(r.bytes(), &[1, 2, 3]);
    assert_eq!(
        r.source.reads,
        [(0, 16384), (0, 16384), (1, 16384), (2, 16384)]
    );
}

/// Fuzz inputs that timed out (2026-12-19), without their control bytes. Counts parser calls
/// instead of time, so the bound holds on any machine.
#[test]
fn slow_fuzz_inputs_stay_cheap() {
    for (name, data) in [
        (
            "resync_ff",
            &include_bytes!("../../tests/fixtures/fuzz/rawaudio/resync_ff.bin")[..],
        ),
        (
            "resync_seeks",
            &include_bytes!("../../tests/fixtures/fuzz/rawaudio/resync_seeks.bin")[..],
        ),
    ] {
        let bytes = data.repeat(16);
        let len = bytes.len();
        CALLS.set(0);
        let source = reader(bytes, usize::MAX).source;
        let mut d =
            RawAudioDemuxer::open(source, huitzil_core::HeapAllocator, Limits::default()).unwrap();
        for target in [0, 2_000_000, 60_000_000, i64::MAX] {
            let _ = d.seek(target);
            while let Ok(Some(_)) = d.read_packet() {}
        }
        // About 0.3 and 0.8 calls per byte over all passes; parsing at every byte takes 3.
        let calls = CALLS.get();
        assert!(calls < len, "{name}: {calls} calls for {len} bytes");
    }
}
