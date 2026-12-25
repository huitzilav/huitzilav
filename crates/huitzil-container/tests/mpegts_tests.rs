// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;

use huitzil_container::mpegts::{Error, SeekOutcome, Timeline, TsDemuxer};
use huitzil_core::{
    ByteSource, CodecId, HeapAllocator, IoError, Limits, NalFormat, TrackKind, TransportHint,
};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ts")
        .join(name)
}

/// Recording `ByteSource` for testing seekable/forward-only behavior and transport hints.
struct RecordingSource {
    data: Vec<u8>,
    seekable: bool,
    known_size: bool,
    high_water: u64,
    reads: std::sync::Arc<std::sync::Mutex<Vec<(u64, usize)>>>,
    probe_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    hints: std::sync::Arc<std::sync::Mutex<Vec<TransportHint>>>,
}

impl RecordingSource {
    fn new(data: Vec<u8>, seekable: bool) -> Self {
        Self {
            data,
            seekable,
            known_size: true,
            high_water: 0,
            reads: Default::default(),
            probe_reads: Default::default(),
            hints: Default::default(),
        }
    }

    fn from_fixture(name: &str, seekable: bool) -> Self {
        let data = fs::read(fixture_path(name)).expect("read fixture");
        Self::new(data, seekable)
    }
}

impl ByteSource for RecordingSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable {
            assert!(
                offset >= self.high_water,
                "backward read in forward-only mode: {offset} < {}",
                self.high_water
            );
        }
        let off = offset as usize;
        if off >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - off);
        buf[..n].copy_from_slice(&self.data[off..off + n]);
        self.reads.lock().unwrap().push((offset, n));
        if buf.len() == 32768 {
            self.probe_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.high_water = self.high_water.max(offset + n as u64);
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        self.known_size.then_some(self.data.len() as u64)
    }

    fn seekable(&self) -> bool {
        self.seekable
    }

    fn hint(&mut self, hint: TransportHint) {
        self.hints.lock().unwrap().push(hint);
    }
}

// -----------------------------------------------------------------------------
// TS-D01, TS-D02, TS-D10, TS-D15, TS-D16, TS-D20, TS-D21, TS-D23..TS-D29
// -----------------------------------------------------------------------------

#[test]
fn ts_d01_h264_aac_seekable_and_forward_only_match() {
    let src_seek = RecordingSource::from_fixture("ts_h264_aac.ts", true);
    let mut d_seek = TsDemuxer::open(src_seek, HeapAllocator, Limits::default()).expect("open");
    assert_eq!(d_seek.tracks().len(), 2);
    assert_eq!(d_seek.tracks()[0].id, 0x100);
    assert_eq!(d_seek.tracks()[0].kind, TrackKind::Video);
    assert_eq!(d_seek.tracks()[0].codec.codec, CodecId::H264);
    assert_eq!(d_seek.tracks()[0].codec.nal_format, Some(NalFormat::AnnexB));
    assert!(!d_seek.tracks()[0].codec.extradata.is_empty());
    assert!(d_seek.tracks()[0].duration.is_some());

    assert_eq!(d_seek.tracks()[1].id, 0x101);
    assert_eq!(d_seek.tracks()[1].kind, TrackKind::Audio);
    assert_eq!(d_seek.tracks()[1].codec.codec, CodecId::Aac);
    assert_eq!(d_seek.tracks()[1].language.as_deref(), Some("eng"));

    let mut pkts_seek = Vec::new();
    while let Some(p) = d_seek.read_packet().expect("read") {
        pkts_seek.push(p);
    }
    assert_eq!(pkts_seek.len(), 145);

    // Forward-only must produce identical packets and None durations (TS-D36).
    let src_fwd = RecordingSource::from_fixture("ts_h264_aac.ts", false);
    let mut d_fwd = TsDemuxer::open(src_fwd, HeapAllocator, Limits::default()).expect("open fwd");
    assert!(d_fwd.tracks()[0].duration.is_none());
    assert!(d_fwd.tracks()[1].duration.is_none());

    let mut pkts_fwd = Vec::new();
    while let Some(p) = d_fwd.read_packet().expect("read fwd") {
        pkts_fwd.push(p);
    }
    assert_eq!(pkts_seek, pkts_fwd);
}

#[test]
fn ts_d01_m2ts_192_byte_framing_and_pos() {
    let src = RecordingSource::from_fixture("m2ts_h264_ac3.m2ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open m2ts");
    assert_eq!(d.tracks().len(), 2);
    assert_eq!(d.tracks()[0].codec.codec, CodecId::H264);
    assert_eq!(d.tracks()[1].codec.codec, CodecId::Ac3);

    let first_vid = loop {
        let p = d.read_packet().expect("read").expect("packet");
        if p.track_id == d.tracks()[0].id {
            break p;
        }
    };
    assert_eq!(first_vid.pos, 576);
}

#[test]
fn ts_d02_d34_no_sync_fails_with_error() {
    let garbage = vec![0xAA; 4096];
    let src = RecordingSource::new(garbage, true);
    let err = TsDemuxer::open(src, HeapAllocator, Limits::default())
        .err()
        .expect("should fail");
    assert!(matches!(err, Error::NoSync));
}

#[test]
fn ts_d03_d04_d06_damaged_stream_resyncs_and_reports_diagnostics() {
    let src = RecordingSource::from_fixture("ts_damaged.ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open damaged");
    let mut count = 0;
    while d.read_packet().expect("read").is_some() {
        count += 1;
    }
    assert_eq!(count, 145);
    let diags = d.take_diagnostics();
    assert!(
        diags.iter().any(|x| x.rule == "TS-D03"),
        "expected resync diag"
    );
    assert!(
        diags.iter().any(|x| x.rule == "TS-D04"),
        "expected TEI diag"
    );
    assert!(
        diags.iter().any(|x| x.rule == "TS-D06"),
        "expected CC gap diag"
    );
}

#[test]
fn ts_d08_multi_program_track_ordering() {
    let src = RecordingSource::from_fixture("ts_multi_program.ts", true);
    let d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open multi-prog");
    assert_eq!(d.tracks().len(), 3);
    assert_eq!(d.tracks()[0].codec.codec, CodecId::H264);
    assert_eq!(d.tracks()[1].codec.codec, CodecId::Aac);
    assert_eq!(d.tracks()[2].codec.codec, CodecId::Mp2);
}

#[test]
fn ts_d09_pmt_change_freezes_track_list() {
    let src = RecordingSource::from_fixture("ts_pmt_change.ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open pmt change");
    assert_eq!(d.tracks().len(), 2);
    let mut count = 0;
    while d.read_packet().expect("read").is_some() {
        count += 1;
    }
    assert_eq!(count, 73);
}

#[test]
fn ts_d10_d11_d14_eac3_mp2_mp3_and_languages() {
    let src = RecordingSource::from_fixture("ts_eac3_mp2_mp3.ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    assert_eq!(d.tracks().len(), 3);
    assert_eq!(d.tracks()[0].codec.codec, CodecId::Eac3);
    assert_eq!(d.tracks()[0].language.as_deref(), Some("eng"));
    assert_eq!(d.tracks()[1].codec.codec, CodecId::Mp2);
    assert_eq!(d.tracks()[1].language.as_deref(), Some("fra"));
    assert_eq!(d.tracks()[2].codec.codec, CodecId::Mp3);
    assert_eq!(d.tracks()[2].language.as_deref(), Some("deu"));

    let mut count = 0;
    while d.read_packet().expect("read").is_some() {
        count += 1;
    }
    assert_eq!(count, 232);
}

#[test]
fn ts_d10_hevc_ac3_extradata_and_keyframes() {
    let src = RecordingSource::from_fixture("ts_hevc_ac3.ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open hevc");
    assert_eq!(d.tracks().len(), 2);
    assert_eq!(d.tracks()[0].codec.codec, CodecId::Hevc);
    assert_eq!(d.tracks()[0].codec.nal_format, Some(NalFormat::AnnexB));
    assert!(!d.tracks()[0].codec.extradata.is_empty());
    assert_eq!(d.tracks()[1].codec.codec, CodecId::Ac3);

    let mut count = 0;
    let mut kfs = 0;
    while let Some(p) = d.read_packet().expect("read") {
        count += 1;
        if p.track_id == d.tracks()[0].id && p.keyframe {
            kfs += 1;
        }
    }
    assert_eq!(count, 113);
    assert!(kfs >= 5);
}

#[test]
fn ts_d11_d29_opus_in_ts() {
    let src = RecordingSource::from_fixture("ts_opus.ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open opus");
    assert_eq!(d.tracks().len(), 1);
    assert_eq!(d.tracks()[0].codec.codec, CodecId::Opus);
    assert!(d.tracks()[0].codec.extradata.starts_with(b"OpusHead"));
    let mut count = 0;
    let mut prev_pts: Option<i64> = None;
    while let Some(pkt) = d.read_packet().expect("read") {
        count += 1;
        assert_eq!(
            pkt.duration, 1800,
            "Opus 20ms frame must have duration 1800"
        );
        let pts = pkt.pts.expect("Opus packet must have pts");
        if let Some(prev) = prev_pts {
            assert!(
                pts > prev,
                "Opus pts must be strictly monotonic: {pts} <= {prev}"
            );
        }
        prev_pts = Some(pts);
    }
    assert_eq!(count, 51);
}

#[test]
fn ts_d13_d29_hdmv_truehd_dual_track() {
    let src = RecordingSource::from_fixture("m2ts_truehd.m2ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open truehd");
    assert_eq!(d.tracks().len(), 2);
    let pid = d.tracks()[0].id;
    assert_eq!(d.tracks()[0].codec.codec, CodecId::TrueHd);
    assert_eq!(d.tracks()[1].id, 0x1_0000 | pid);
    assert_eq!(d.tracks()[1].codec.codec, CodecId::Ac3);
    assert!(d.tracks()[1].language.is_none());

    let mut kfs = 0;
    let mut total = 0;
    while let Some(p) = d.read_packet().expect("read") {
        total += 1;
        if p.keyframe {
            kfs += 1;
        }
    }
    assert!(total > 0);
    assert!(kfs > 0 && kfs < total);
}

#[test]
fn ts_d17_wrap_around_monotonic_timestamps() {
    let src = RecordingSource::from_fixture("ts_wrap.ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open wrap");
    let vid_id = d.tracks()[0].id;
    let mut first_vid_pts = None;
    let mut last_vid_pts = None;
    while let Some(p) = d.read_packet().expect("read") {
        if p.track_id == vid_id
            && let Some(pts) = p.pts
        {
            if first_vid_pts.is_none() {
                first_vid_pts = Some(pts);
            }
            last_vid_pts = Some(pts);
        }
    }
    assert!(first_vid_pts.expect("first") < 0);
    assert!(last_vid_pts.expect("last") > 0);
}

#[test]
fn ts_d23_d24_au_merge3_and_straddle() {
    for name in ["ts_au_merge3.ts", "ts_au_straddle.ts"] {
        let src = RecordingSource::from_fixture(name, true);
        let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
        let vid_id = d.tracks()[0].id;
        let mut vid_count = 0;
        let mut nopts_count = 0;
        while let Some(p) = d.read_packet().expect("read") {
            if p.track_id == vid_id {
                vid_count += 1;
                if p.pts.is_none() {
                    nopts_count += 1;
                }
            }
        }
        assert_eq!(vid_count, 50, "{name}");
        assert!(nopts_count > 0, "{name} should have NOPTS AUs");
    }
}

#[test]
fn ts_d31_d32_d33_seek_lands_on_keyframe_and_audio_follows() {
    let src = RecordingSource::from_fixture("ts_h264_aac.ts", true);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    let vid_id = d.tracks()[0].id;
    let aud_id = d.tracks()[1].id;

    // Target 2.5s (1.45s start + ~1s into file)
    let target_us = 2_500_000;
    let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek") else {
        panic!("expected Done");
    };
    assert!(landed_us <= target_us);

    let mut saw_vid = false;
    let mut saw_aud = false;
    while let Some(p) = d.read_packet().expect("read") {
        if p.track_id == vid_id && !saw_vid {
            assert!(p.keyframe, "first video packet after seek must be keyframe");
            saw_vid = true;
        }
        if p.track_id == aud_id && !saw_aud {
            if let Some(pts) = p.pts {
                let pts_us = (i128::from(pts) * 1_000_000 / 90_000) as i64;
                assert!(pts_us >= landed_us - 1000, "audio must be >= landed");
            }
            saw_aud = true;
        }
        if saw_vid && saw_aud {
            break;
        }
    }
    assert!(saw_vid);
}

#[test]
fn ts_d31_forward_only_seek_needs_reopen_and_resume() {
    let src = RecordingSource::from_fixture("ts_h264_aac.ts", false);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open fwd");
    let outcome = d.seek(1_000_000).expect("seek fwd");
    assert_eq!(outcome, SeekOutcome::NeedsReopen { time_us: 1_000_000 });

    // Resume with matching stream + StartsAt shifts timestamps.
    let src2 = RecordingSource::from_fixture("ts_h264_aac.ts", false);
    d.resume(src2, Timeline::StartsAt(300_000_000))
        .expect("resume");
    let pkt = d.read_packet().expect("read").expect("pkt");
    let pts = pkt.pts.expect("pts");
    assert!(pts >= 27_000_000, "expected shifted pts >= 300s in 90kHz");

    // Resume with mismatched stream returns NotContinuation and leaves state intact.
    let src_bad = RecordingSource::from_fixture("ts_hevc_ac3.ts", false);
    let err = d.resume(src_bad, Timeline::Continues).unwrap_err();
    assert!(matches!(err, Error::NotContinuation));
    assert_eq!(d.tracks()[0].codec.codec, CodecId::H264);
}

#[test]
fn ts_d35_limit_exceeded_reports_error_and_recovers() {
    let src = RecordingSource::from_fixture("ts_h264_aac.ts", true);
    let limits = Limits {
        max_packet_size: 200, // smaller than video keyframes
        max_ts_open_probe_bytes: 8 * 1024,
        ..Limits::default()
    };
    let mut d = TsDemuxer::open(src, HeapAllocator, limits).expect("open");
    let mut saw_limit_err = false;
    let mut packets_after = 0;
    for _ in 0..500 {
        match d.read_packet() {
            Ok(Some(_)) => packets_after += 1,
            Ok(None) => break,
            Err(Error::LimitExceeded { .. }) => saw_limit_err = true,
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    assert!(saw_limit_err, "expected LimitExceeded error");
    assert!(
        packets_after > 0,
        "should continue reading after LimitExceeded"
    );
}

#[test]
fn ts_d32_seek_landing_matches_sequential_scan() {
    for fixture in ["ts_h264_aac.ts", "ts_hevc_ac3.ts", "m2ts_h264_ac3.m2ts"] {
        // Sequential scan to collect all video keyframes as ground truth.
        let src_seq = RecordingSource::from_fixture(fixture, true);
        let mut d_seq = TsDemuxer::open(src_seq, HeapAllocator, Limits::default()).expect("open");
        let vid_id = d_seq
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .expect("video track")
            .id;
        let mut keyframes: Vec<(i64, Vec<u8>)> = Vec::new();
        while let Some(p) = d_seq.read_packet().expect("read seq") {
            if p.track_id == vid_id
                && p.keyframe
                && let Some(pts) = p.pts.or(p.dts)
            {
                keyframes.push((pts, p.data.as_slice().to_vec()));
            }
        }
        assert!(
            !keyframes.is_empty(),
            "{fixture}: expected at least one video keyframe"
        );

        let first_pts = keyframes[0].0;
        let last_pts = keyframes.last().unwrap().0;
        let targets_90k = [
            0,
            first_pts,
            first_pts + (last_pts - first_pts) / 3,
            first_pts + (last_pts - first_pts) / 2,
            first_pts + ((last_pts - first_pts) * 3) / 4,
            last_pts,
            last_pts + 90_000,
        ];

        let src = RecordingSource::from_fixture(fixture, true);
        let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open seek");
        for &target_90k in &targets_90k {
            let target_us = (i128::from(target_90k) * 1_000_000 / 90_000) as i64;
            let SeekOutcome::Done { .. } = d.seek(target_us).expect("seek") else {
                panic!("{fixture}: expected Done");
            };
            let first_vid = loop {
                let p = d.read_packet().expect("read").expect("video pkt");
                if p.track_id == vid_id {
                    break p;
                }
            };
            let expected = keyframes
                .iter()
                .rfind(|(pts, _)| *pts <= target_90k)
                .unwrap_or(&keyframes[0]);
            assert!(
                first_vid.keyframe,
                "{fixture} target_90k={target_90k}: first video packet must be keyframe"
            );
            assert_eq!(
                first_vid.pts.or(first_vid.dts),
                Some(expected.0),
                "{fixture} target_90k={target_90k}: landed pts mismatch"
            );
            assert_eq!(
                first_vid.data.as_slice(),
                expected.1.as_slice(),
                "{fixture} target_90k={target_90k}: landed packet bytes mismatch"
            );
        }
    }
}

struct FileSeekSource {
    file: std::fs::File,
    len: u64,
}

impl FileSeekSource {
    fn open(path: &str) -> Self {
        let file = std::fs::File::open(path).expect("open long ts");
        let len = file.metadata().expect("metadata").len();
        Self { file, len }
    }
}

impl ByteSource for FileSeekSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        use std::io::{Read, Seek, SeekFrom};
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| IoError::Other(e.to_string()))?;
        self.file
            .read(buf)
            .map_err(|e| IoError::Other(e.to_string()))
    }

    fn size(&self) -> Option<u64> {
        Some(self.len)
    }

    fn seekable(&self) -> bool {
        true
    }
}

#[test]
#[ignore]
fn verify_long_1080p_ts_seeks() {
    let path = std::env::var("HUITZIL_LONG_TS").expect("set HUITZIL_LONG_TS");
    // 12 targets spread across the 10-minute file, including 300s and off-keyframe targets.
    let targets_s: [i64; 12] = [0, 10, 60, 123, 185, 240, 300, 301, 417, 480, 540, 585];
    let src = FileSeekSource::open(&path);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    let vid_id = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .expect("video track")
        .id;
    let aud_id = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Audio)
        .map(|t| t.id);

    for &t_s in &targets_s {
        let target_us = t_s * 1_000_000;
        let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek") else {
            panic!("t={t_s}s: expected Done");
        };
        let first_vid = loop {
            let p = d.read_packet().expect("read").expect("video pkt");
            if p.track_id == vid_id {
                break p;
            }
        };
        assert!(first_vid.keyframe, "t={t_s}s: first video must be keyframe");
        let first_pts = first_vid.pts.expect("video pts");
        let target_90k = t_s * 90_000;
        assert!(
            first_pts <= target_90k || t_s == 0,
            "t={t_s}s: first_pts={first_pts} > target_90k={target_90k}"
        );
        if let Some(aid) = aud_id {
            let mut saw_audio = false;
            for _ in 0..500 {
                if let Some(p) = d.read_packet().expect("read") {
                    if p.track_id == aid {
                        if let Some(apts) = p.pts {
                            let floor_ts = first_vid.dts.unwrap_or(first_pts);
                            assert!(
                                apts >= floor_ts,
                                "t={t_s}s: audio pts {apts} < landed dts/pts {floor_ts}"
                            );
                        }
                        saw_audio = true;
                        break;
                    }
                } else {
                    break;
                }
            }
            assert!(saw_audio, "t={t_s}s: expected audio packet after seek");
        }
        // Print deterministic summary for cross-commit byte-identity verification.
        let mut h: u64 = 0xcbf29ce484222325;
        for &b in first_vid.data.as_slice() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        eprintln!(
            "TARGET={t_s} landed_us={landed_us} pts={first_pts} kf={} len={} fnv1a={h:016x}",
            first_vid.keyframe,
            first_vid.data.len()
        );
    }
}

#[test]
fn ts_d32_seek_hold_byte_cap_bounds_buffered_packets() {
    // Compare an unconstrained seek against one with a tiny `max_ts_seek_hold_bytes`.
    let src_full = RecordingSource::from_fixture("ts_h264_aac.ts", true);
    let mut d_full = TsDemuxer::open(src_full, HeapAllocator, Limits::default()).expect("open");
    let SeekOutcome::Done {
        landed_us: full_landed_us,
    } = d_full.seek(5_000_000).expect("seek full")
    else {
        panic!("expected Done");
    };

    let src_cap = RecordingSource::from_fixture("ts_h264_aac.ts", true);
    let limits = Limits {
        max_ts_seek_hold_bytes: 256,
        ..Limits::default()
    };
    let mut d_cap = TsDemuxer::open(src_cap, HeapAllocator, limits).expect("open cap");
    let SeekOutcome::Done {
        landed_us: cap_landed_us,
    } = d_cap.seek(5_000_000).expect("seek cap")
    else {
        panic!("expected Done");
    };
    // The byte cap stops the landing scan before reaching the later keyframe.
    assert!(
        cap_landed_us < full_landed_us,
        "expected byte cap to stop scan earlier: cap={cap_landed_us}, full={full_landed_us}"
    );
    // Playback still continues cleanly after the capped seek.
    let mut count = 0usize;
    while d_cap.read_packet().expect("read").is_some() {
        count += 1;
        if count >= 10 {
            break;
        }
    }
    assert!(count > 0, "expected packets after byte-capped seek");
}

#[test]
fn ts_d32_search_then_landing_hints() {
    let src = RecordingSource::from_fixture("ts_h264_aac.ts", true);
    let hints = src.hints.clone();
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    hints.lock().unwrap().clear();
    d.seek(2_500_000).unwrap();
    assert_eq!(
        *hints.lock().unwrap(),
        [
            TransportHint::SeekTarget { offset: 0, len: 0 },
            TransportHint::SeekTarget {
                offset: 0,
                len: 41_736
            }
        ]
    );
}

// Repeat the fixture's video PES packets with advancing timestamps. Null packets
// stretch GOPs beyond the first landing window without changing the codec data.
fn padded_video(irregular: bool) -> Vec<u8> {
    let fixture = fs::read(fixture_path("ts_h264_aac.ts")).unwrap();
    let mut data = fixture[..564].to_vec();
    let mut null = [0xff; 188];
    null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    let mut cc = 0u8;
    let mut frame = 0;
    for cycle in 0..6 {
        for unit in fixture[564..].as_chunks::<188>().0 {
            if unit[1] & 31 != 1 || unit[2] != 0 {
                continue;
            }
            let mut t = unit.to_vec();
            t[3] = (t[3] & 0xf0) | cc;
            cc = (cc + 1) % 16;
            if t[1] & 64 != 0 {
                let pay = if t[3] & 32 != 0 { 5 + t[4] as usize } else { 4 };
                for j in [pay + 9, pay + 14] {
                    let v = &mut t[j..j + 5];
                    let delta =
                        cycle * 180000u64 + if irregular && frame >= 175 { 90000 } else { 0 };
                    let ticks = delta
                        + ((v[1] as u64) << 22)
                        + (((v[2] >> 1) as u64) << 15)
                        + ((v[3] as u64) << 7)
                        + (v[4] >> 1) as u64;
                    v[1] = (ticks >> 22) as u8;
                    v[2] = ((ticks >> 14) as u8) | 1;
                    v[3] = (ticks >> 7) as u8;
                    v[4] = ((ticks << 1) as u8) | 1;
                }
                let count = if irregular && (80..110).contains(&frame) {
                    700
                } else {
                    350
                };
                for i in 0..count {
                    let mut pad = null;
                    if irregular && frame == 135 && i < 10 {
                        pad[0] = 0;
                    }
                    data.extend_from_slice(&pad);
                }
                frame += 1;
            }
            data.extend_from_slice(&t);
        }
    }
    data
}

#[test]
fn long_gop_search_budget_and_sequential_landing() {
    use std::sync::atomic::Ordering;
    for irregular in [false, true] {
        let data = padded_video(irregular);
        let open = |src| TsDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
        let mut seq = open(RecordingSource::new(data.clone(), true));
        let mut keys = vec![];
        while let Some(p) = seq.read_packet().unwrap() {
            if p.keyframe {
                keys.push((p.pts.unwrap(), p.data.as_slice().to_vec()));
            }
        }
        assert!(keys.len() >= 24);
        let src = RecordingSource::new(data, true);
        let probes = src.probe_reads.clone();
        let mut d = open(src);
        for step in 0..40 {
            let target = 2_000_000 + step * 270_000;
            probes.store(0, Ordering::Relaxed);
            let outcome = d.seek(target).unwrap();
            let expected = keys.iter().rfind(|k| k.0 <= target * 9 / 100).unwrap();
            let p = d.read_packet().unwrap().unwrap();
            assert_eq!(p.pts, Some(expected.0), "{irregular} {target} {outcome:?}");
            assert_eq!(p.data.as_slice(), expected.1);
            let reads = probes.load(Ordering::Relaxed);
            assert!(
                reads <= if irregular { 16 } else { 8 },
                "{irregular} {target} {reads} probe reads"
            );
        }
    }
}

#[test]
fn history_seek_window() {
    let src = RecordingSource::new(padded_video(false), true);
    let hints = src.hints.clone();
    let reads = src.reads.clone();
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    for _ in 0..60 {
        d.read_packet().unwrap().unwrap();
    }
    for (target, start, bytes) in [
        (6_200_000, 7_258_868, 1_285_420),
        (6_400_000, 7_921_568, 954_121),
    ] {
        hints.lock().unwrap().clear();
        reads.lock().unwrap().clear();
        d.seek(target).unwrap();
        let hints = hints.lock().unwrap();
        assert!(
            matches!(hints.as_slice(), [
            TransportHint::SeekTarget { len: 0, .. },
            TransportHint::WillRead { offset, len, priority: huitzil_core::HintPriority::Now },
            TransportHint::SeekTarget { offset: landing, .. }
        ] if *offset == start && *len == bytes && *landing == start),
            "{hints:?}"
        );
        let reads = reads.lock().unwrap();
        // Three head and two tail reads establish the interpolation bounds.
        assert!(reads.len() > 5);
        assert!(
            reads
                .iter()
                .skip(5)
                .all(|&(off, n)| off >= start && off + n as u64 <= start + bytes),
            "{reads:?}"
        );
    }
}

#[test]
fn history_matches_fresh_and_sequential() {
    for irregular in [false, true] {
        let data = padded_video(irregular);
        let open = || {
            TsDemuxer::open(
                RecordingSource::new(data.clone(), true),
                HeapAllocator,
                Limits {
                    max_ts_open_probe_bytes: 512 * 1024,
                    ..Limits::default()
                },
            )
            .unwrap()
        };
        let mut seq = open();
        let mut packets = vec![];
        while let Some(p) = seq.read_packet().unwrap() {
            packets.push(p);
        }
        let mut warm = open();
        for _ in 0..60 {
            warm.read_packet().unwrap().unwrap();
        }
        for target in [6_200_000, 9_300_000, 4_100_000, 6_400_000, 0, 16_000_000] {
            let mut fresh = open();
            assert_eq!(warm.seek(target).unwrap(), fresh.seek(target).unwrap());
            let idx = packets
                .iter()
                .rposition(|p| p.keyframe && p.pts.unwrap() <= target * 9 / 100)
                .unwrap_or(0);
            for expected in packets[idx..].iter().take(12) {
                for d in [&mut fresh, &mut warm] {
                    let p = d.read_packet().unwrap().unwrap();
                    assert_eq!(
                        (p.track_id, p.pts, p.dts, p.keyframe),
                        (
                            expected.track_id,
                            expected.pts,
                            expected.dts,
                            expected.keyframe
                        )
                    );
                    assert_eq!(p.data.as_slice(), expected.data.as_slice());
                }
            }
        }
    }
}

#[test]
fn history_respects_short_landing_budget() {
    let data = padded_video(false);
    let open = || {
        let src = RecordingSource::new(data.clone(), true);
        let hints = src.hints.clone();
        let d = TsDemuxer::open(
            src,
            HeapAllocator,
            Limits {
                max_ts_seek_drop_packets: 5,
                max_ts_open_probe_bytes: 512 * 1024,
                ..Limits::default()
            },
        )
        .unwrap();
        (d, hints)
    };
    let (mut warm, warm_hints) = open();
    for _ in 0..60 {
        warm.read_packet().unwrap().unwrap();
    }
    let (mut fresh, fresh_hints) = open();
    warm_hints.lock().unwrap().clear();
    fresh_hints.lock().unwrap().clear();
    assert_eq!(
        warm.seek(6_300_000).unwrap(),
        fresh.seek(6_300_000).unwrap()
    );
    assert_eq!(*warm_hints.lock().unwrap(), *fresh_hints.lock().unwrap());
}

#[test]
fn history_after_seeks_and_m2ts_resume() {
    let data = padded_video(false);
    let src = RecordingSource::new(data.clone(), true);
    let hints = src.hints.clone();
    let mut d = TsDemuxer::open(
        src,
        HeapAllocator,
        Limits {
            max_ts_open_probe_bytes: 512 * 1024,
            ..Limits::default()
        },
    )
    .unwrap();
    hints.lock().unwrap().clear();
    d.seek(6_200_000).unwrap();
    assert!(matches!(
        hints.lock().unwrap().as_slice(),
        [
            TransportHint::SeekTarget { len: 0, .. },
            TransportHint::WillRead {
                offset: 7_397_280,
                len: 1_048_576,
                ..
            },
            TransportHint::SeekTarget {
                offset: 7_428_820,
                ..
            },
            TransportHint::SeekTarget {
                offset: 6_380_156,
                len: 1_048_664
            }
        ]
    ));
    for t in [6_400_000, 6_800_000, 7_200_000] {
        d.seek(t).unwrap();
    }
    hints.lock().unwrap().clear();
    d.seek(6_200_000).unwrap();
    assert_eq!(hints.lock().unwrap().len(), 3);

    let mut m2ts = Vec::new();
    for unit in data.as_chunks::<188>().0 {
        m2ts.extend_from_slice(&[0; 4]);
        m2ts.extend_from_slice(unit);
    }
    let src = RecordingSource::new(m2ts, true);
    let hints = src.hints.clone();
    d.resume(src, Timeline::StartsAt(20_000_000)).unwrap();
    hints.lock().unwrap().clear();
    d.seek(26_200_000).unwrap();
    assert!(matches!(
        hints.lock().unwrap()[1],
        TransportHint::WillRead { len: 1_048_576, .. }
    ));
    for _ in 0..60 {
        d.read_packet().unwrap().unwrap();
    }
    hints.lock().unwrap().clear();
    assert_eq!(
        d.seek(26_200_000).unwrap(),
        SeekOutcome::Done {
            landed_us: 25_880_000
        }
    );
    let hints = hints.lock().unwrap();
    assert_eq!(hints.len(), 3);
    assert!(matches!(hints[1], TransportHint::WillRead { offset, .. } if offset % 192 == 0));
}

// A straight-line estimate over the whole file lands well before the target's bytes here.
#[test]
fn history_window_covers_late_vbr_target() {
    let mut data = padded_video(false);
    let mut null = [0xff; 188];
    null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    data.splice(188 * 25000..188 * 25000, null.repeat(2200));
    let limits = Limits {
        max_ts_open_probe_bytes: 512 * 1024,
        ..Limits::default()
    };
    let open = |src| TsDemuxer::open(src, HeapAllocator, limits).unwrap();
    let mut seq = open(RecordingSource::new(data.clone(), true));
    let mut expected = None;
    while let Some(p) = seq.read_packet().unwrap() {
        if p.keyframe && p.pts.unwrap() <= 558_000 {
            expected = Some(p);
        }
    }
    let expected = expected.unwrap();
    let mut fresh = open(RecordingSource::new(data.clone(), true));
    let src = RecordingSource::new(data, true);
    let reads = src.reads.clone();
    let hints = src.hints.clone();
    let mut d = open(src);
    for _ in 0..60 {
        d.read_packet().unwrap().unwrap();
    }
    hints.lock().unwrap().clear();
    reads.lock().unwrap().clear();
    assert_eq!(d.seek(6_200_000).unwrap(), fresh.seek(6_200_000).unwrap());
    {
        let hints = hints.lock().unwrap();
        let Some(&TransportHint::WillRead { offset, len, .. }) = hints.get(1) else {
            panic!("no window: {hints:?}")
        };
        assert_eq!(hints.len(), 3, "{hints:?}");
        let reads = reads.lock().unwrap();
        let scan = reads.iter().position(|&(_, n)| n == 65536).unwrap();
        assert!(
            reads[scan..]
                .iter()
                .all(|&(off, n)| off >= offset && off + n as u64 <= offset + len),
            "{reads:?}"
        );
    }
    for demuxer in [&mut fresh, &mut d] {
        let p = demuxer.read_packet().unwrap().unwrap();
        assert_eq!(p.pts, expected.pts);
        assert_eq!(p.data.as_slice(), expected.data.as_slice());
    }
}

#[test]
fn ts_d33_audio_before_keyframe() {
    let mut src = RecordingSource::from_fixture("ts_h264_aac.ts", true);
    // Put the first audio PES (units 43..52) ahead of the video.
    src.data[3 * 188..52 * 188].rotate_right(9 * 188);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    let audio = d.tracks()[1].id;
    let mut times = Vec::new();
    while let Some(p) = d.read_packet().unwrap() {
        if p.track_id == audio {
            times.push(p.pts.unwrap());
        }
    }
    for target in [0, 1_600_000] {
        let SeekOutcome::Done { landed_us } = d.seek(target).unwrap() else {
            panic!()
        };
        let expected = times
            .iter()
            .copied()
            .find(|t| t * 1_000_000 / 90_000 >= landed_us)
            .unwrap();
        let first = std::iter::from_fn(|| d.read_packet().unwrap())
            .find(|p| p.track_id == audio)
            .unwrap();
        assert_eq!(first.pts, Some(expected), "target {target}");
    }
}
