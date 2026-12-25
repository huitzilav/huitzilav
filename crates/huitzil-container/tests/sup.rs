// SPDX-License-Identifier: MPL-2.0
#![cfg(feature = "sup")]
use huitzil_container::{SeekOutcome, Timeline, any::Error, detect_format, sup::SupDemuxer};
use huitzil_core::{ByteSource, CodecId, HeapAllocator, IoError, Limits, Rational, TransportHint};
use std::{cell::Cell, rc::Rc};
#[derive(Default)]
struct Stats {
    bytes: Cell<usize>,
    reads: Cell<usize>,
    shortest: Cell<usize>,
    hints: Cell<usize>,
}
struct Source {
    data: Vec<u8>,
    stats: Rc<Stats>,
    forward: bool,
}
fn src(data: Vec<u8>) -> Source {
    Source {
        data,
        stats: Rc::default(),
        forward: false,
    }
}
impl ByteSource for Source {
    fn read_at(&mut self, off: u64, b: &mut [u8]) -> Result<usize, IoError> {
        let i = off as usize;
        if self.forward {
            assert_eq!(i, self.stats.bytes.get());
        }
        let n = b
            .len()
            .min(self.data.len() - i)
            .min(if self.forward { 7 } else { usize::MAX });
        b[..n].copy_from_slice(&self.data[i..i + n]);
        self.stats.bytes.update(|v| v + n);
        self.stats.shortest.update(|v| v.min(n));
        self.stats.reads.update(|v| v + 1);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        (!self.forward).then_some(self.data.len() as u64)
    }
    fn seekable(&self) -> bool {
        !self.forward
    }
    fn hint(&mut self, h: TransportHint) {
        if let TransportHint::SeekTarget { len, .. } = h {
            assert_eq!(len == 0, self.stats.hints.get().is_multiple_of(2));
            self.stats.hints.update(|v| v + 1);
        }
    }
}
fn segment(t: u32, k: u8, data: &[u8]) -> Vec<u8> {
    [
        b"PG".as_slice(),
        &t.to_be_bytes(),
        &[0; 4],
        &[k],
        &(data.len() as u16).to_be_bytes(),
        data,
    ]
    .concat()
}
fn comp(t: u32, k: u8) -> Vec<u8> {
    segment(t, 0x16, &[7, 128, 4, 56, 0, 0, 0, k])
}
fn set(t: u32, k: u8) -> Vec<u8> {
    [comp(t, k), segment(0, 128, &[])].concat()
}
fn open(b: Vec<u8>) -> SupDemuxer<Source, HeapAllocator> {
    SupDemuxer::open(src(b), HeapAllocator, Limits::default()).unwrap()
}
#[test]
fn detection() {
    let mut b = set(0, 128);
    assert_eq!(detect_format(&b[..13]), Some("sup"));
    assert_eq!(detect_format(&b), Some("sup"));
    b[21] = 0;
    assert_eq!(detect_format(&b), None);
    b[10] = 0x15;
    assert_eq!(detect_format(&b[..13]), None);
}
#[test]
fn packet() {
    let mut d = open([comp(90, 64), segment(2, 0x99, &[3]), segment(0, 128, &[])].concat());
    let t = &d.tracks()[0];
    assert_eq!(t.codec.codec, CodecId::HdmvPgs);
    assert!(t.codec.extradata.is_empty());
    assert_eq!(t.time_base, Rational::new(1, 90000));
    let v = t.codec.video.as_ref().unwrap();
    assert_eq!((v.width, v.height), (1920, 1080));
    let p = d.read_packet().unwrap().unwrap();
    assert_eq!(
        (p.pts, p.dts, p.duration, p.keyframe, p.pos),
        (Some(90), Some(90), 0, true, 0)
    );
    assert_eq!(
        p.data.as_slice(),
        [
            22, 0, 8, 7, 128, 4, 56, 0, 0, 0, 64, 153, 0, 1, 3, 128, 0, 0
        ]
    );
}
#[cfg(feature = "matroska")]
#[test]
fn mux() {
    // ffmpeg -f sup -i two-sets.sup -map 0 -c copy pgs.mkv
    let mut d = open(set(0, 128).repeat(2));
    let mut m = huitzil_container::matroska::MkvDemuxer::open(
        src(include_bytes!("fixtures/subtitles/pgs.mkv").to_vec()),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    for _ in 0..2 {
        assert_eq!(
            d.read_packet().unwrap().unwrap().data.as_slice(),
            m.read_packet().unwrap().unwrap().data.as_slice()
        );
    }
    assert!(m.read_packet().unwrap().is_none());
}
#[test]
fn wrap() {
    let mut d = open([set(u32::MAX, 128), set(1, 0)].concat());
    assert_eq!(d.tracks()[0].duration, Some(4294967297));
    d.read_packet().unwrap();
    let p = d.read_packet().unwrap().unwrap();
    assert!(!p.keyframe);
    assert_eq!(p.pts, Some(4294967297));
}
#[test]
fn tail() {
    let s = src([
        set(0, 128),
        comp(90, 0),
        segment(0, 21, &vec![0; 65535]),
        segment(0, 128, &[]),
    ]
    .concat());
    let stats = s.stats.clone();
    let d = SupDemuxer::open(s, HeapAllocator, Limits::default()).unwrap();
    assert_eq!(stats.reads.get(), 2);
    assert_eq!(stats.bytes.get(), 65536 + 8192);
    assert_eq!(d.tracks()[0].duration, None);
}
#[test]
fn damage() {
    for bad in [
        vec![1; 20],
        segment(0, 128, &[0]),
        b"PG12345678\x15\xff\xff".to_vec(),
    ] {
        let mut d = open([comp(0, 128), bad, set(90, 64)].concat());
        assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(90));
        assert_eq!(d.take_diagnostics()[0].rule, "SUB-D22");
    }
}
#[test]
fn replacement() {
    let mut d = open([comp(0, 128), set(90, 64)].concat());
    assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(90));
    assert_eq!(d.take_diagnostics()[0].rule, "SUB-D23");
}
#[test]
fn unfinished() {
    let mut d = open(comp(0, 128));
    assert!(d.read_packet().unwrap().is_none());
    assert_eq!(d.take_diagnostics()[0].rule, "SUB-D24");
}
#[test]
fn limits() {
    for (data, l) in [
        (
            set(0, 128),
            Limits {
                max_packet_size: 13,
                ..Limits::default()
            },
        ),
        (
            [comp(0, 128), vec![0; 40], set(90, 64)].concat(),
            Limits {
                max_resync_scan: 5,
                ..Limits::default()
            },
        ),
    ] {
        let mut d = SupDemuxer::open(src(data), HeapAllocator, l).unwrap();
        assert!(matches!(d.read_packet(), Err(Error::Limit(_))));
    }
}
#[test]
fn forward() {
    let source = || Source {
        forward: true,
        ..src(set(90, 128))
    };
    let mut d = SupDemuxer::open(source(), HeapAllocator, Limits::default()).unwrap();
    assert_eq!(d.tracks()[0].duration, None);
    assert_eq!(
        d.seek(1000).unwrap(),
        SeekOutcome::NeedsReopen { time_us: 1000 }
    );
    d.resume(source(), Timeline::StartsAt(1000)).unwrap();
    assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(180));
    d.resume(source(), Timeline::Continues).unwrap();
    assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(90));
}
#[test]
fn seek() {
    let mut data = vec![];
    let mut keys = vec![(0, 0)];
    for i in 0..3200u32 {
        let key = i % 17 == 3;
        if key {
            keys.push((i64::from(i) * 1000, data.len() as u64));
        }
        data.extend(comp(i * 90, if key { 64 } else { 0 }));
        data.extend(segment(0, 21, &vec![0; 1600 + i as usize % 101]));
        data.extend(segment(0, 128, &[]));
    }
    assert!(data.len() > 5_000_000);
    let s = src(data);
    let stats = s.stats.clone();
    let mut d = SupDemuxer::open(s, HeapAllocator, Limits::default()).unwrap();
    for i in -1..=3200 {
        let target = i * 1000;
        let &(landed_us, pos) = keys
            .iter()
            .rev()
            .find(|k| k.0 <= target)
            .unwrap_or(&keys[0]);
        stats.bytes.set(0);
        assert_eq!(
            d.seek(target).unwrap(),
            SeekOutcome::Done { landed_us },
            "target {target}"
        );
        assert_eq!(d.read_packet().unwrap().unwrap().pos, pos);
        assert!(stats.bytes.get() < 300000, "target {target}");
    }
    assert_eq!(stats.hints.get(), 6404);
}

#[test]
fn aligned_seek() {
    fn padded(t: u32, state: u8, size: usize) -> Vec<u8> {
        [
            comp(t, state),
            segment(0, 21, &vec![0; size - 47]),
            segment(0, 128, &[]),
        ]
        .concat()
    }
    let mut d = open(
        [
            padded(0, 128, 7000),
            padded(90, 64, 2000),
            padded(180, 0, 7384),
            padded(270, 128, 16384),
        ]
        .concat(),
    );
    assert_eq!(d.seek(2000).unwrap(), SeekOutcome::Done { landed_us: 1000 });
}
#[test]
fn seek_budget() {
    let s = src([set(0, 128), set(90, 64)].concat());
    let stats = s.stats.clone();
    let mut d = SupDemuxer::open(
        s,
        HeapAllocator,
        Limits {
            max_sup_seek_bytes: 1,
            ..Limits::default()
        },
    )
    .unwrap();
    stats.bytes.set(0);
    assert_eq!(d.seek(1000).unwrap(), SeekOutcome::Done { landed_us: 0 });
    assert_eq!(stats.bytes.get(), 0);
}

fn large_seeks(pairs: u32, base: usize, spread: u32, stride: u32) {
    let mut seed = 42u32;
    let mut data = Vec::with_capacity(pairs as usize * (base + spread as usize / 2 + 1024));
    let mut keys = Vec::new();
    for i in 0..pairs {
        let key = i.is_multiple_of(stride);
        if key {
            keys.push(i64::from(i) * 4_000_000);
        }
        data.extend(comp(i * 360000, if key { 128 } else { 0 }));
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let mut len = base + (seed % spread) as usize;
        while len > 0 {
            let n = len.min(65000);
            data.extend(segment(0, 21, &vec![0; n]));
            len -= n;
        }
        data.extend(segment(0, 128, &[]));
        data.extend(set(i * 360000 + 180000, 0));
    }
    let size = data.len();
    let s = src(data);
    let stats = s.stats.clone();
    let mut d = SupDemuxer::open(s, HeapAllocator, Limits::default()).unwrap();
    stats.shortest.set(usize::MAX);
    let mut reads = Vec::new();
    let mut peak = 0;
    let mut misses = 0;
    for i in 1..=25 {
        let target = i * i64::from(pairs) * 4_000_000 / 25 - 1;
        let landed_us = *keys.iter().rev().find(|&&t| t <= target).unwrap();
        stats.reads.set(0);
        stats.bytes.set(0);
        if d.seek(target).unwrap() != (SeekOutcome::Done { landed_us }) {
            misses += 1;
        }
        reads.push(stats.reads.get());
        peak = peak.max(stats.bytes.get());
    }
    eprintln!("size {size}, misses {misses}, reads {reads:?}, peak bytes {peak}");
    assert_eq!(misses, 0);
    assert!(
        stats.shortest.get() >= 64 * 1024,
        "shortest {}",
        stats.shortest.get()
    );
    assert!(reads.iter().all(|&n| n <= 48));
    assert!(peak <= 12 * 1024 * 1024);
}
#[test]
fn large_objects() {
    large_seeks(266, 45000, 210001, 1)
}
#[test]
fn half_megabyte_objects() {
    large_seeks(203, 450000, 100001, 1)
}
#[test]
fn long_normal_runs() {
    large_seeks(266, 45000, 210001, 48)
}
