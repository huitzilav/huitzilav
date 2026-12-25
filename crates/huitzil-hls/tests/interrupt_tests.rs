// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};
use huitzil_hls::{Error, HlsDemuxer, Playlist, SegmentFetcher, SegmentRequest, parse};

struct InterruptOnceFileSource {
    data: Vec<u8>,
    countdown: Arc<AtomicUsize>,
}

impl ByteSource for InterruptOnceFileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let cur = self.countdown.load(Ordering::Acquire);
        if cur == 0 {
            self.countdown.store(usize::MAX, Ordering::Release);
            return Err(IoError::Interrupted);
        }
        if cur != usize::MAX {
            self.countdown.store(cur - 1, Ordering::Release);
        }
        let start = offset as usize;
        if start >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - start);
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }

    fn seekable(&self) -> bool {
        true
    }
}

struct InterruptingDirFetcher {
    dir: PathBuf,
    countdown: Arc<AtomicUsize>,
}

impl SegmentFetcher for InterruptingDirFetcher {
    type Source = InterruptOnceFileSource;

    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
        let clean = req.uri.split('?').next().unwrap_or(req.uri);
        let full = std::fs::read(self.dir.join(clean)).map_err(IoError::from)?;
        let data = if let Some((offset, length)) = req.byte_range {
            let start = offset as usize;
            let end = (start + length as usize).min(full.len());
            full[start..end].to_vec()
        } else {
            full
        };
        Ok(InterruptOnceFileSource {
            data,
            countdown: Arc::clone(&self.countdown),
        })
    }
}

fn fixture_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn collect_packets<F: SegmentFetcher>(
    demux: &mut HlsDemuxer<F, HeapAllocator>,
    max_packets: usize,
) -> Vec<Packet> {
    let mut out = Vec::new();
    while out.len() < max_packets {
        match demux.read_packet().expect("read_packet") {
            Some(pkt) => out.push(pkt),
            None => break,
        }
    }
    out
}

fn run_hls_interrupt_test(fixture: &str, t1_us: i64, t2_us: i64) {
    let dir = fixture_dir(fixture);
    let m3u8 = std::fs::read_to_string(dir.join("index.m3u8")).expect("read m3u8");
    let playlist = match parse(m3u8.as_bytes(), "index.m3u8").expect("parse playlist") {
        Playlist::Media(p) => p,
        Playlist::Multivariant(_) => panic!("expected media playlist"),
    };

    // Reference fresh demuxer seeking to t2.
    let ref_fetcher = InterruptingDirFetcher {
        dir: dir.clone(),
        countdown: Arc::new(AtomicUsize::new(usize::MAX)),
    };
    let mut ref_demux = HlsDemuxer::open(
        ref_fetcher,
        HeapAllocator,
        Limits::default(),
        playlist.clone(),
    )
    .expect("open ref");
    let ref_outcome = ref_demux.seek(t2_us).expect("ref seek");
    let ref_pkts = collect_packets(&mut ref_demux, 50);
    assert!(!ref_pkts.is_empty());

    // Demuxer under test.
    let trigger = Arc::new(AtomicUsize::new(usize::MAX));
    let fetcher = InterruptingDirFetcher {
        dir,
        countdown: Arc::clone(&trigger),
    };
    let mut demux =
        HlsDemuxer::open(fetcher, HeapAllocator, Limits::default(), playlist).expect("open");

    // 1. Interrupt during seek(t1), then seek(t2).
    trigger.store(0, Ordering::Release);
    let err = demux.seek(t1_us).expect_err("expected Interrupted");
    assert!(matches!(err, Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    let outcome = demux.seek(t2_us).expect("seek after interrupt");
    assert_eq!(outcome, ref_outcome);
    let pkts = collect_packets(&mut demux, 50);
    assert_eq!(pkts, ref_pkts);

    // 2. Interrupt during read_packet(), then seek(t2).
    trigger.store(0, Ordering::Release);
    let mut saw_interrupt = false;
    for _ in 0..200 {
        match demux.read_packet() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(Error::Io(IoError::Interrupted)) => {
                saw_interrupt = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }
    assert!(saw_interrupt, "expected HLS read_packet to hit Interrupted");
    assert!(demux.take_diagnostics().is_empty());

    let outcome2 = demux.seek(t2_us).expect("seek after read interrupt");
    assert_eq!(outcome2, ref_outcome);
    let pkts2 = collect_packets(&mut demux, 50);
    assert_eq!(pkts2, ref_pkts);
}

#[test]
fn hls_ts_interrupt_during_seek_and_read_packet_recovers() {
    run_hls_interrupt_test("ts_vod", 4_000_000, 2_000_000);
}

#[test]
fn hls_fmp4_interrupt_during_seek_and_read_packet_recovers() {
    run_hls_interrupt_test("fmp4_vod", 4_000_000, 2_000_000);
}

#[test]
fn interrupt_at_init_eof_discards_incomplete_map() {
    let dir = fixture_dir("fmp4_vod");
    let Playlist::Media(mut playlist) = parse(
        &std::fs::read(dir.join("index.m3u8")).unwrap(),
        "index.m3u8",
    )
    .unwrap() else {
        unreachable!()
    };
    let map = Arc::make_mut(playlist.segments[1].map.as_mut().unwrap());
    map.byte_range = Some((0, std::fs::metadata(dir.join("init.mp4")).unwrap().len()));
    let trigger = Arc::new(AtomicUsize::new(usize::MAX));
    let mut d = HlsDemuxer::open(
        InterruptingDirFetcher {
            dir,
            countdown: trigger.clone(),
        },
        HeapAllocator,
        Limits::default(),
        playlist,
    )
    .unwrap();
    trigger.store(1, Ordering::Release);
    assert!(matches!(
        d.seek(2_500_000),
        Err(Error::Io(IoError::Interrupted))
    ));
    let landing = d.seek(2_500_000).unwrap();
    let packets = collect_packets(&mut d, 10);
    assert_eq!(d.seek(2_500_000).unwrap(), landing);
    assert_eq!(collect_packets(&mut d, 10), packets);
}
