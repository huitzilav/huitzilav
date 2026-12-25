// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Source<'a> {
    data: &'a [u8],
    mode: u8,
    cursor: usize,
    chunk: usize,
    interrupt: usize,
    reads: &'a AtomicUsize,
}
impl ByteSource for Source<'_> {
    fn seekable(&self) -> bool {
        self.mode == 0
    }
    fn size(&self) -> Option<u64> {
        (self.mode != 2).then_some(self.data.len() as u64)
    }
    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, IoError> {
        let pos = offset as usize;
        if !self.seekable() {
            assert_eq!(pos, self.cursor);
        }
        if pos == self.interrupt {
            self.interrupt = usize::MAX;
            return Err(IoError::Interrupted);
        }
        self.reads.fetch_add(1, Ordering::Relaxed);
        let bytes = self.data.get(pos..).unwrap_or_default();
        let n = bytes
            .len()
            .min(out.len())
            .min(if pos == 0 && self.chunk == 1 {
                BAD + 8
            } else {
                self.chunk
            })
            .min(self.interrupt.saturating_sub(pos));
        out[..n].copy_from_slice(&bytes[..n]);
        self.cursor = pos + n;
        Ok(n)
    }
}

#[derive(Debug, PartialEq)]
struct Output {
    packets: Vec<Vec<u8>>,
    diagnostics: Vec<(&'static str, u64)>,
}
fn read(data: &[u8], mode: u8, chunk: usize, limit: u64, interrupt: usize) -> (Output, usize) {
    let reads = AtomicUsize::new(0);
    let source = Source {
        data,
        mode,
        cursor: 0,
        chunk,
        interrupt,
        reads: &reads,
    };
    let mut d = FragmentedMp4Demuxer::open(
        source,
        HeapAllocator,
        Limits {
            max_resync_scan: limit,
            ..Limits::default()
        },
    )
    .unwrap();
    let mut packets = vec![];
    let mut interrupted = false;
    loop {
        match d.read_packet() {
            Ok(Some(p)) => packets.push(p.data.into_vec()),
            Ok(None) => break,
            Err(huitzil_container::isobmff::Error::Io(IoError::Interrupted)) => {
                assert!(!interrupted);
                interrupted = true;
            }
            Err(e) => panic!("{e:?}"),
        }
    }
    assert_eq!(interrupted, interrupt != usize::MAX);
    let diagnostics = d
        .take_diagnostics()
        .into_iter()
        .map(|d| (d.rule, d.offset))
        .collect();
    (
        Output {
            packets,
            diagnostics,
        },
        reads.load(Ordering::Relaxed),
    )
}

// Second and third fragment offsets in tiny_h264_aac.
const BAD: usize = 9352;
const NEXT: usize = 17266;
const ALL: usize = usize::MAX;
fn gap(n: usize) -> Vec<u8> {
    let full = load_tiny_fixture();
    let mut data = full[..BAD].to_vec();
    data.extend_from_slice(b"\xff\xff\xff\xffmoof");
    data.resize(data.len() + n, 0xaa);
    data.extend_from_slice(&full[NEXT..]);
    data
}
fn expected(offset: usize, mode: u8) -> Output {
    let full = load_tiny_fixture();
    let mut out = read(
        &[&full[..BAD], &full[NEXT..]].concat(),
        mode,
        ALL,
        u64::MAX,
        ALL,
    )
    .0;
    out.diagnostics = vec![("MP4-D01", BAD as u64), ("MP4-D10", offset as u64)];
    out
}
#[test]
fn recovery_reads() {
    let data = gap(1 << 20);
    let (out, count) = read(&data, 1, ALL, u64::MAX, ALL);
    eprintln!("1 MiB reads {count}");
    assert!(out == expected(BAD + 8 + (1 << 20), 1));
    assert!(count <= 32);
}
#[test]
fn recovery_interrupt() {
    let data = gap(150000);
    for at in [90000, 159365, 159680] {
        let out = read(&data, 2, ALL, u64::MAX, at).0;
        assert!(
            out == expected(BAD + 8 + 150000, 2),
            "{:?}",
            out.diagnostics
        );
    }
}
#[test]
fn recovery_edges() {
    for mode in 0..3 {
        for overlap in 1..=8 {
            let offset = 65536 - overlap;
            let data = gap(offset - BAD - 8);
            let end = (offset - BAD) as u64;
            for limit in [end, end + 1] {
                let out = read(&data, mode, ALL, limit, ALL).0;
                assert!(out == expected(offset, mode), "{:?}", out.diagnostics);
            }
            let short = read(&data, mode, ALL, end - 1, ALL).0;
            assert!(short == read(&data[..offset], mode, ALL, u64::MAX, ALL).0);
        }
        let mut data = gap(10);
        let full = load_tiny_fixture();
        let rejected = [
            b"\0\0\0\x07moof".as_slice(),
            &make_box(b"moof", &[0xff; 16]),
            &full[1356..1656],
        ]
        .concat();
        data.splice(BAD + 8..BAD + 8, rejected.iter().copied());
        let out = read(&data, mode, 1, 42, ALL).0;
        assert!(
            out == expected(BAD + 18 + rejected.len(), mode),
            "{:?}",
            out.diagnostics
        );
    }
}

#[test]
fn recovery_damage() {
    for mode in 0..3 {
        let full = load_tiny_fixture();
        let intact = read(full, mode, ALL, u64::MAX, ALL).0;
        let mut wanted = expected(NEXT, mode);
        wanted.diagnostics[0].0 = "MP4-D03";
        eprintln!(
            "mode {mode} {}/{}",
            wanted.packets.len(),
            intact.packets.len()
        );
        for (offset, pattern) in [
            (BAD, vec![0; 8]),
            (BAD, vec![0x91, 0x36, 0x73, 0x87, 0x99, 0x20, 0x30, 0x77]),
            (BAD, b"zzzzabcd".to_vec()),
            (BAD, b"\0\0\0\0abcd".to_vec()),
            (BAD, b"\0\0\0\x10a\x01cd".to_vec()),
            (BAD, b"zzzzfree".to_vec()),
            (BAD, (0..200).map(|i| (i * 73 + 167) as u8).collect()),
            (9668, vec![0xe3, 0x17, 0x42, 0x76, 0x9a, 0xff, 0xaa, 0x81]),
        ] {
            if mode == 2 && pattern == b"zzzzfree" {
                continue;
            }
            let mut data = full.to_vec();
            data[offset..offset + pattern.len()].copy_from_slice(&pattern);
            let out = read(&data, mode, ALL, u64::MAX, ALL).0;
            wanted.diagnostics[0].1 = offset as u64;
            assert!(
                out == wanted,
                "{mode} {offset} {} {:?}",
                out.packets.len(),
                out.diagnostics
            );
        }
    }
}
#[test]
fn recovery_controls() {
    for mode in 0..3 {
        let full = load_tiny_fixture();
        let intact = read(full, mode, ALL, u64::MAX, ALL).0;
        let mut data = full.to_vec();
        data.splice(BAD..BAD, make_box(b"abcd", &[1, 2, 3]));
        assert!(read(&data, mode, ALL, u64::MAX, ALL).0 == intact);
        let (out, count) = read(&full[..25400], mode, ALL, u64::MAX, ALL);
        eprintln!(
            "truncated {mode} {} {count} {:?}",
            out.packets.len(),
            out.diagnostics
        );
        assert_eq!(out.packets.len(), 84);
        assert_eq!(count, if mode == 0 { 87 } else { 2 });
        assert_eq!(
            out.diagnostics,
            vec![("MP4-D05", if mode == 0 { 25323 } else { 25400 })]
        );
        assert!(intact.packets.starts_with(&out.packets));
    }
}
#[test]
fn recovery_seek() {
    let full = &load_tiny_fixture()[..25535];
    let mut data = full.to_vec();
    data[BAD..BAD + 8].fill(0);
    let open = |bytes| {
        FragmentedMp4Demuxer::open(
            SeekableMemSource::new(bytes),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap()
    };
    let mut d = open(&data);
    let mut good = open(full);
    assert_eq!(d.seek(9_000_000).unwrap(), good.seek(9_000_000).unwrap());
    assert_eq!(
        d.read_packet().unwrap().unwrap().data.as_slice(),
        good.read_packet().unwrap().unwrap().data.as_slice()
    );
    d.seek(0).unwrap();
    let mut packets = vec![];
    while let Some(p) = d.read_packet().unwrap() {
        packets.push(p.data.into_vec());
    }
    let clean = [&full[..BAD], &full[NEXT..]].concat();
    let mut reference = open(&clean);
    reference.seek(0).unwrap();
    for bytes in packets {
        assert_eq!(
            bytes,
            reference.read_packet().unwrap().unwrap().data.as_slice()
        );
    }
    assert!(reference.read_packet().unwrap().is_none());
    assert!(
        d.take_diagnostics()
            .iter()
            .any(|d| d.rule == "MP4-D10" && d.offset == NEXT as u64)
    );
}
