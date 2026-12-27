// SPDX-License-Identifier: MPL-2.0
//! FLAC-D02 and FLAC-D04 on hand-made files: 192 samples a frame, 16 bits, one channel, stored without compression.
#![forbid(unsafe_code)]
#![cfg(feature = "flac")]
use huitzil_container::flac::FlacDemuxer;
use huitzil_core::*;
use std::cell::Cell;

struct Input<'a>(&'a [u8], bool, &'a Cell<u64>);
impl ByteSource for Input<'_> {
    fn read_at(&mut self, p: u64, b: &mut [u8]) -> Result<usize, IoError> {
        let d = self.0.get(p as usize..).unwrap_or_default();
        let n = b.len().min(d.len());
        b[..n].copy_from_slice(&d[..n]);
        self.2.set(self.2.get() + n as u64);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        self.1
    }
}
fn crc(d: &[u8], width: u32, poly: u32) -> u32 {
    d.iter().fold(0, |v, &b| {
        (0..8).fold(v ^ u32::from(b) << (width - 8), |v, _| {
            (v << 1 ^ if v >> (width - 1) & 1 == 1 { poly } else { 0 }) & ((1 << width) - 1)
        })
    })
}
fn header(number: u8) -> Vec<u8> {
    let mut h = vec![0xff, 0xf8, 0x1a, 0x08, number];
    h.push(crc(&h, 8, 7) as u8);
    h
}
// One verbatim subframe. `inside` takes the place of some samples.
fn frame(number: u8, inside: &[u8]) -> Vec<u8> {
    let mut f = header(number);
    f.push(2);
    let start = f.len();
    f.extend((0..384u32).map(|i| (i * 7 + u32::from(number)) as u8 & 0x7f));
    f[start + 100..][..inside.len()].copy_from_slice(inside);
    f.extend((crc(&f, 16, 0x8005) as u16).to_be_bytes());
    f
}
fn file(blocks: &[(u8, usize)], frames: &[Vec<u8>]) -> Vec<u8> {
    let mut d = b"fLaC".to_vec();
    d.extend([
        if blocks.is_empty() { 0x80 } else { 0 },
        0,
        0,
        34,
        0,
        192,
        0,
        192,
    ]);
    d.extend([0; 6]);
    d.extend((48000u64 << 44 | 15 << 36).to_be_bytes());
    d.extend([0; 16]);
    for (i, &(kind, size)) in blocks.iter().enumerate() {
        let last = if i + 1 == blocks.len() { 0x80 } else { 0 };
        d.extend(((u32::from(kind | last) << 24) | size as u32).to_be_bytes());
        d.resize(d.len() + size, 0);
    }
    d.extend(frames.concat());
    d
}
fn read(data: &[u8], seekable: bool) -> (Vec<(i64, usize)>, usize, u64) {
    let loaded = Cell::new(0);
    let source = Input(data, seekable, &loaded);
    let mut m = FlacDemuxer::open(source, HeapAllocator, Limits::default()).unwrap();
    let mut got = vec![];
    while let Some(p) = m.read_packet().unwrap() {
        got.push((p.pts.unwrap(), p.data.len()));
    }
    let warnings = m.take_diagnostics().len();
    (got, warnings, loaded.get())
}

#[test]
fn sound_that_looks_like_a_header() {
    // The number of the frame that follows, of one far away, and two of them.
    for inside in [header(2), header(90), [header(5), header(6)].concat()] {
        let frames = [frame(0, &[]), frame(1, &inside), frame(2, &[])];
        let (got, warnings, _) = read(&file(&[], &frames), true);
        assert_eq!(got, [(0, 393), (192, 393), (384, 393)]);
        assert_eq!(warnings, 0);
    }
}

#[test]
fn a_damaged_frame_costs_only_itself() {
    for inside in [vec![], header(90)] {
        let mut frames: Vec<_> = (0..5).map(|n| frame(n, &inside)).collect();
        frames[2][200] ^= 1;
        let (got, warnings, _) = read(&file(&[], &frames), true);
        assert_eq!(
            got.iter().map(|p| p.0).collect::<Vec<_>>(),
            [0, 192, 576, 768]
        );
        assert!(warnings > 0);
    }
}

#[test]
fn headers_without_frames_stay_cheap() {
    // Every header promises the largest frame there is, and none of them ends in one.
    let mut h = vec![0xff, 0xf8, 0x7a, 0x78, 1, 0xff, 0xff];
    h.push(crc(&h, 8, 7) as u8);
    let junk = h.repeat(1 << 17);
    let start = std::time::Instant::now();
    let (got, warnings, _) = read(&file(&[], &[junk]), true);
    assert!(got.len() < 8 && warnings > 0);
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}

#[test]
fn large_metadata_is_passed_over() {
    let blocks = [(1, 16_777_215), (2, 9_000_000), (3, 18), (6, 16_777_215)];
    let data = file(&blocks, &[frame(0, &[]), frame(1, &[])]);
    let (got, warnings, loaded) = read(&data, true);
    assert_eq!((got.len(), warnings), (2, 0));
    assert!(loaded < 200_000, "{loaded}");
    assert_eq!(read(&data, false).0.len(), 2);
}
