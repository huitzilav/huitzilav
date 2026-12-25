// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{HeapAllocator, IoError};

struct Source(Vec<u8>);
impl ByteSource for Source {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let bytes = self.0.get(offset as usize..).unwrap_or_default();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        true
    }
}

#[test]
fn pes_boundaries_and_mid_pes_seek() {
    let mut bytes = include_bytes!("../../tests/fixtures/ts/ts_h264_aac.ts").to_vec();
    let start = bytes.len() as u64;
    let frame = [0xff, 0xf1, 0x50, 0x80, 1, 0x1f, 0xfc, 42];
    let mut unit = |cc: u8, pusi: bool, error: bool, data: &[u8]| {
        let mut ts = [0xff; 188];
        ts[..6].copy_from_slice(&[
            0x47,
            1 | ((pusi as u8) << 6) | ((error as u8) << 7),
            1,
            0x30 | cc,
            (183 - data.len()) as u8,
            0,
        ]);
        ts[188 - data.len()..].copy_from_slice(data);
        bytes.extend(ts);
    };
    let header = [0, 0, 1, 0xc0, 0, 0, 0x80, 0x80, 5, 0x21, 0, 1, 0, 3];
    unit(0, true, false, &header[..4]);
    unit(1, false, false, &header[4..10]);
    unit(2, false, false, &header[10..]);
    unit(3, false, false, &frame);
    let mut bounded = header;
    bounded[5] = 17;
    unit(4, true, false, &bounded);
    unit(5, false, false, &[frame.as_slice(), &[1, 2]].concat());
    unit(6, true, false, &header);
    unit(7, false, false, &frame[..4]);
    unit(8, false, true, &[99]);
    unit(9, false, false, &frame[4..]);
    bounded[5] = 60;
    unit(10, true, false, &bounded);
    unit(11, false, false, &frame);
    let mut d = TsDemuxer::open(Source(bytes), HeapAllocator, Limits::default()).unwrap();
    for (offset, count) in [(start, 4), (start + 3 * 188, 3)] {
        d.reset_for_seek(offset);
        let mut got = Vec::new();
        while let Some(p) = d.read_packet().unwrap() {
            got.push((p.track_id, p.pts, p.dts, p.keyframe, p.data.to_vec()));
        }
        assert_eq!(
            got,
            vec![(257, Some(1), Some(1), true, frame.to_vec()); count]
        );
    }
}

#[test]
fn borrowed_allocator_forwards_copy() {
    struct CopyOnly;
    impl Allocator for CopyOnly {
        fn alloc(&mut self, _: usize) -> Result<huitzil_core::PacketBuf, AllocError> {
            panic!("lost override")
        }
        fn alloc_copy(&mut self, bytes: &[u8]) -> Result<huitzil_core::PacketBuf, AllocError> {
            HeapAllocator.alloc_copy(bytes)
        }
    }
    assert_eq!(
        BorrowedAllocator(&mut CopyOnly)
            .alloc_copy(&[42])
            .unwrap()
            .as_slice(),
        [42]
    );
}

#[test]
fn sequential_at_two_mib() {
    let mut reader = StreamReader::new(Source(vec![0; 2]));
    reader.bytes_read_since_reset = 2 * 1024 * 1024 - 2;
    reader.fill(1).unwrap();
    assert!(reader.sequential_emitted);
}
