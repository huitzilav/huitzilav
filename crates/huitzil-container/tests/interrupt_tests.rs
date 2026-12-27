// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use huitzil_container::isobmff::{self, FragmentedMp4Demuxer};
use huitzil_container::matroska::{self, MkvDemuxer};
use huitzil_container::mpegts::{self, TsDemuxer};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};

/// `ByteSource` over an in-memory buffer that injects `IoError::Interrupted` once
/// when the armed countdown reaches 0, then behaves normally.
struct InterruptOnceSource {
    data: Arc<Vec<u8>>,
    /// `usize::MAX` = disarmed; `n` = return `Interrupted` after `n` normal reads.
    countdown: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
}

impl InterruptOnceSource {
    fn new(data: Arc<Vec<u8>>) -> (Self, Arc<AtomicUsize>) {
        let (src, countdown, _) = Self::new_with_counter(data);
        (src, countdown)
    }

    fn new_with_counter(data: Arc<Vec<u8>>) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let countdown = Arc::new(AtomicUsize::new(usize::MAX));
        let reads = Arc::new(AtomicUsize::new(0));
        (
            Self {
                data,
                countdown: Arc::clone(&countdown),
                reads: Arc::clone(&reads),
            },
            countdown,
            reads,
        )
    }
}

impl ByteSource for InterruptOnceSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let cur = self.countdown.load(Ordering::Acquire);
        if cur == 0 {
            self.countdown.store(usize::MAX, Ordering::Release);
            return Err(IoError::Interrupted);
        }
        if cur != usize::MAX {
            self.countdown.store(cur - 1, Ordering::Release);
        }
        self.reads.fetch_add(1, Ordering::Relaxed);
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

fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(rel)
}

fn fmp4_fixture_bytes() -> Vec<u8> {
    let dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../huitzil-hls/tests/fixtures/fmp4_vod");
    let mut out = Vec::new();
    for name in ["init.mp4", "seg0.m4s", "seg1.m4s", "seg2.m4s"] {
        out.extend_from_slice(&std::fs::read(dir.join(name)).expect("read fmp4 fixture"));
    }
    out
}

fn collect_packets<E: std::fmt::Debug>(
    mut next: impl FnMut() -> Result<Option<Packet>, E>,
    max_packets: usize,
) -> Vec<Packet> {
    let mut out = Vec::new();
    while out.len() < max_packets {
        match next().expect("read_packet") {
            Some(pkt) => out.push(pkt),
            None => break,
        }
    }
    out
}

#[test]
fn mp4_interrupt_during_read_packet_and_seek_recovers() {
    let data = Arc::new(std::fs::read(fixture_path("tiny_h264_aac.mp4")).expect("read mp4"));

    // Reference fresh demuxer seeking to t2 = 500_000 us.
    let (ref_src, _) = InterruptOnceSource::new(Arc::clone(&data));
    let mut ref_demux =
        FragmentedMp4Demuxer::open(ref_src, HeapAllocator, Limits::default()).expect("open ref");
    let ref_outcome = ref_demux.seek(500_000).expect("ref seek");
    let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
    assert!(!ref_pkts.is_empty());

    // Demuxer interrupted during read_packet, then seeks to t2.
    let (src, trigger) = InterruptOnceSource::new(Arc::clone(&data));
    let mut demux =
        FragmentedMp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    trigger.store(0, Ordering::Release);
    let err = demux.read_packet().expect_err("expected Interrupted");
    assert!(matches!(err, isobmff::Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    let outcome = demux.seek(500_000).expect("seek after interrupt");
    assert_eq!(outcome, ref_outcome);
    let pkts = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts, ref_pkts);
}

#[test]
fn fmp4_interrupt_during_seek_and_read_packet_recovers() {
    let data = Arc::new(fmp4_fixture_bytes());

    // Reference fresh demuxer seeking to t2 = 2_000_000 us.
    let (ref_src, _) = InterruptOnceSource::new(Arc::clone(&data));
    let mut ref_demux =
        FragmentedMp4Demuxer::open(ref_src, HeapAllocator, Limits::default()).expect("open ref");
    let ref_outcome = ref_demux.seek(2_000_000).expect("ref seek");
    let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
    assert!(!ref_pkts.is_empty());

    // 1. Interrupt during seek(t1), then seek(t2).
    let (src, trigger) = InterruptOnceSource::new(Arc::clone(&data));
    let mut demux =
        FragmentedMp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    trigger.store(1, Ordering::Release);
    let err = demux.seek(4_000_000).expect_err("expected Interrupted");
    assert!(matches!(err, isobmff::Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    let outcome = demux.seek(2_000_000).expect("seek after interrupt");
    assert_eq!(outcome, ref_outcome);
    let pkts = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts, ref_pkts);

    // 2. Interrupt during read_packet(), then seek(t2).
    trigger.store(0, Ordering::Release);
    let err = demux.read_packet().expect_err("expected Interrupted");
    assert!(matches!(err, isobmff::Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    let outcome2 = demux.seek(2_000_000).expect("seek after read interrupt");
    assert_eq!(outcome2, ref_outcome);
    let pkts2 = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts2, ref_pkts);
}

#[test]
fn ts_interrupt_during_seek_and_read_packet_recovers() {
    let data = Arc::new(std::fs::read(fixture_path("ts/ts_h264_aac.ts")).expect("read ts"));

    // Reference fresh demuxer seeking to t2 = 1_500_000 us.
    let (ref_src, _) = InterruptOnceSource::new(Arc::clone(&data));
    let mut ref_demux =
        TsDemuxer::open(ref_src, HeapAllocator, Limits::default()).expect("open ref");
    let ref_outcome = ref_demux.seek(1_500_000).expect("ref seek");
    let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
    assert!(!ref_pkts.is_empty());

    // 1. Interrupt during seek(t1), then seek(t2).
    let (src, trigger) = InterruptOnceSource::new(Arc::clone(&data));
    let mut demux = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    trigger.store(1, Ordering::Release);
    let err = demux.seek(3_000_000).expect_err("expected Interrupted");
    assert!(matches!(err, mpegts::Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    let outcome = demux.seek(1_500_000).expect("seek after interrupt");
    assert_eq!(outcome, ref_outcome);
    let pkts = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts, ref_pkts);

    // 2. Interrupt during read_packet(), then seek(t2).
    trigger.store(0, Ordering::Release);
    let mut saw_interrupt = false;
    for _ in 0..200 {
        match demux.read_packet() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(mpegts::Error::Io(IoError::Interrupted)) => {
                saw_interrupt = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }
    assert!(saw_interrupt, "expected TS read_packet to hit Interrupted");
    assert!(demux.take_diagnostics().is_empty());

    let outcome2 = demux.seek(1_500_000).expect("seek after read interrupt");
    assert_eq!(outcome2, ref_outcome);
    let pkts2 = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts2, ref_pkts);
}

#[test]
fn mkv_interrupt_during_seek_and_read_packet_recovers() {
    // 1. Interrupt during seek(t1) on a no-Cues MKV (which reads clusters during seek),
    // then verify seek(t2) matches a fresh demuxer.
    let no_cues = Arc::new(
        std::fs::read(fixture_path("mkv/mkv_live_no_cues.mkv")).expect("read no-cues mkv"),
    );
    let (ref_src, _) = InterruptOnceSource::new(Arc::clone(&no_cues));
    let mut ref_demux =
        MkvDemuxer::open(ref_src, HeapAllocator, Limits::default()).expect("open ref no-cues");
    let ref_outcome = ref_demux.seek(1_500_000).expect("ref seek");
    let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
    assert!(!ref_pkts.is_empty());

    let (src, trigger) = InterruptOnceSource::new(Arc::clone(&no_cues));
    let mut demux = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("open no-cues");
    trigger.store(0, Ordering::Release);
    let err = demux.seek(3_000_000).expect_err("expected Interrupted");
    assert!(matches!(err, matroska::Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    let outcome = demux.seek(1_500_000).expect("seek after interrupt");
    assert_eq!(outcome, ref_outcome);
    let pkts = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts, ref_pkts);

    // 2. Interrupt during read_packet() on a Cues MKV, then seek(t2) matches a fresh demuxer.
    let data = Arc::new(std::fs::read(fixture_path("mkv/mkv_h264_aac.mkv")).expect("read mkv"));
    let (ref_src2, _) = InterruptOnceSource::new(Arc::clone(&data));
    let mut ref_demux2 =
        MkvDemuxer::open(ref_src2, HeapAllocator, Limits::default()).expect("open ref");
    let ref_outcome2 = ref_demux2.seek(1_500_000).expect("ref seek");
    let ref_pkts2 = collect_packets(|| ref_demux2.read_packet(), 50);
    assert!(!ref_pkts2.is_empty());

    let (src2, trigger2) = InterruptOnceSource::new(Arc::clone(&data));
    let mut demux2 = MkvDemuxer::open(src2, HeapAllocator, Limits::default()).expect("open");
    trigger2.store(0, Ordering::Release);
    let mut saw_interrupt = false;
    for _ in 0..200 {
        match demux2.read_packet() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(matroska::Error::Io(IoError::Interrupted)) => {
                saw_interrupt = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }
    assert!(saw_interrupt, "expected MKV read_packet to hit Interrupted");
    assert!(demux2.take_diagnostics().is_empty());

    let outcome2 = demux2.seek(1_500_000).expect("seek after read interrupt");
    assert_eq!(outcome2, ref_outcome2);
    let pkts2 = collect_packets(|| demux2.read_packet(), 50);
    assert_eq!(pkts2, ref_pkts2);
}

/// Sticky interrupt source: flips `interrupted` to `true` after `flip_after` normal reads,
/// simulating an interrupt raised between read N and read N+1 of a multi-read seek; stays
/// interrupted on every subsequent read until `interrupted` is cleared (`rearm`).
struct StickyInterruptSource {
    data: Arc<Vec<u8>>,
    flip_after: Arc<AtomicUsize>,
    interrupted: Arc<AtomicBool>,
}

impl StickyInterruptSource {
    fn new(data: Arc<Vec<u8>>) -> (Self, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let flip_after = Arc::new(AtomicUsize::new(usize::MAX));
        let interrupted = Arc::new(AtomicBool::new(false));
        (
            Self {
                data,
                flip_after: Arc::clone(&flip_after),
                interrupted: Arc::clone(&interrupted),
            },
            flip_after,
            interrupted,
        )
    }
}

impl ByteSource for StickyInterruptSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if self.interrupted.load(Ordering::Acquire) {
            return Err(IoError::Interrupted);
        }
        let start = offset as usize;
        if start >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - start);
        buf[..n].copy_from_slice(&self.data[start..start + n]);

        let rem = self.flip_after.load(Ordering::Acquire);
        if rem != usize::MAX {
            if rem <= 1 {
                self.flip_after.store(usize::MAX, Ordering::Release);
                self.interrupted.store(true, Ordering::Release);
            } else {
                self.flip_after.store(rem - 1, Ordering::Release);
            }
        }
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }

    fn seekable(&self) -> bool {
        true
    }
}

#[test]
fn ts_seek_interrupt_between_reads_sticky_until_rearm() {
    let data = Arc::new(std::fs::read(fixture_path("ts/ts_h264_aac.ts")).expect("read ts"));

    let (ref_src, _) = InterruptOnceSource::new(Arc::clone(&data));
    let mut ref_demux =
        TsDemuxer::open(ref_src, HeapAllocator, Limits::default()).expect("open ref");
    let ref_outcome = ref_demux.seek(1_500_000).expect("ref seek");
    let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
    assert!(!ref_pkts.is_empty());

    let (src, flip_after, interrupted) = StickyInterruptSource::new(Arc::clone(&data));
    let mut demux = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");

    // Allow 1 read during seek(t1), then flip sticky interrupt before read 2.
    flip_after.store(1, Ordering::Release);
    let err = demux.seek(3_000_000).expect_err("expected Interrupted");
    assert!(matches!(err, mpegts::Error::Io(IoError::Interrupted)));
    assert!(interrupted.load(Ordering::Acquire));
    assert!(demux.take_diagnostics().is_empty());

    // Without rearm, another seek also fails with Interrupted.
    let err2 = demux.seek(1_500_000).expect_err("still interrupted");
    assert!(matches!(err2, mpegts::Error::Io(IoError::Interrupted)));

    // Rearm and seek to t2: must match fresh demuxer exactly.
    interrupted.store(false, Ordering::Release);
    let outcome = demux.seek(1_500_000).expect("seek after rearm");
    assert_eq!(outcome, ref_outcome);
    let pkts = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts, ref_pkts);
}

#[test]
fn mkv_interrupt_during_cues_load_retries_cues_on_next_seek() {
    // mkv_hevc_ac3_flac_vorbis.mkv is 80 KiB with Cues at the end (lazy-loaded on first seek).
    let data = Arc::new(
        std::fs::read(fixture_path("mkv/mkv_hevc_ac3_flac_vorbis.mkv")).expect("read mkv"),
    );

    let (ref_src, _, ref_reads) = InterruptOnceSource::new_with_counter(Arc::clone(&data));
    let mut ref_demux =
        MkvDemuxer::open(ref_src, HeapAllocator, Limits::default()).expect("open ref");
    ref_reads.store(0, Ordering::Relaxed);
    let ref_outcome = ref_demux.seek(2_000_000).expect("ref seek");
    let ref_seek_reads = ref_reads.load(Ordering::Relaxed);
    let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
    assert!(!ref_pkts.is_empty());
    assert!(ref_seek_reads >= 1, "expected Cues load to issue reads");

    // Interrupt on the very first read of seek(t1) (the lazy Cues header read).
    let (src, trigger, reads) = InterruptOnceSource::new_with_counter(Arc::clone(&data));
    let mut demux = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    trigger.store(0, Ordering::Release);
    let err = demux.seek(3_000_000).expect_err("expected Interrupted");
    assert!(matches!(err, matroska::Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    // Next seek(t2) must retry Cues load, land identically to fresh (not at 0), and use Cues.
    reads.store(0, Ordering::Relaxed);
    let outcome = demux.seek(2_000_000).expect("seek after cues interrupt");
    let seek_reads = reads.load(Ordering::Relaxed);
    assert_eq!(outcome, ref_outcome);
    assert_eq!(seek_reads, ref_seek_reads);
    let pkts = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts, ref_pkts);
}

#[test]
fn mkv_interrupt_during_cluster_index_scan_rebuilds_on_next_seek() {
    let data = Arc::new(
        std::fs::read(fixture_path("mkv/mkv_live_no_cues.mkv")).expect("read no-cues mkv"),
    );

    let (ref_src, _) = InterruptOnceSource::new(Arc::clone(&data));
    let mut ref_demux =
        MkvDemuxer::open(ref_src, HeapAllocator, Limits::default()).expect("open ref");
    let ref_outcome = ref_demux.seek(2_000_000).expect("ref seek");
    let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
    assert!(!ref_pkts.is_empty());

    // Interrupt mid-way through build_cluster_index (after 1 read).
    let (src, trigger) = InterruptOnceSource::new(Arc::clone(&data));
    let mut demux = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    trigger.store(1, Ordering::Release);
    let err = demux.seek(3_000_000).expect_err("expected Interrupted");
    assert!(matches!(err, matroska::Error::Io(IoError::Interrupted)));
    assert!(demux.take_diagnostics().is_empty());

    // Next seek(t2) must rebuild the full cluster index and land identically (not at 0).
    let outcome = demux.seek(2_000_000).expect("seek after index interrupt");
    assert_eq!(outcome, ref_outcome);
    let pkts = collect_packets(|| demux.read_packet(), 50);
    assert_eq!(pkts, ref_pkts);
}

fn make_mp4_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn strip_to_moof(mut seg: &[u8]) -> &[u8] {
    while seg.len() >= 8 && &seg[4..8] != b"moof" {
        let sz = u32::from_be_bytes([seg[0], seg[1], seg[2], seg[3]]) as usize;
        if sz < 8 || sz > seg.len() {
            break;
        }
        seg = &seg[sz..];
    }
    seg
}

fn build_fmp4_with_sidx_and_mfra() -> (Vec<u8>, Vec<u8>) {
    let dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../huitzil-hls/tests/fixtures/fmp4_vod");
    let init = std::fs::read(dir.join("init.mp4")).expect("init.mp4");
    let seg0_raw = std::fs::read(dir.join("seg0.m4s")).expect("seg0.m4s");
    let seg1_raw = std::fs::read(dir.join("seg1.m4s")).expect("seg1.m4s");
    let seg2_raw = std::fs::read(dir.join("seg2.m4s")).expect("seg2.m4s");
    let seg0 = strip_to_moof(&seg0_raw);
    let seg1 = strip_to_moof(&seg1_raw);
    let seg2 = strip_to_moof(&seg2_raw);

    // 1. Variant with a sidx box right after init.mp4 referencing seg0, seg1, seg2.
    let mut sidx_payload = Vec::new();
    sidx_payload.extend_from_slice(&[0u8; 4]); // version=0, flags=0
    sidx_payload.extend_from_slice(&1u32.to_be_bytes()); // reference_ID
    sidx_payload.extend_from_slice(&1000u32.to_be_bytes()); // timescale = 1000
    sidx_payload.extend_from_slice(&0u32.to_be_bytes()); // earliest_presentation_time
    sidx_payload.extend_from_slice(&0u32.to_be_bytes()); // first_offset
    sidx_payload.extend_from_slice(&0u16.to_be_bytes()); // reserved
    sidx_payload.extend_from_slice(&3u16.to_be_bytes()); // reference_count = 3
    for seg in [seg0, seg1, seg2] {
        sidx_payload.extend_from_slice(&(seg.len() as u32).to_be_bytes()); // referenced_size
        sidx_payload.extend_from_slice(&2000u32.to_be_bytes()); // subsegment_duration = 2s
        sidx_payload.extend_from_slice(&0x8000_0000u32.to_be_bytes()); // starts_with_SAP
    }
    let sidx = make_mp4_box(b"sidx", &sidx_payload);
    let mut with_sidx = init.clone();
    with_sidx.extend_from_slice(&sidx);
    with_sidx.extend_from_slice(seg0);
    with_sidx.extend_from_slice(seg1);
    with_sidx.extend_from_slice(seg2);

    // 2. Variant with mfra + mfro at the tail (no sidx).
    let off0 = init.len() as u64;
    let off1 = off0 + seg0.len() as u64;
    let off2 = off1 + seg1.len() as u64;
    let mut tfra_payload = Vec::new();
    tfra_payload.extend_from_slice(&[1, 0, 0, 0]); // version=1 (64-bit time & moof_offset)
    tfra_payload.extend_from_slice(&1u32.to_be_bytes()); // track_ID = 1
    tfra_payload.extend_from_slice(&0u32.to_be_bytes()); // length_size_of_* = 0 (1 byte each)
    tfra_payload.extend_from_slice(&3u32.to_be_bytes()); // number_of_entry = 3
    // fmp4_vod track 1 timescale is 90000 (or similar); 2s steps at 90000 = 180000.
    for (i, off) in [(0u64, off0), (1, off1), (2, off2)] {
        tfra_payload.extend_from_slice(&(i * 180_000).to_be_bytes());
        tfra_payload.extend_from_slice(&off.to_be_bytes());
        tfra_payload.extend_from_slice(&[1u8, 1, 1]); // traf, trun, sample
    }
    let tfra = make_mp4_box(b"tfra", &tfra_payload);
    let mfra_total = (8 + tfra.len() + 16) as u32;
    let mut mfro_payload = Vec::new();
    mfro_payload.extend_from_slice(&[0u8; 4]);
    mfro_payload.extend_from_slice(&mfra_total.to_be_bytes());
    let mfro = make_mp4_box(b"mfro", &mfro_payload);
    let mut mfra_payload = tfra;
    mfra_payload.extend_from_slice(&mfro);
    let mfra = make_mp4_box(b"mfra", &mfra_payload);

    let mut with_mfra = init;
    with_mfra.extend_from_slice(seg0);
    with_mfra.extend_from_slice(seg1);
    with_mfra.extend_from_slice(seg2);
    with_mfra.extend_from_slice(&mfra);

    (with_sidx, with_mfra)
}

#[test]
fn fmp4_interrupt_during_sidx_and_mfra_load_retries_on_next_seek() {
    let (with_sidx, with_mfra) = build_fmp4_with_sidx_and_mfra();

    for (label, bytes) in [("sidx", with_sidx), ("mfra", with_mfra)] {
        let data = Arc::new(bytes);
        let (ref_src, _, ref_reads) = InterruptOnceSource::new_with_counter(Arc::clone(&data));
        let mut ref_demux =
            FragmentedMp4Demuxer::open(ref_src, HeapAllocator, Limits::default()).expect("ref");
        ref_reads.store(0, Ordering::Relaxed);
        let ref_outcome = ref_demux.seek(4_000_000).expect("ref seek");
        let ref_seek_reads = ref_reads.load(Ordering::Relaxed);
        let ref_pkts = collect_packets(|| ref_demux.read_packet(), 50);
        assert!(!ref_pkts.is_empty(), "{label}: empty ref packets");

        // Interrupt at read 0 of seek(t1) (inside try_load_sidx / try_load_mfra).
        let (src, trigger, reads) = InterruptOnceSource::new_with_counter(Arc::clone(&data));
        let mut demux =
            FragmentedMp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("open");
        trigger.store(0, Ordering::Release);
        let err = demux.seek(2_000_000).expect_err("expected Interrupted");
        assert!(
            matches!(err, isobmff::Error::Io(IoError::Interrupted)),
            "{label}: unexpected {err:?}"
        );
        assert!(demux.take_diagnostics().is_empty());

        // Next seek(t2) must retry sidx/mfra and match fresh landing and read count.
        reads.store(0, Ordering::Relaxed);
        let outcome = demux.seek(4_000_000).expect("seek after interrupt");
        let seek_reads = reads.load(Ordering::Relaxed);
        assert_eq!(outcome, ref_outcome, "{label}: landing mismatch");
        assert_eq!(
            seek_reads, ref_seek_reads,
            "{label}: expected sidx/mfra retry to match fresh read count"
        );
        let pkts = collect_packets(|| demux.read_packet(), 50);
        assert_eq!(pkts, ref_pkts, "{label}: packets mismatch");
    }
}

#[test]
fn first_and_last_read_interrupt_during_seek_all_demuxers() {
    // 1. fMP4
    let fmp4_data = Arc::new(fmp4_fixture_bytes());
    let (r_src, _, r_reads) = InterruptOnceSource::new_with_counter(Arc::clone(&fmp4_data));
    let mut r_demux =
        FragmentedMp4Demuxer::open(r_src, HeapAllocator, Limits::default()).expect("open");
    r_reads.store(0, Ordering::Relaxed);
    let _ = r_demux.seek(4_000_000).expect("count seek");
    let n_fmp4 = r_reads.load(Ordering::Relaxed);
    assert!(n_fmp4 >= 2);
    let ref_fmp4_out = r_demux.seek(2_000_000).expect("ref t2");
    let ref_fmp4_pkts = collect_packets(|| r_demux.read_packet(), 50);

    for hit in [0, n_fmp4 - 1] {
        let (src, trigger) = InterruptOnceSource::new(Arc::clone(&fmp4_data));
        let mut demux =
            FragmentedMp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("open");
        trigger.store(hit, Ordering::Release);
        let err = demux.seek(4_000_000).expect_err("expected Interrupted");
        assert!(matches!(err, isobmff::Error::Io(IoError::Interrupted)));
        assert_eq!(demux.seek(2_000_000).expect("t2"), ref_fmp4_out);
        assert_eq!(collect_packets(|| demux.read_packet(), 50), ref_fmp4_pkts);
    }

    // 2. TS
    let ts_data = Arc::new(std::fs::read(fixture_path("ts/ts_h264_aac.ts")).expect("read ts"));
    let (r_src, _, r_reads) = InterruptOnceSource::new_with_counter(Arc::clone(&ts_data));
    let mut r_demux = TsDemuxer::open(r_src, HeapAllocator, Limits::default()).expect("open");
    r_reads.store(0, Ordering::Relaxed);
    let _ = r_demux.seek(3_000_000).expect("count seek");
    let n_ts = r_reads.load(Ordering::Relaxed);
    assert!(n_ts >= 2);
    let ref_ts_out = r_demux.seek(1_500_000).expect("ref t2");
    let ref_ts_pkts = collect_packets(|| r_demux.read_packet(), 50);

    for hit in [0, n_ts - 1] {
        let (src, trigger) = InterruptOnceSource::new(Arc::clone(&ts_data));
        let mut demux = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
        trigger.store(hit, Ordering::Release);
        let err = demux.seek(3_000_000).expect_err("expected Interrupted");
        assert!(matches!(err, mpegts::Error::Io(IoError::Interrupted)));
        assert_eq!(demux.seek(1_500_000).expect("t2"), ref_ts_out);
        assert_eq!(collect_packets(|| demux.read_packet(), 50), ref_ts_pkts);
    }

    // 3. MKV (no-Cues)
    let mkv_data = Arc::new(
        std::fs::read(fixture_path("mkv/mkv_live_no_cues.mkv")).expect("read no-cues mkv"),
    );
    let (r_src, _, r_reads) = InterruptOnceSource::new_with_counter(Arc::clone(&mkv_data));
    let mut r_demux = MkvDemuxer::open(r_src, HeapAllocator, Limits::default()).expect("open");
    r_reads.store(0, Ordering::Relaxed);
    let _ = r_demux.seek(3_000_000).expect("count seek");
    let n_mkv = r_reads.load(Ordering::Relaxed);
    assert!(n_mkv >= 2);
    let ref_mkv_out = r_demux.seek(1_500_000).expect("ref t2");
    let ref_mkv_pkts = collect_packets(|| r_demux.read_packet(), 50);

    for hit in [0, n_mkv - 1] {
        let (src, trigger) = InterruptOnceSource::new(Arc::clone(&mkv_data));
        let mut demux = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
        trigger.store(hit, Ordering::Release);
        let err = demux.seek(3_000_000).expect_err("expected Interrupted");
        assert!(matches!(err, matroska::Error::Io(IoError::Interrupted)));
        assert_eq!(demux.seek(1_500_000).expect("t2"), ref_mkv_out);
        assert_eq!(collect_packets(|| demux.read_packet(), 50), ref_mkv_pkts);
    }
}

#[cfg(feature = "sup")]
#[test]
fn sup_interrupt() {
    use huitzil_container::{any::Error, sup::SupDemuxer};
    let mut b =
        b"PG\0\0\0\0\0\0\0\0\x16\0\x08\x07\x80\x04\x38\0\0\0\x80PG\0\0\0\0\0\0\0\0\x15\x40\0"
            .to_vec();
    b.extend([0; 16384]);
    b.extend(b"PG\0\0\0\0\0\0\0\0\x80\0\0");
    let (s, arm) = InterruptOnceSource::new(Arc::new(b));
    let mut d = SupDemuxer::open(s, HeapAllocator, Limits::default()).unwrap();
    arm.store(0, Ordering::Release);
    assert!(matches!(
        d.read_packet(),
        Err(Error::Io(IoError::Interrupted))
    ));
    arm.store(0, Ordering::Release);
    assert!(matches!(d.seek(0), Err(Error::Io(IoError::Interrupted))));
    assert_eq!(d.read_packet().unwrap().unwrap().data.len(), 16401);
    d.seek(0).unwrap();
    assert_eq!(d.read_packet().unwrap().unwrap().pos, 0);
}

#[test]
fn mkv_interrupt_in_addition() {
    struct Split(InterruptOnceSource, usize);
    impl ByteSource for Split {
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let n = if off < self.1 as u64 {
                buf.len().min(self.1 - off as usize)
            } else {
                buf.len()
            };
            self.0.read_at(off, &mut buf[..n])
        }
        fn size(&self) -> Option<u64> {
            self.0.size()
        }
        fn seekable(&self) -> bool {
            true
        }
    }
    let data = std::fs::read(fixture_path("mkv/cues.mkv")).unwrap();
    let split = data.windows(5).position(|w| w == b"first").unwrap();
    let (src, trigger) = InterruptOnceSource::new(Arc::new(data));
    let mut d = MkvDemuxer::open(Split(src, split), HeapAllocator, Limits::default()).unwrap();
    trigger.store(0, Ordering::Release);
    assert!(matches!(
        d.read_packet(),
        Err(matroska::Error::Io(IoError::Interrupted))
    ));
    assert!(d.take_diagnostics().is_empty());
    d.seek(1_000_000).unwrap();
    assert_eq!(
        d.read_packet().unwrap().unwrap().side_data[0].data,
        b"align:end line:1\nfirst\n"
    );
}

#[test]
fn first_times_preserve_position() {
    use huitzil_container::any::AnyDemuxer;
    for (format, bytes) in [
        (
            "mkv",
            std::fs::read(fixture_path("mkv/mkv_live_no_cues.mkv")).unwrap(),
        ),
        (
            "mp4",
            std::fs::read(fixture_path("tiny_h264_aac.mp4")).unwrap(),
        ),
        ("mp4", fmp4_fixture_bytes()),
    ] {
        let data = Arc::new(bytes);
        let open = || {
            AnyDemuxer::open(
                format,
                InterruptOnceSource::new(data.clone()).0,
                HeapAllocator,
                Limits::default(),
            )
            .unwrap()
        };
        let mut reference = open();
        let mut d = open();
        let times = d.first_times().unwrap();
        assert_eq!(times.starts.len(), d.tracks().len());
        assert!(times.zero_us.is_some(), "{format}");
        assert_eq!(reference.read_packet().unwrap(), d.read_packet().unwrap());
        let mut after = open();
        after.seek(500_000).unwrap();
        reference.seek(500_000).unwrap();
        assert_eq!(times, after.first_times().unwrap());
        assert_eq!(
            reference.read_packet().unwrap(),
            after.read_packet().unwrap()
        );
    }
}

#[test]
fn first_times_when_each_track_has_its_own_fragment() {
    use huitzil_container::any::AnyDemuxer;
    let data = std::fs::read(fixture_path("separate_moofs.mp4")).unwrap();
    let mut d = AnyDemuxer::open(
        "mp4",
        InterruptOnceSource::new(Arc::new(data)).0,
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    // The video comes first in the file, at two of 24 pictures, the sound begins at zero.
    let times = d.first_times().unwrap();
    assert_eq!(times.zero_us, Some(0));
    assert_eq!(times.starts[1], Some(0));
}
