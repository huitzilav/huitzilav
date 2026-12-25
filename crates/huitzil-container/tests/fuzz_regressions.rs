// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! Inputs found by the fuzz targets in `fuzz/`, or while working on them. Each one used to
//! panic, hang or use far too much memory or time.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use huitzil_container::isobmff::Mp4Demuxer;
use huitzil_container::matroska::MkvDemuxer;
use huitzil_container::mpegts::TsDemuxer;
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits};

struct MemSource {
    data: Vec<u8>,
    /// Most bytes one `read_at` returns.
    max_read: usize,
    /// What `size` returns.
    claimed_size: u64,
}

impl ByteSource for MemSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.data.len());
        let n = buf.len().min(self.data.len() - start).min(self.max_read);
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.claimed_size)
    }

    fn seekable(&self) -> bool {
        true
    }
}

/// Reads a file below `tests/fixtures`.
fn input(name: &str) -> MemSource {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let data = std::fs::read(path).expect("read fuzz input");
    MemSource {
        claimed_size: data.len() as u64,
        data,
        max_read: usize::MAX,
    }
}

/// Runs `f` on its own thread and fails if it hasn't returned after 10 s.
fn finishes<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(10))
        .expect("hang or panic")
}

/// A `Cluster` ID with an invalid size was found again by every resync scan.
#[test]
fn mkv_cluster_with_malformed_size_does_not_hang() {
    let (packets, seek_ok) = finishes(|| {
        let mut d = MkvDemuxer::open(
            input("fuzz/mkv/cluster_bad_size.mkv"),
            HeapAllocator,
            Limits::default(),
        )
        .expect("open");
        let mut packets = 0;
        while let Ok(Some(_)) = d.read_packet() {
            packets += 1;
        }
        (packets, d.seek(1_000_000).is_ok())
    });
    assert!(packets > 0, "the intact cluster after it must be read");
    assert!(seek_ok);
}

/// With `ctts` and no `stss`, a seek walked every declared sample: here 2^32 - 1 from one table
/// entry.
#[test]
fn mp4_seek_cost_does_not_depend_on_declared_sample_count() {
    finishes(|| {
        let mut d = Mp4Demuxer::open(
            input("fuzz/mp4/ctts_huge_count.mp4"),
            HeapAllocator,
            Limits::default(),
        )
        .expect("open");
        for target_us in [0, 1_000_000, i64::MAX, i64::MIN] {
            let _ = d.seek(target_us);
        }
    });
}

/// The seek probes took a read shorter than one transport unit for the end of the data.
#[test]
fn ts_seek_works_with_short_reads() {
    let seek = |max_read| {
        let source = MemSource {
            max_read,
            ..input("ts/ts_h264_aac.ts")
        };
        let mut d = TsDemuxer::open(source, HeapAllocator, Limits::default()).expect("open");
        d.seek(1_500_000).expect("seek")
    };
    assert_eq!(seek(187), seek(usize::MAX));
}

/// The tail scan for the duration subtracted the first packet's offset from a smaller file size.
#[test]
fn ts_open_accepts_a_size_before_the_first_packet() {
    let mut source = input("ts/ts_h264_aac.ts");
    source.data.splice(0..0, [0; 300]);
    source.claimed_size = 200;
    let mut d = TsDemuxer::open(source, HeapAllocator, Limits::default()).expect("open");
    assert!(d.read_packet().expect("read").is_some());
    let _ = d.seek(1_000_000);
}

/// A damaged `moof` or `sidx` size made each seek clear memory for a box of up to 16 MiB, whatever the
/// size of the file.
#[test]
fn mp4_box_sizes_beyond_the_file_cost_no_more_than_the_file() {
    struct Longest(MemSource, Arc<AtomicUsize>);
    impl ByteSource for Longest {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.1.fetch_max(buf.len(), Ordering::Relaxed);
            self.0.read_at(offset, buf)
        }
        fn size(&self) -> Option<u64> {
            self.0.size()
        }
        fn seekable(&self) -> bool {
            true
        }
    }
    for kind in [b"moof", b"sidx"] {
        for before in [true, false] {
            let mut source = input("tiny_h264_aac.mp4");
            // Without the index at the end, a seek goes from box to box.
            let index = source.data.windows(4).position(|w| w == b"mfra").unwrap() - 4;
            source.data.truncate(index);
            let at = source.data.windows(4).position(|w| w == b"moof").unwrap() - 4;
            let at = if before { at } else { source.data.len() };
            let mut header = (15_u32 << 20).to_be_bytes().to_vec();
            header.extend(kind);
            source.data.splice(at..at, header);
            source.claimed_size = source.data.len() as u64;
            let longest = Arc::new(AtomicUsize::new(0));
            let size = source.data.len().max(64 * 1024);
            let source = Longest(source, longest.clone());
            let mut d = Mp4Demuxer::open(source, HeapAllocator, Limits::default()).expect("open");
            let _ = d.seek(i64::MAX);
            while let Ok(Some(_)) = d.read_packet() {}
            assert!(longest.load(Ordering::Relaxed) <= size, "{before}");
        }
    }
}
