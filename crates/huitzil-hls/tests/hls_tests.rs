// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};
use huitzil_hls::{
    Error, HlsDemuxer, MediaPlaylist, OpenOptions, Playlist, RequestKind, SeekOutcome,
    SegmentFetcher, SegmentRequest, parse,
};
use huitzil_transport_http::{HttpConfig, HttpSource, Mode};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The addresses in a playlist are resolved with `/`, also on Windows.
fn address(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

struct RangeFileSource {
    file: File,
    base: u64,
    len: u64,
    pos: u64,
}

impl RangeFileSource {
    fn open(path: &str, byte_range: Option<(u64, u64)>) -> Result<Self, IoError> {
        let clean = path.split('?').next().unwrap_or(path);
        let mut file = File::open(clean).map_err(IoError::from)?;
        let file_len = file.metadata().map_err(IoError::from)?.len();
        let (base, len) = match byte_range {
            Some((off, l)) => (off, l.min(file_len.saturating_sub(off))),
            None => (0, file_len),
        };
        if base > 0 {
            file.seek(SeekFrom::Start(base))?;
        }
        Ok(Self {
            file,
            base,
            len,
            pos: 0,
        })
    }
}

impl ByteSource for RangeFileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if offset >= self.len {
            return Ok(0);
        }
        let abs = self.base.saturating_add(offset);
        if self.pos != offset {
            self.file.seek(SeekFrom::Start(abs))?;
            self.pos = offset;
        }
        let remaining = (self.len - offset) as usize;
        let to_read = buf.len().min(remaining);
        let n = self.file.read(&mut buf[..to_read])?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.len)
    }

    fn seekable(&self) -> bool {
        true
    }
}

struct LocalFetcher {
    upcoming_seqs: Vec<u64>,
    opened_seqs: Vec<u64>,
}

impl LocalFetcher {
    fn new() -> Self {
        Self {
            upcoming_seqs: Vec::new(),
            opened_seqs: Vec::new(),
        }
    }
}

impl SegmentFetcher for LocalFetcher {
    type Source = RangeFileSource;

    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
        if let RequestKind::Media { sequence } = req.kind {
            self.opened_seqs.push(sequence);
        }
        RangeFileSource::open(req.uri, req.byte_range)
    }

    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        if let RequestKind::Media { sequence } = req.kind {
            self.upcoming_seqs.push(sequence);
        }
    }
}

fn read_all_packets<F: SegmentFetcher>(demuxer: &mut HlsDemuxer<F, HeapAllocator>) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Some(pkt) = demuxer.read_packet().expect("read_packet failed") {
        out.push(pkt);
    }
    out
}

fn open_fixture(name: &str, uri_suffix: &str) -> HlsDemuxer<LocalFetcher, HeapAllocator> {
    let m3u8_path = fixtures_dir().join(name).join("index.m3u8");
    let bytes = fs::read(&m3u8_path).expect("read fixture playlist");
    let uri = format!("{}{}", address(&m3u8_path), uri_suffix);
    let Playlist::Media(pl) = parse(&bytes, &uri).expect("parse playlist") else {
        panic!("expected media playlist");
    };
    HlsDemuxer::open(LocalFetcher::new(), HeapAllocator, Limits::default(), pl)
        .expect("open HlsDemuxer")
}

#[test]
fn parity_ts_and_fmp4_fixtures() {
    let mut ts = open_fixture("ts_vod", "");
    assert_eq!(ts.tracks().len(), 2);
    let ts_pkts = read_all_packets(&mut ts);
    assert_eq!(ts_pkts.len(), 350);
    assert!(ts.take_diagnostics().is_empty());

    let mut fmp4 = open_fixture("fmp4_vod", "");
    assert_eq!(fmp4.tracks().len(), 2);
    let fmp4_pkts = read_all_packets(&mut fmp4);
    assert_eq!(fmp4_pkts.len(), 350);
    assert!(fmp4.take_diagnostics().is_empty());

    // Byte-range fixture must produce identical packets to ts_vod.
    let mut br = open_fixture("byterange", "");
    let br_pkts = read_all_packets(&mut br);
    assert_eq!(br_pkts.len(), ts_pkts.len());
    for (a, b) in br_pkts.iter().zip(ts_pkts.iter()) {
        assert_eq!(a.track_id, b.track_id);
        assert_eq!(a.pts, b.pts);
        assert_eq!(a.dts, b.dts);
        assert_eq!(a.data.as_slice(), b.data.as_slice());
    }

    // EXT-X-DEFINE QUERYPARAM fixture must also produce identical packets to ts_vod.
    let mut def = open_fixture("define_queryparam", "?dir=ts_vod");
    let def_pkts = read_all_packets(&mut def);
    assert_eq!(def_pkts.len(), ts_pkts.len());
    assert_eq!(def_pkts[0].data.as_slice(), ts_pkts[0].data.as_slice());
}

#[test]
fn discontinuity_maps_timeline_monotonically() {
    let mut d = open_fixture("discontinuity", "");
    let pkts = read_all_packets(&mut d);
    assert_eq!(pkts.len(), 236);
    assert!(d.take_diagnostics().is_empty());

    // Video track PTS must be strictly increasing across the discontinuity.
    let video_id = d.tracks()[0].id;
    let video_pts: Vec<i64> = pkts
        .iter()
        .filter(|p| p.track_id == video_id)
        .filter_map(|p| p.pts)
        .collect();
    assert!(video_pts.len() >= 50);
    for w in video_pts.windows(2) {
        assert!(
            w[1] > w[0],
            "non-monotonic video PTS across discontinuity: {} -> {}",
            w[0],
            w[1]
        );
    }
}

#[test]
fn seek_between_keyframes_and_step_back() {
    // 1. Seek between keyframes on ts_vod.
    let mut d = open_fixture("ts_vod", "");
    let video_id = d.tracks()[0].id;
    let first_pkt = d.read_packet().unwrap().unwrap();
    let base_us = first_pkt.pts.unwrap() * 1_000_000 / 90_000;

    // Seek to 3.0s into the stream (between 2.0s and 4.0s keyframes).
    let target = base_us + 3_000_000;
    let SeekOutcome::Done { landed_us } = d.seek(target).expect("seek failed") else {
        panic!("HLS seek must return SeekOutcome::Done");
    };
    assert!(landed_us <= target, "landed {landed_us} > target {target}");
    let after_seek = d.read_packet().unwrap().unwrap();
    assert_eq!(after_seek.track_id, video_id);
    assert!(
        after_seek.keyframe,
        "first video packet after seek must be keyframe"
    );

    // 2. Seek before start.
    let SeekOutcome::Done {
        landed_us: start_landed,
    } = d.seek(0).expect("seek before start")
    else {
        panic!("expected Done");
    };
    assert!(start_landed >= base_us - 50_000);

    // 3. Seek past end.
    let SeekOutcome::Done { .. } = d.seek(base_us + 60_000_000).expect("seek past end") else {
        panic!("expected Done");
    };

    // 4. Seek with nominal (wrong) EXTINF that requires stepping back (`HLS-D13`).
    // In nominal_extinf, EXTINF claims 1.0s per segment, but real segments are 2.0s each.
    // Seeking to base_us + 1.5s initially picks seg1 (starts at +2.0s > +1.5s) and must step back to seg0!
    let mut nom = open_fixture("nominal_extinf", "");
    let nom_target = base_us + 1_500_000;
    let SeekOutcome::Done {
        landed_us: nom_landed,
    } = nom.seek(nom_target).expect("nominal seek failed")
    else {
        panic!("expected Done");
    };
    assert!(
        nom_landed <= nom_target,
        "step-back seek should land at or before target: landed={nom_landed}, target={nom_target}"
    );
}

#[test]
fn seek_into_post_discontinuity_run_matches_sequential_pts() {
    let mut seq = open_fixture("discontinuity", "");
    let video_id = seq.tracks()[0].id;
    let seq_pkts = read_all_packets(&mut seq);
    let seq_video_keyframes: Vec<&Packet> = seq_pkts
        .iter()
        .filter(|p| p.track_id == video_id && p.keyframe)
        .collect();
    assert!(
        seq_video_keyframes.len() >= 2,
        "expected at least 2 video keyframes across discontinuity"
    );
    // The second keyframe is the start of run1.
    let run1_kf = seq_video_keyframes[1];
    let run1_kf_pts = run1_kf.pts.expect("run1 keyframe pts");
    let run1_kf_us = run1_kf_pts * 1_000_000 / 90_000;

    // Seek slightly past run1's start (e.g. +0.5s) and verify we land on run1's keyframe with exact same PTS.
    let mut d = open_fixture("discontinuity", "");
    let SeekOutcome::Done { landed_us } = d.seek(run1_kf_us + 500_000).expect("seek into run1")
    else {
        panic!("expected Done");
    };
    assert_eq!(landed_us, run1_kf_us);
    let after = d.read_packet().unwrap().unwrap();
    assert_eq!(after.track_id, video_id);
    assert!(after.keyframe);
    assert_eq!(after.pts, Some(run1_kf_pts));
    assert_eq!(after.data.as_slice(), run1_kf.data.as_slice());

    // Also verify with nominal (wrong) EXTINF: after sequential reading records observed starts,
    // seeking into the post-discontinuity run matches sequential PTS exactly.
    let mut nom = open_fixture("nominal_extinf_discontinuity", "");
    let nom_video_id = nom.tracks()[0].id;
    let nom_pkts = read_all_packets(&mut nom);
    let nom_kfs: Vec<&Packet> = nom_pkts
        .iter()
        .filter(|p| p.track_id == nom_video_id && p.keyframe)
        .collect();
    assert!(nom_kfs.len() >= 2);
    let nom_run1_kf = nom_kfs[1];
    let nom_run1_pts = nom_run1_kf.pts.expect("nom run1 kf pts");
    let nom_run1_us = nom_run1_pts * 1_000_000 / 90_000;

    let SeekOutcome::Done {
        landed_us: nom_landed,
    } = nom
        .seek(nom_run1_us + 500_000)
        .expect("seek into nominal post-discontinuity run")
    else {
        panic!("expected Done");
    };
    assert_eq!(nom_landed, nom_run1_us);
    let nom_after = nom.read_packet().unwrap().unwrap();
    assert_eq!(nom_after.track_id, nom_video_id);
    assert!(nom_after.keyframe);
    assert_eq!(nom_after.pts, Some(nom_run1_pts));
}

#[test]
fn discontinuity_with_different_pids_remaps_track_ids() {
    let mut d = open_fixture("discontinuity_pids", "");
    let valid_ids: Vec<u32> = d.tracks().iter().map(|t| t.id).collect();
    assert_eq!(valid_ids.len(), 2);

    let pkts = read_all_packets(&mut d);
    assert_eq!(pkts.len(), 236);
    for pkt in &pkts {
        assert!(
            valid_ids.contains(&pkt.track_id),
            "packet track_id {} not in tracks {:?}",
            pkt.track_id,
            valid_ids
        );
    }
}

#[test]
fn retry_mid_segment_read_error_on_forward_only_source() {
    struct MidFailSource {
        inner: RangeFileSource,
        fail_at: Option<u64>,
        broken: bool,
    }
    impl ByteSource for MidFailSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            if self.broken {
                return Err(IoError::Other("stream permanently broken".to_string()));
            }
            if let Some(limit) = self.fail_at {
                if offset >= limit {
                    self.broken = true;
                    return Err(IoError::Other("mid-segment stream drop".to_string()));
                }
                let max_n = (limit - offset) as usize;
                let n = buf.len().min(max_n);
                return self.inner.read_at(offset, &mut buf[..n]);
            }
            self.inner.read_at(offset, buf)
        }
        fn size(&self) -> Option<u64> {
            None
        }
        fn seekable(&self) -> bool {
            false
        }
    }

    struct MidFailFetcher {
        failed_once: bool,
    }
    impl SegmentFetcher for MidFailFetcher {
        type Source = MidFailSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            let inner = RangeFileSource::open(req.uri, req.byte_range)?;
            let fail_at = if let RequestKind::Media { sequence: 2 } = req.kind
                && !self.failed_once
            {
                self.failed_once = true;
                Some(8192)
            } else {
                None
            };
            Ok(MidFailSource {
                inner,
                fail_at,
                broken: false,
            })
        }
    }

    let mut baseline = open_fixture("ts_vod", "");
    let expected = read_all_packets(&mut baseline);

    let m3u8_path = fixtures_dir().join("ts_vod/index.m3u8");
    let bytes = fs::read(&m3u8_path).unwrap();
    let Playlist::Media(pl) = parse(&bytes, &address(&m3u8_path)).unwrap() else {
        panic!("expected media");
    };
    let mut flaky = HlsDemuxer::open(
        MidFailFetcher { failed_once: false },
        HeapAllocator,
        Limits::default(),
        pl,
    )
    .unwrap();

    let mut actual = Vec::new();
    let mut saw_io_err = false;
    loop {
        match flaky.read_packet() {
            Ok(Some(pkt)) => actual.push(pkt),
            Ok(None) => break,
            Err(Error::Io(_)) => {
                saw_io_err = true;
            }
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    assert!(saw_io_err, "expected mid-segment IoError");
    assert_eq!(actual.len(), expected.len());
    for (a, b) in actual.iter().zip(expected.iter()) {
        assert_eq!(a.track_id, b.track_id);
        assert_eq!(a.pts, b.pts);
        assert_eq!(a.data.as_slice(), b.data.as_slice());
    }
}

#[test]
fn seek_stops_and_lands_without_dropping_packets_at_hold_limit() {
    let m3u8_path = fixtures_dir().join("ts_vod/index.m3u8");
    let bytes = fs::read(&m3u8_path).unwrap();
    let Playlist::Media(pl) = parse(&bytes, &address(&m3u8_path)).unwrap() else {
        panic!("expected media");
    };

    // Reference sequential read of the whole playlist.
    let mut seq = HlsDemuxer::open(
        LocalFetcher::new(),
        HeapAllocator,
        Limits::default(),
        pl.clone(),
    )
    .unwrap();
    let seq_pkts = read_all_packets(&mut seq);
    let primary_id = seq.tracks()[0].id;
    let base_us = seq_pkts[0].pts.unwrap() * 1_000_000 / 90_000;

    let limits = Limits {
        max_hls_seek_hold_packets: 2,
        ..Limits::default()
    };
    let mut d = HlsDemuxer::open(LocalFetcher::new(), HeapAllocator, limits, pl).unwrap();
    let _ = d.read_packet().unwrap().unwrap();
    let SeekOutcome::Done { landed_us } = d.seek(base_us + 3_000_000).expect("seek should succeed")
    else {
        panic!("expected Done");
    };
    let diags = d.take_diagnostics();
    assert!(
        diags.iter().any(|dg| dg.rule == "HLS-D13"),
        "expected HLS-D13 diagnostic when max_hls_seek_hold_packets is reached"
    );

    let after_seek = read_all_packets(&mut d);
    assert!(!after_seek.is_empty());

    // Every primary packet from the landed keyframe onward must arrive without gaps.
    let after_primary: Vec<_> = after_seek
        .iter()
        .filter(|p| p.track_id == primary_id)
        .collect();
    let ref_start = seq_pkts
        .iter()
        .position(|p| {
            p.track_id == primary_id
                && p.keyframe
                && p.pts.map(|t| t * 1_000_000 / 90_000) == Some(landed_us)
        })
        .expect("landed_us should match a primary keyframe in sequential read");
    let ref_primary: Vec<_> = seq_pkts[ref_start..]
        .iter()
        .filter(|p| p.track_id == primary_id)
        .collect();
    assert_eq!(after_primary.len(), ref_primary.len());
    for (a, b) in after_primary.iter().zip(ref_primary.iter()) {
        assert_eq!(a.pts, b.pts);
        assert_eq!(a.data.as_slice(), b.data.as_slice());
    }
}

#[test]
fn gap_segment_is_skipped_with_diagnostic() {
    let mut d = open_fixture("gap", "");
    let pkts = read_all_packets(&mut d);
    // seg0 + seg2 (seg1 is GAP and skipped without fetching missing.ts).
    assert!(!pkts.is_empty());
    let diags = d.take_diagnostics();
    assert!(
        diags.iter().any(|dg| dg.rule == "HLS-D16"),
        "expected HLS-D16 diagnostic for GAP segment"
    );
}

#[test]
fn encrypted_playlist_returns_unsupported() {
    let m3u8_path = fixtures_dir().join("encrypted/index.m3u8");
    let bytes = fs::read(&m3u8_path).unwrap();
    let Playlist::Media(pl) = parse(&bytes, &address(&m3u8_path)).unwrap() else {
        panic!("expected media");
    };
    let err = match HlsDemuxer::open(LocalFetcher::new(), HeapAllocator, Limits::default(), pl) {
        Ok(_) => panic!("expected encrypted playlist to fail"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Unsupported(_)));
}

type Files = std::collections::HashMap<String, Vec<u8>>;

/// Minimal FIPS 197 AES-128-CBC + PKCS#7 encryptor for test fixture encryption.
fn encrypt_cbc(key: [u8; 16], mut iv: [u8; 16], plain: &[u8]) -> Vec<u8> {
    const SBOX: [u8; 256] = [
        0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab,
        0x76, 0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4,
        0x72, 0xc0, 0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71,
        0xd8, 0x31, 0x15, 0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2,
        0xeb, 0x27, 0xb2, 0x75, 0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6,
        0xb3, 0x29, 0xe3, 0x2f, 0x84, 0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb,
        0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf, 0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45,
        0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8, 0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5,
        0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2, 0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44,
        0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73, 0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a,
        0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb, 0xe0, 0x32, 0x3a, 0x0a, 0x49,
        0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79, 0xe7, 0xc8, 0x37, 0x6d,
        0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08, 0xba, 0x78, 0x25,
        0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a, 0x70, 0x3e,
        0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e, 0xe1,
        0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
        0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb,
        0x16,
    ];
    const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];
    let xtime = |x: u8| (x << 1) ^ (((x >> 7) & 1) * 0x1b);
    let mut rk = [[0u8; 16]; 11];
    rk[0] = key;
    for r in 1..=10 {
        let p = rk[r - 1];
        let mut t = [
            SBOX[usize::from(p[13])] ^ RCON[r - 1],
            SBOX[usize::from(p[14])],
            SBOX[usize::from(p[15])],
            SBOX[usize::from(p[12])],
        ];
        for i in 0..4 {
            t[i] ^= p[i];
        }
        rk[r][0..4].copy_from_slice(&t);
        for w in 1..4 {
            for i in 0..4 {
                rk[r][w * 4 + i] = rk[r][(w - 1) * 4 + i] ^ p[w * 4 + i];
            }
        }
    }
    let pad = 16 - (plain.len() % 16);
    let mut padded = plain.to_vec();
    padded.resize(plain.len() + pad, pad as u8);
    let mut out = Vec::with_capacity(padded.len());
    for &chunk in padded.as_chunks::<16>().0 {
        let mut s = chunk;
        for i in 0..16 {
            s[i] ^= iv[i] ^ rk[0][i];
        }
        for (r, round_key) in rk.iter().enumerate().skip(1) {
            for b in &mut s {
                *b = SBOX[usize::from(*b)];
            }
            // ShiftRows
            let t = s[1];
            s[1] = s[5];
            s[5] = s[9];
            s[9] = s[13];
            s[13] = t;
            s.swap(2, 10);
            s.swap(6, 14);
            let t = s[15];
            s[15] = s[11];
            s[11] = s[7];
            s[7] = s[3];
            s[3] = t;
            if r < 10 {
                for col in s.as_chunks_mut::<4>().0 {
                    let (a0, a1, a2, a3) = (col[0], col[1], col[2], col[3]);
                    let tmp = a0 ^ a1 ^ a2 ^ a3;
                    col[0] ^= tmp ^ xtime(a0 ^ a1);
                    col[1] ^= tmp ^ xtime(a1 ^ a2);
                    col[2] ^= tmp ^ xtime(a2 ^ a3);
                    col[3] ^= tmp ^ xtime(a3 ^ a0);
                }
            }
            for (b, &k) in s.iter_mut().zip(round_key.iter()) {
                *b ^= k;
            }
        }
        iv = s;
        out.extend_from_slice(&s);
    }
    out
}

fn list(text: &str, address: &str) -> MediaPlaylist {
    let Playlist::Media(list) = parse(text.as_bytes(), address).unwrap() else {
        panic!("expected media");
    };
    list
}

/// The segments of `ts_vod` as they are and encrypted, each with a list of its own.
fn encrypted_vod() -> (Files, [MediaPlaylist; 2]) {
    let ts_dir = fixtures_dir().join("ts_vod");
    let plain_m3u8 = fs::read(ts_dir.join("index.m3u8")).unwrap();
    let Playlist::Media(plain_pl) =
        parse(&plain_m3u8, &address(&ts_dir.join("index.m3u8"))).unwrap()
    else {
        panic!("expected media");
    };
    // Encrypt every segment with a 16-byte key and implicit sequence-number IV.
    let key: [u8; 16] = *b"HuitzilAes128Key";
    let mut files = Files::new();
    files.insert("https://example.test/key.bin".into(), key.to_vec());
    let mut enc_m3u8 = String::from(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n",
    );
    for (i, seg) in plain_pl.segments.iter().enumerate() {
        let raw = fs::read(seg.uri.strip_prefix("file://").unwrap_or(&seg.uri)).unwrap();
        let mut iv = [0u8; 16];
        iv[8..16].copy_from_slice(&(i as u64).to_be_bytes());
        let cipher = encrypt_cbc(key, iv, &raw);
        let name = format!("seg{i}.ts");
        files.insert(format!("https://example.test/{name}"), cipher);
        files.insert(format!("https://example.test/plain/{name}"), raw);
        enc_m3u8.push_str(&format!("#EXTINF:{},\n{name}\n", seg.duration_secs));
    }
    enc_m3u8.push_str("#EXT-X-ENDLIST\n");

    let plain = enc_m3u8.replace("#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n", "");
    let lists = [
        list(&plain, "https://example.test/plain/index.m3u8"),
        list(&enc_m3u8, "https://example.test/index.m3u8"),
    ];
    (files, lists)
}

/// Stands for the setup segment in `MemState::fail`.
const SETUP: u64 = u64::MAX;
/// Forward only. `fail` cuts one segment once, `closed` refuses one as long as it is set.
#[derive(Clone, Default)]
struct MemFetcher(std::rc::Rc<MemState>);
#[derive(Default)]
struct MemState {
    files: Files,
    fail: std::cell::Cell<Option<(u64, u64)>>,
    closed: std::cell::Cell<Option<u64>>,
}
struct MemSrc(Vec<u8>, Option<u64>);
impl ByteSource for MemSrc {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if self.1.is_some_and(|cut| offset >= cut) {
            return Err(IoError::Other("cut".into()));
        }
        let start = (offset as usize).min(self.0.len());
        let end = self.1.map_or(self.0.len(), |cut| cut as usize);
        let n = (end - start).min(buf.len());
        buf[..n].copy_from_slice(&self.0[start..start + n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
}
impl SegmentFetcher for MemFetcher {
    type Source = MemSrc;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
        let mut cut = None;
        let sequence = match req.kind {
            RequestKind::Media { sequence } => Some(sequence),
            RequestKind::Init => req.uri.ends_with(".mp4").then_some(SETUP),
        };
        if sequence.is_some() && self.0.closed.get() == sequence {
            return Err(IoError::Other("refused".into()));
        }
        if let Some((n, at)) = self.0.fail.get()
            && Some(n) == sequence
        {
            self.0.fail.set(None);
            cut = Some(at);
        }
        let data = self.0.files.get(req.uri).expect("known address").clone();
        Ok(MemSrc(data, cut))
    }
}
type Shape = (u32, Option<i64>, Option<i64>, Vec<u8>);
/// Reads up to `most` packets and passes over errors of the network, but not endlessly.
fn shapes(d: &mut HlsDemuxer<MemFetcher, HeapAllocator>, most: usize) -> (Vec<Shape>, usize) {
    let (mut out, mut errors) = (vec![], 0);
    while out.len() < most {
        match d.read_packet() {
            Ok(Some(p)) => out.push((p.track_id, p.pts, p.dts, p.data.as_slice().to_vec())),
            Ok(None) => break,
            Err(Error::Io(_)) if errors < 10 => errors += 1,
            Err(e) => panic!("{e}"),
        }
    }
    (out, errors)
}

#[test]
fn aes128_like_the_plain_segments() {
    let (files, lists) = encrypted_vod();
    // Whole, then with a segment cut in the middle of a block, at a block and before its first byte (HLS-D17).
    for fail in [None, Some((1, 8199)), Some((1, 8192)), Some((2, 0))] {
        let [plain, encrypted] = lists.clone().map(|list| {
            let net = MemFetcher(std::rc::Rc::new(MemState {
                files: files.clone(),
                ..Default::default()
            }));
            net.0.fail.set(fail);
            let mut d =
                HlsDemuxer::open(net, HeapAllocator, Limits::default(), list).expect("opens");
            let (packets, errors) = shapes(&mut d, usize::MAX);
            assert_eq!(errors, usize::from(fail.is_some()));
            packets
        });
        assert!(plain.len() > 100);
        assert!(
            plain == encrypted,
            "{fail:?}: {} {}",
            plain.len(),
            encrypted.len()
        );
    }
}

/// HLS-D47: `fmp4_vod` with a setup segment of its own for the last segment and another key there.
#[test]
fn aes128_setup_segments_with_changing_keys() {
    let dir = fixtures_dir().join("fmp4_vod");
    let keys = [*b"HuitzilAes128Key", *b"TheKeyAfterThat!"];
    let iv = |n: u8| std::array::from_fn(|i| n + i as u8);
    let mut files = Files::new();
    for (file, name, key, n) in [
        ("init.mp4", "init0.mp4", 0, 1),
        ("seg0.m4s", "seg0.m4s", 0, 1),
        ("seg1.m4s", "seg1.m4s", 0, 1),
        ("init.mp4", "init1.mp4", 1, 7),
        ("seg2.m4s", "seg2.m4s", 1, 7),
    ] {
        let raw = fs::read(dir.join(file)).unwrap();
        let encrypted = encrypt_cbc(keys[key], iv(n), &raw);
        files.insert(format!("https://example.test/{name}"), encrypted);
        files.insert(format!("https://example.test/plain/{name}"), raw);
    }
    for (i, key) in keys.iter().enumerate() {
        files.insert(format!("https://example.test/key{i}"), key.to_vec());
    }
    let tag = |i: usize, n| {
        let iv: String = iv(n).iter().map(|b: &u8| format!("{b:02x}")).collect();
        format!("#EXT-X-KEY:METHOD=AES-128,URI=\"key{i}\",IV=0x{iv}\n")
    };
    let text = |first: &str, second: &str| {
        format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
             {first}#EXT-X-MAP:URI=\"init0.mp4\"\n#EXTINF:2,\nseg0.m4s\n#EXTINF:2,\nseg1.m4s\n\
             {second}#EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:2,\nseg2.m4s\n#EXT-X-ENDLIST\n"
        )
    };
    let lists = [
        list(&text("", ""), "https://example.test/plain/index.m3u8"),
        list(
            &text(&tag(0, 1), &tag(1, 7)),
            "https://example.test/index.m3u8",
        ),
    ];
    // Whole, then with the setup segment cut in the middle of a block and before its first byte.
    for fail in [None, Some((SETUP, 1003)), Some((SETUP, 0))] {
        let [plain, encrypted] = lists.clone().map(|list| {
            let net = MemFetcher(std::rc::Rc::new(MemState {
                files: files.clone(),
                ..Default::default()
            }));
            let state = net.0.clone();
            let mut d =
                HlsDemuxer::open(net, HeapAllocator, Limits::default(), list).expect("opens");
            state.fail.set(fail);
            shapes(&mut d, usize::MAX)
        });
        assert!(plain.0.len() > 100);
        assert_eq!(plain.1, usize::from(fail.is_some()));
        assert!(plain == encrypted, "{fail:?}");
    }

    // Only a key that comes before the setup segment is for it.
    let clear = text("", "").replace(
        "#EXTINF:2,\nseg0",
        &format!("{}#EXTINF:2,\nseg0", tag(0, 1)),
    );
    let mut mixed = list(&clear, "https://example.test/index.m3u8");
    mixed.segments.truncate(2);
    let raw = files["https://example.test/plain/init0.mp4"].clone();
    files.insert("https://example.test/init0.mp4".into(), raw);
    let net = MemFetcher(std::rc::Rc::new(MemState {
        files,
        ..Default::default()
    }));
    let mut d = HlsDemuxer::open(net, HeapAllocator, Limits::default(), mixed).expect("opens");
    assert!(shapes(&mut d, usize::MAX).0.len() > 100);

    // Without an IV there is no sequence number to take instead.
    let no_iv = text(
        "#EXT-X-KEY:METHOD=AES-128,URI=\"key0\"\n",
        "#EXT-X-KEY:METHOD=NONE\n",
    );
    let list = list(&no_iv, "https://example.test/index.m3u8");
    let opened = HlsDemuxer::open(
        MemFetcher::default(),
        HeapAllocator,
        Limits::default(),
        list,
    );
    assert!(matches!(opened, Err(Error::Unsupported(_))));
}

#[test]
fn aes128_goes_on_after_a_failed_skip() {
    let (files, lists) = encrypted_vod();
    let [plain, encrypted] = lists.map(|mut list| {
        list.end_list = false;
        let net = MemFetcher(std::rc::Rc::new(MemState {
            files: files.clone(),
            ..Default::default()
        }));
        let state = net.0.clone();
        let target = 1_000_000
            * list.segments[..2]
                .iter()
                .map(|s| s.duration_secs as i64)
                .sum::<i64>();
        let mut d = HlsDemuxer::open(net, HeapAllocator, Limits::default(), list).expect("opens");
        let (mut packets, _) = shapes(&mut d, 5);
        state.closed.set(Some(2));
        assert!(d.seek(d.start_us() + target + 500_000).is_err());
        state.closed.set(None);
        packets.extend(shapes(&mut d, 60).0);
        packets
    });
    assert!(plain.len() > 60);
    assert!(plain == encrypted);
}

#[test]
fn times_of_the_opening() {
    let (files, [plain, _]) = encrypted_vod();
    let net = MemFetcher(std::rc::Rc::new(MemState {
        files,
        ..Default::default()
    }));
    let ago = std::time::Duration::from_millis(500);
    let mut options = OpenOptions::default();
    options.asked_at = std::time::Instant::now().checked_sub(ago);
    let mut d = HlsDemuxer::open_with(net, HeapAllocator, Limits::default(), plain, options)
        .expect("opens");
    let t = d.open_timings();
    assert!(t.playlist_us >= Some(500_000) && t.first_segment_byte_us >= t.playlist_us);
    // TS has no setup segment.
    assert_eq!((t.init_us, t.first_packet_us), (None, None));
    d.read_packet().unwrap().unwrap();
    let first = d.open_timings();
    assert!(first.first_packet_us >= t.first_segment_byte_us);
    d.read_packet().unwrap().unwrap();
    assert_eq!(d.open_timings(), first);

    let mut d = open_fixture("fmp4_vod", "");
    d.read_packet().unwrap().unwrap();
    let t = d.open_timings();
    assert_eq!(t.playlist_us, None); // nobody said when it was asked for
    assert!(t.init_us.is_some() && t.init_us <= t.first_segment_byte_us);
    assert_eq!(d.repair_stats(), Default::default());
}

#[test]
fn error_messages_never_leak_uri_or_query() {
    let secret_uri = "https://secret.example.invalid/private/index.m3u8?token=SUPER_SECRET_TOKEN";
    let err = parse(b"not a playlist", secret_uri).unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("SUPER_SECRET_TOKEN"));
    assert!(!msg.contains("secret.example.invalid"));
}

#[test]
fn retry_after_transient_fetch_error() {
    struct FlakyFetcher {
        failed_once: bool,
    }
    impl SegmentFetcher for FlakyFetcher {
        type Source = RangeFileSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            if let RequestKind::Media { sequence: 2 } = req.kind
                && !self.failed_once
            {
                self.failed_once = true;
                return Err(IoError::Other("transient network error".to_string()));
            }
            RangeFileSource::open(req.uri, req.byte_range)
        }
    }

    let mut baseline = open_fixture("ts_vod", "");
    let expected = read_all_packets(&mut baseline);

    let m3u8_path = fixtures_dir().join("ts_vod/index.m3u8");
    let bytes = fs::read(&m3u8_path).unwrap();
    let Playlist::Media(pl) = parse(&bytes, &address(&m3u8_path)).unwrap() else {
        panic!("expected media");
    };
    let mut flaky = HlsDemuxer::open(
        FlakyFetcher { failed_once: false },
        HeapAllocator,
        Limits::default(),
        pl,
    )
    .unwrap();

    let mut actual = Vec::new();
    let mut saw_io_err = false;
    loop {
        match flaky.read_packet() {
            Ok(Some(pkt)) => actual.push(pkt),
            Ok(None) => break,
            Err(Error::Io(_)) => {
                saw_io_err = true;
                // Retry immediately on next read_packet() (`HLS-D17`).
            }
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    assert!(saw_io_err, "expected at least one transient IoError");
    assert_eq!(actual.len(), expected.len());
    for (a, b) in actual.iter().zip(expected.iter()) {
        assert_eq!(a.track_id, b.track_id);
        assert_eq!(a.pts, b.pts);
        assert_eq!(a.data.as_slice(), b.data.as_slice());
    }
}

#[test]
fn event_playlist_grows_across_reloads() {
    let dir = fixtures_dir().join("ts_vod");
    let uri = address(&dir.join("event.m3u8"));

    let pl0 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:2.0,\nseg1.ts\n";
    let pl2 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:2.0,\nseg1.ts\n#EXTINF:2.0,\nseg2.ts\n#EXT-X-ENDLIST\n";

    struct EventFetcher {
        reloads: VecDeque<Option<Vec<u8>>>,
    }
    impl SegmentFetcher for EventFetcher {
        type Source = RangeFileSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            RangeFileSource::open(req.uri, req.byte_range)
        }
        fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
            Ok(self.reloads.pop_front().flatten())
        }
    }

    let Playlist::Media(initial) = parse(pl0.as_bytes(), &uri).unwrap() else {
        panic!("expected media");
    };
    let fetcher = EventFetcher {
        reloads: VecDeque::from(vec![
            None, // triggers Error::NotReady
            Some(pl2.as_bytes().to_vec()),
        ]),
    };
    let mut d = HlsDemuxer::open(fetcher, HeapAllocator, Limits::default(), initial).unwrap();

    let mut pkts = Vec::new();
    let mut saw_not_ready = false;
    loop {
        match d.read_packet() {
            Ok(Some(p)) => pkts.push(p),
            Ok(None) => break,
            Err(Error::NotReady) => saw_not_ready = true,
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    assert!(saw_not_ready, "expected Error::NotReady before reload");
    assert_eq!(pkts.len(), 350);

    // An EVENT that drops one segment without adding another is still growing.
    let live_pl = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\nseg1.ts\n";
    let Playlist::Media(init2) = parse(pl0.as_bytes(), &uri).unwrap() else {
        panic!("expected media");
    };
    let mut d2 = HlsDemuxer::open(
        EventFetcher {
            reloads: VecDeque::from(vec![Some(live_pl.as_bytes().to_vec())]),
        },
        HeapAllocator,
        Limits::default(),
        init2,
    )
    .unwrap();
    loop {
        match d2.read_packet() {
            Ok(Some(_)) => {}
            Err(Error::NotReady) => break,
            _ => panic!("expected NotReady"),
        }
    }
    assert_eq!(d2.segment_count(), 1);
}

#[test]
fn ext_x_start_seeks_on_open() {
    let dir = fixtures_dir().join("ts_vod");
    let uri = address(&dir.join("start.m3u8"));
    let m3u8 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-START:TIME-OFFSET=2.5,PRECISE=YES\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:2.0,\nseg1.ts\n#EXTINF:2.0,\nseg2.ts\n#EXT-X-ENDLIST\n";
    let Playlist::Media(pl) = parse(m3u8.as_bytes(), &uri).unwrap() else {
        panic!("expected media");
    };
    let mut d =
        HlsDemuxer::open(LocalFetcher::new(), HeapAllocator, Limits::default(), pl).unwrap();
    let pkts = read_all_packets(&mut d);
    // Starting at ~2.5s skips seg0 (~2s), so fewer than 350 packets are returned.
    assert!(
        pkts.len() < 300 && pkts.len() > 100,
        "got {} packets",
        pkts.len()
    );
}

#[test]
fn upcoming_is_at_most_one_ahead() {
    let m3u8_path = fixtures_dir().join("ts_vod/index.m3u8");
    let bytes = fs::read(&m3u8_path).unwrap();
    let Playlist::Media(pl) = parse(&bytes, &address(&m3u8_path)).unwrap() else {
        panic!("expected media");
    };

    let max_ahead = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let max_ahead_clone = Arc::clone(&max_ahead);
    struct TrackingFetcher {
        last_opened: Option<u64>,
        max_ahead: Arc<std::sync::atomic::AtomicU64>,
    }
    impl SegmentFetcher for TrackingFetcher {
        type Source = RangeFileSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            if let RequestKind::Media { sequence } = req.kind {
                self.last_opened = Some(sequence);
            }
            RangeFileSource::open(req.uri, req.byte_range)
        }
        fn upcoming(&mut self, req: &SegmentRequest<'_>) {
            if let (Some(cur), RequestKind::Media { sequence }) = (self.last_opened, req.kind) {
                let diff = sequence.saturating_sub(cur);
                self.max_ahead.fetch_max(diff, Ordering::Relaxed);
            }
        }
    }

    let mut d = HlsDemuxer::open(
        TrackingFetcher {
            last_opened: None,
            max_ahead: max_ahead_clone,
        },
        HeapAllocator,
        Limits::default(),
        pl,
    )
    .unwrap();
    let _ = read_all_packets(&mut d);
    assert_eq!(max_ahead.load(Ordering::Relaxed), 1);
}

#[test]
fn fuzz_truncated_and_mutated_inputs_never_panic() {
    // Simple deterministic LCG for reproducible fuzzing without external deps.
    let mut seed: u64 = 0x5EED_CAFE_1234_5678;
    let mut next_u64 = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed
    };

    let base_playlist = fs::read(fixtures_dir().join("fmp4_vod/index.m3u8")).unwrap();
    let base_seg = fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap();

    // 300 playlist mutations & truncations.
    for i in 0..300 {
        let mut data = base_playlist.clone();
        if i % 3 == 0 {
            let cut = (next_u64() as usize) % (data.len() + 1);
            data.truncate(cut);
        } else {
            let flips = 1 + ((next_u64() as usize) % 8);
            for _ in 0..flips {
                if !data.is_empty() {
                    let pos = (next_u64() as usize) % data.len();
                    data[pos] = (next_u64() & 0xFF) as u8;
                }
            }
        }
        let _ = parse(&data, "https://example.com/fuzz/index.m3u8?k=v");
    }

    // 200 segment mutations & truncations fed through HlsDemuxer.
    struct MemSource {
        data: Vec<u8>,
    }
    impl ByteSource for MemSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.data[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }
        fn seekable(&self) -> bool {
            false
        }
    }
    struct MemFetcher(Vec<u8>);
    impl SegmentFetcher for MemFetcher {
        type Source = MemSource;
        fn open(&mut self, _req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            Ok(MemSource {
                data: self.0.clone(),
            })
        }
    }

    let min_pl = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
    for i in 0..200 {
        let mut seg = base_seg.clone();
        if i % 2 == 0 {
            let cut = (next_u64() as usize) % (seg.len().min(4096) + 1);
            seg.truncate(cut);
        } else {
            let flips = 1 + ((next_u64() as usize) % 16);
            for _ in 0..flips {
                let pos = (next_u64() as usize) % seg.len();
                seg[pos] ^= (next_u64() & 0xFF) as u8;
            }
        }
        let Playlist::Media(pl) = parse(min_pl, "https://example.com/index.m3u8").unwrap() else {
            unreachable!();
        };
        if let Ok(mut d) = HlsDemuxer::open(MemFetcher(seg), HeapAllocator, Limits::default(), pl) {
            for _ in 0..16 {
                match d.read_packet() {
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
        }
    }
}

#[test]
fn integration_fmp4_over_local_http_with_huitzil_transport_http() {
    let root = fixtures_dir().join("fmp4_vod");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local http");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let root_srv = root.clone();

    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut req_buf = [0u8; 2048];
                    let n = stream.read(&mut req_buf).unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req_str
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let file_name = path.trim_start_matches('/');
                    let file_path = root_srv.join(file_name);
                    if let Ok(body) = fs::read(&file_path) {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&body);
                    } else {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    struct HttpFetcher;
    impl SegmentFetcher for HttpFetcher {
        type Source = HttpSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            HttpSource::open(HttpConfig::new(req.uri), Mode::Progressive)
        }
    }

    let pl_bytes = fs::read(root.join("index.m3u8")).unwrap();
    let pl_uri = format!("http://{addr}/index.m3u8");
    let Playlist::Media(pl) = parse(&pl_bytes, &pl_uri).unwrap() else {
        panic!("expected media");
    };

    let mut d = HlsDemuxer::open(HttpFetcher, HeapAllocator, Limits::default(), pl).unwrap();
    let http_pkts = read_all_packets(&mut d);

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    // Compare against local file-backed fmp4_vod.
    let mut local = open_fixture("fmp4_vod", "");
    let local_pkts = read_all_packets(&mut local);
    assert_eq!(http_pkts.len(), local_pkts.len());
    for (a, b) in http_pkts.iter().zip(local_pkts.iter()) {
        assert_eq!(a.track_id, b.track_id);
        assert_eq!(a.pts, b.pts);
        assert_eq!(a.data.as_slice(), b.data.as_slice());
    }
}

#[test]
fn nominal_extinf_discontinuity_continues_from_packets() {
    let mut d = open_fixture("nominal_extinf_discontinuity", "");
    let video_id = d.tracks()[0].id;
    let pkts = read_all_packets(&mut d);
    assert!(d.take_diagnostics().is_empty());

    let video_pts: Vec<i64> = pkts
        .iter()
        .filter(|p| p.track_id == video_id)
        .filter_map(|p| p.pts)
        .collect();
    assert!(video_pts.len() >= 50);

    // Strictly increasing across the discontinuity, with no >1-frame jump or overlap
    // (EXTINF was 1.0s for a 2.0s segment, which previously caused a -1.0s backward jump).
    for w in video_pts.windows(2) {
        let diff_ticks = w[1] - w[0];
        assert!(
            diff_ticks > 0 && diff_ticks <= 9_000,
            "unexpected video PTS step across nominal-EXTINF discontinuity: {} -> {} (diff={})",
            w[0],
            w[1],
            diff_ticks
        );
    }
}

#[test]
fn overlap_drops_repeated_packets_with_single_diagnostic() {
    let mut d = open_fixture("ts_overlap", "");
    let track_ids: Vec<u32> = d.tracks().iter().map(|t| t.id).collect();
    let pkts = read_all_packets(&mut d);

    // Every track's emitted DTS (or PTS) must be strictly increasing.
    for &tid in &track_ids {
        let dts_list: Vec<i64> = pkts
            .iter()
            .filter(|p| p.track_id == tid)
            .filter_map(|p| p.dts.or(p.pts))
            .collect();
        assert!(!dts_list.is_empty());
        for w in dts_list.windows(2) {
            assert!(
                w[1] > w[0],
                "track {tid} DTS not strictly increasing after overlap drop: {} -> {}",
                w[0],
                w[1]
            );
        }
    }

    // seg0 is 0..2s (30 video frames at 15fps), seg1 is 1..3s (30 frames, 1s overlap).
    // After dropping the 1s overlap, we should have ~45 video frames (definitely < 55).
    let video_count = pkts.iter().filter(|p| p.track_id == track_ids[0]).count();
    assert!(
        (40..=50).contains(&video_count),
        "expected ~45 video packets after dropping 1s overlap, got {video_count}"
    );

    let diags = d.take_diagnostics();
    let overlap_diags: Vec<_> = diags.iter().filter(|dg| dg.rule == "HLS-D19").collect();
    assert_eq!(
        overlap_diags.len(),
        1,
        "expected exactly one HLS-D19 diagnostic, got {overlap_diags:?}"
    );
    assert_eq!(overlap_diags[0].offset, 1);
    assert!(overlap_diags[0].track.is_some());
}

#[test]
fn large_backward_jump_passes_through_with_diagnostic() {
    let mut d = open_fixture("ts_backward_jump", "");
    let video_id = d.tracks()[0].id;
    let pkts = read_all_packets(&mut d);

    let video_pts_us: Vec<i64> = pkts
        .iter()
        .filter(|p| p.track_id == video_id)
        .filter_map(|p| p.pts)
        .map(|ticks| ticks * 1_000_000 / 90_000)
        .collect();

    // Both segments (around 70s and around 10s) must be passed through, not dropped.
    assert!(
        video_pts_us.len() >= 55,
        "expected ~60 video packets (both segments kept), got {}",
        video_pts_us.len()
    );
    assert!(
        video_pts_us.iter().any(|&t| t >= 69_000_000),
        "missing seg0 timestamps (~70s)"
    );
    assert!(
        video_pts_us.iter().any(|&t| t <= 15_000_000),
        "missing seg1 timestamps (~10s)"
    );

    let diags = d.take_diagnostics();
    assert!(
        diags
            .iter()
            .any(|dg| dg.rule == "HLS-D19" && dg.offset == 1),
        "expected HLS-D19 diagnostic for large backward jump, got {diags:?}"
    );
}

#[test]
fn seek_uses_observed_segment_starts_to_avoid_step_back() {
    struct CountingFetcher {
        opens: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl SegmentFetcher for CountingFetcher {
        type Source = RangeFileSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            if let RequestKind::Media { .. } = req.kind {
                self.opens.fetch_add(1, Ordering::Relaxed);
            }
            RangeFileSource::open(req.uri, req.byte_range)
        }
    }

    let m3u8_path = fixtures_dir().join("nominal_extinf/index.m3u8");
    let bytes = fs::read(&m3u8_path).unwrap();
    let uri = address(&m3u8_path);

    // 1. Fresh demuxer: seeking to base + 1.5s with EXTINF=1.0s guesses seg1, then steps back to seg0 (2 opens).
    let opens_cold = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let Playlist::Media(pl_cold) = parse(&bytes, &uri).unwrap() else {
        panic!("expected media");
    };
    let mut cold = HlsDemuxer::open(
        CountingFetcher {
            opens: Arc::clone(&opens_cold),
        },
        HeapAllocator,
        Limits::default(),
        pl_cold,
    )
    .unwrap();
    let first_pkt = cold.read_packet().unwrap().unwrap();
    let base_us = first_pkt.pts.unwrap() * 1_000_000 / 90_000;
    let target = base_us + 1_500_000;

    opens_cold.store(0, Ordering::Relaxed);
    let SeekOutcome::Done {
        landed_us: cold_landed,
    } = cold.seek(target).unwrap()
    else {
        panic!("expected Done");
    };
    let cold_seek_opens = opens_cold.load(Ordering::Relaxed);
    assert!(cold_landed <= target);

    // 2. Warm demuxer: read all segments first so observed starts are recorded, then seek to the same target.
    let opens_warm = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let Playlist::Media(pl_warm) = parse(&bytes, &uri).unwrap() else {
        panic!("expected media");
    };
    let mut warm = HlsDemuxer::open(
        CountingFetcher {
            opens: Arc::clone(&opens_warm),
        },
        HeapAllocator,
        Limits::default(),
        pl_warm,
    )
    .unwrap();
    let _ = read_all_packets(&mut warm);

    opens_warm.store(0, Ordering::Relaxed);
    let SeekOutcome::Done {
        landed_us: warm_landed,
    } = warm.seek(target).unwrap()
    else {
        panic!("expected Done");
    };
    let warm_seek_opens = opens_warm.load(Ordering::Relaxed);

    assert_eq!(warm_landed, cold_landed);
    assert!(
        warm_seek_opens < cold_seek_opens,
        "expected fewer segment opens after observing starts: warm={warm_seek_opens}, cold={cold_seek_opens}"
    );
    let after = warm.read_packet().unwrap().unwrap();
    assert!(after.keyframe);
}

#[test]
fn bframes_discontinuity_continues_from_max_pts() {
    let mut d = open_fixture("bframes_discontinuity", "");
    let video_id = d.tracks()[0].id;
    let pkts = read_all_packets(&mut d);
    assert!(d.take_diagnostics().is_empty());

    let video_pkts: Vec<&Packet> = pkts.iter().filter(|p| p.track_id == video_id).collect();
    assert_eq!(video_pkts.len(), 60, "expected 30 + 30 video frames");

    let run0 = &video_pkts[..30];
    let run1 = &video_pkts[30..];

    // Confirm run0 actually contains B-frames (PTS reordered while DTS strictly increases).
    let has_reordered_pts = run0
        .windows(2)
        .any(|w| w[1].pts.unwrap() < w[0].pts.unwrap());
    assert!(has_reordered_pts, "fixture must contain B-frames");
    for w in run0.windows(2) {
        assert!(
            w[1].dts.unwrap() > w[0].dts.unwrap(),
            "run0 DTS must be strictly increasing"
        );
    }

    let max_run0_pts = run0.iter().map(|p| p.pts.unwrap()).max().unwrap();
    let first_run1_pts = run1[0].pts.unwrap();

    // First post-discontinuity PTS must be strictly greater than every pre-discontinuity PTS
    // and within ~1 frame of max_run0_pts + frame_duration (15 fps = 6000 ticks @ 90 kHz).
    let diff = first_run1_pts - max_run0_pts;
    assert!(
        diff > 0 && diff <= 9_000,
        "expected first run1 PTS ({first_run1_pts}) to continue ~1 frame after max run0 PTS ({max_run0_pts}), diff={diff}"
    );
}

#[test]
fn seek_in_large_playlist_is_fast_and_opens_few_segments() {
    let seg0_bytes = Arc::new(fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap());

    struct MemSegSource {
        data: Arc<Vec<u8>>,
    }
    impl ByteSource for MemSegSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.data[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct LargePlaylistFetcher {
        seg_data: Arc<Vec<u8>>,
        opens: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl SegmentFetcher for LargePlaylistFetcher {
        type Source = MemSegSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            if let RequestKind::Media { .. } = req.kind {
                self.opens.fetch_add(1, Ordering::Relaxed);
            }
            Ok(MemSegSource {
                data: Arc::clone(&self.seg_data),
            })
        }
    }

    // Build a 50,000-segment VOD playlist in memory (~1.1 MB).
    const NUM_SEGS: usize = 50_000;
    let mut m3u8 = String::with_capacity(NUM_SEGS * 24 + 128);
    m3u8.push_str("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..NUM_SEGS {
        use std::fmt::Write as _;
        let _ = writeln!(m3u8, "#EXTINF:2.0,\ns{i}.ts");
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");

    let Playlist::Media(pl) = parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media");
    };
    assert_eq!(pl.segments.len(), NUM_SEGS);

    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut d = HlsDemuxer::open(
        LargePlaylistFetcher {
            seg_data: seg0_bytes,
            opens: Arc::clone(&opens),
        },
        HeapAllocator,
        Limits::default(),
        pl,
    )
    .unwrap();

    let first_pkt = d.read_packet().unwrap().unwrap();
    let base_us = first_pkt.pts.unwrap() * 1_000_000 / 90_000;

    // Seek near the end (segment 49,998 of 50,000).
    opens.store(0, Ordering::Relaxed);
    let target_us = base_us + (NUM_SEGS as i64 - 2) * 2_000_000;
    let SeekOutcome::Done { .. } = d.seek(target_us).expect("seek near end") else {
        panic!("expected Done");
    };
    let seek_opens = opens.load(Ordering::Relaxed);
    assert!(
        seek_opens <= 5,
        "expected only a handful of segment opens when seeking near end, got {seek_opens}"
    );
}

/// Clears PTS/DTS flags in PES headers for packets matching `filter_pid` (or all PES packets if `None`).
fn strip_ts_pes_timestamps(ts: &[u8], filter_pid: Option<u16>) -> Vec<u8> {
    let mut out = ts.to_vec();
    for pkt in out.as_chunks_mut::<188>().0 {
        if pkt[0] != 0x47 {
            continue;
        }
        let pusi = (pkt[1] & 0x40) != 0;
        let pid = u16::from(pkt[1] & 0x1F) << 8 | u16::from(pkt[2]);
        if !pusi {
            continue;
        }
        if let Some(target) = filter_pid
            && pid != target
        {
            continue;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 || afc == 2 {
            continue;
        }
        let mut off = 4usize;
        if afc == 3 {
            let af_len = pkt[4] as usize;
            off = 5 + af_len;
        }
        if off + 9 <= 188 && pkt[off] == 0x00 && pkt[off + 1] == 0x00 && pkt[off + 2] == 0x01 {
            // Clear PTS_DTS_flags (top 2 bits of flags byte 7); remaining header bytes act as stuffing.
            pkt[off + 7] &= 0x3F;
        }
    }
    out
}

/// Shifts 33-bit PES PTS/DTS fields by `delta_90k` (wrapping modulo 2^33) while preserving
/// prefix and marker bits.
fn shift_ts_pes_timestamps(ts: &[u8], delta_90k: u64) -> Vec<u8> {
    fn shift_5byte_ts(b: &mut [u8], delta: u64) {
        let prefix = b[0] & 0xF0;
        let ts = ((u64::from(b[0] & 0x0E)) << 29)
            | (u64::from(b[1]) << 22)
            | ((u64::from(b[2] & 0xFE)) << 14)
            | (u64::from(b[3]) << 7)
            | (u64::from(b[4]) >> 1);
        let new_ts = ts.wrapping_add(delta) & ((1u64 << 33) - 1);
        b[0] = prefix | ((((new_ts >> 30) & 0x07) as u8) << 1) | 0x01;
        b[1] = ((new_ts >> 22) & 0xFF) as u8;
        b[2] = ((((new_ts >> 15) & 0x7F) as u8) << 1) | 0x01;
        b[3] = ((new_ts >> 7) & 0xFF) as u8;
        b[4] = (((new_ts & 0x7F) as u8) << 1) | 0x01;
    }

    let mut out = ts.to_vec();
    for pkt in out.as_chunks_mut::<188>().0 {
        if pkt[0] != 0x47 || (pkt[1] & 0x40) == 0 {
            continue;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 || afc == 2 {
            continue;
        }
        let off = if afc == 3 { 5 + pkt[4] as usize } else { 4 };
        if off + 9 > 188 || pkt[off] != 0x00 || pkt[off + 1] != 0x00 || pkt[off + 2] != 0x01 {
            continue;
        }
        let pts_dts_flags = (pkt[off + 7] >> 6) & 0x03;
        if pts_dts_flags == 2 && off + 14 <= 188 {
            shift_5byte_ts(&mut pkt[off + 9..off + 14], delta_90k);
        } else if pts_dts_flags == 3 && off + 19 <= 188 {
            shift_5byte_ts(&mut pkt[off + 9..off + 14], delta_90k);
            shift_5byte_ts(&mut pkt[off + 14..off + 19], delta_90k);
        }
    }
    out
}

#[test]
fn seek_video_without_timestamps_bounds_segments_and_uses_audio_clock() {
    let seg0_bytes = Arc::new(fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap());
    // Template for segments >= 1: video (PID 0x100) PTS/DTS stripped, audio (PID 0x101) intact.
    let seg_no_video_pts = Arc::new(strip_ts_pes_timestamps(&seg0_bytes, Some(0x100)));

    struct MemSource(Arc<Vec<u8>>);
    impl ByteSource for MemSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.0.len() {
                return Ok(0);
            }
            let n = (self.0.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.0[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct ContinuousDamagedFetcher {
        seg0: Arc<Vec<u8>>,
        no_video_pts_template: Arc<Vec<u8>>,
        opens: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl SegmentFetcher for ContinuousDamagedFetcher {
        type Source = MemSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            if let RequestKind::Media { .. } = req.kind {
                self.opens.fetch_add(1, Ordering::Relaxed);
            }
            let idx: u64 = req
                .uri
                .rsplit('/')
                .next()
                .and_then(|name| name.strip_prefix('s'))
                .and_then(|s| s.strip_suffix(".ts"))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            if idx == 0 {
                Ok(MemSource(Arc::clone(&self.seg0)))
            } else {
                // Shift audio timestamps continuously by idx * 2 s (180,000 ticks at 90 kHz).
                let shifted = shift_ts_pes_timestamps(&self.no_video_pts_template, idx * 180_000);
                Ok(MemSource(Arc::new(shifted)))
            }
        }
    }

    const NUM_SEGS: usize = 200;
    let mut m3u8 = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n");
    for i in 0..NUM_SEGS {
        use std::fmt::Write as _;
        let _ = writeln!(m3u8, "#EXTINF:2.0,\ns{i}.ts");
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");
    let Playlist::Media(pl) = parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media");
    };

    // Reference sequential read of segment 10 (the segment containing target_us = base_us + 20.5 s).
    let single_m3u8 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n#EXTINF:2.0,\ns10.ts\n#EXT-X-ENDLIST\n";
    let Playlist::Media(single_pl) =
        parse(single_m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media");
    };
    let mut ref_demux = HlsDemuxer::open(
        ContinuousDamagedFetcher {
            seg0: Arc::clone(&seg0_bytes),
            no_video_pts_template: Arc::clone(&seg_no_video_pts),
            opens: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        },
        HeapAllocator,
        Limits::default(),
        single_pl,
    )
    .unwrap();
    let ref_pkts = read_all_packets(&mut ref_demux);
    // `seg0.ts` starts at video PTS 128090 ticks (1_423_222 µs); segment 10 starts 20 s later.
    let base_us = 128_090i64 * 1_000_000 / 90_000;

    // Note on `max_ts_open_probe_bytes: 64 * 1024`: `TsDemuxer::open` probes up to 4 MiB across
    // the run's concatenated segments looking for video timestamps, which with 39 KB test segments
    // is ~100 segments. Overriding it here isolates the HLS seek hold bound.
    let cases = [
        (
            "tight hold cap",
            Limits {
                max_hls_seek_hold_packets: 128,
                max_ts_open_probe_bytes: 64 * 1024,
                ..Limits::default()
            },
            3usize,
        ),
        (
            "default hold cap",
            Limits {
                max_ts_open_probe_bytes: 64 * 1024,
                ..Limits::default()
            },
            // Phase 1 stops once reading moves past the sought segment (`HLS-D13`), so default
            // hold caps no longer scan dozens of segments.
            3usize,
        ),
        (
            "default limits (no open-probe override)",
            Limits::default(),
            // With no `max_ts_open_probe_bytes` override, `TsDemuxer::open` may probe up to
            // 4 MiB of the run (~100 of these ~39 KB test segments; real segments are megabytes,
            // so 1-2), though here stream discovery finishes within 2 segments and phase 1 stops
            // at the end of the sought segment.
            3usize,
        ),
    ];

    for (label, limits, max_opens) in cases {
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut d = HlsDemuxer::open(
            ContinuousDamagedFetcher {
                seg0: Arc::clone(&seg0_bytes),
                no_video_pts_template: Arc::clone(&seg_no_video_pts),
                opens: Arc::clone(&opens),
            },
            HeapAllocator,
            limits,
            pl.clone(),
        )
        .unwrap();

        opens.store(0, Ordering::Relaxed);
        let seg10_start_us = base_us + 20_000_000;
        let target_us = base_us + 20_500_000;
        let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek should succeed")
        else {
            panic!("expected Done");
        };
        let seek_opens = opens.load(Ordering::Relaxed);
        assert!(
            seek_opens <= max_opens,
            "{label}: expected <= {max_opens} segments opened during seek, got {seek_opens}"
        );
        assert_ne!(landed_us, target_us, "{label}: must not report target_us");
        assert!(
            landed_us <= target_us,
            "{label}: expected landing {landed_us} <= target {target_us}"
        );
        assert!(
            (landed_us - seg10_start_us).abs() <= 2_000_000,
            "{label}: expected landing {landed_us} within 2 s of seg10 start {seg10_start_us}"
        );
        let diags = d.take_diagnostics();
        assert!(
            diags.iter().any(|dg| dg.rule == "HLS-D13"),
            "{label}: expected HLS-D13 diagnostic"
        );

        // Following packets must equal a sequential read of segment 10.
        let mut got = Vec::new();
        for _ in 0..ref_pkts.len() {
            got.push(d.read_packet().unwrap().expect("expected packet"));
        }
        assert_eq!(got.len(), ref_pkts.len(), "{label}: packet count mismatch");
        for (a, b) in got.iter().zip(ref_pkts.iter()) {
            assert_eq!(a.pts, b.pts, "{label}: pts mismatch");
            assert_eq!(
                a.data.as_slice(),
                b.data.as_slice(),
                "{label}: data mismatch"
            );
        }
    }
}

#[test]
fn seek_into_damaged_segment_followed_by_normal_segments_resumes_video() {
    let seg0_bytes = Arc::new(fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap());
    let seg_no_video_pts = Arc::new(strip_ts_pes_timestamps(&seg0_bytes, Some(0x100)));

    struct MemSource(Arc<Vec<u8>>);
    impl ByteSource for MemSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.0.len() {
                return Ok(0);
            }
            let n = (self.0.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.0[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct SingleDamagedFetcher {
        seg0: Arc<Vec<u8>>,
        no_video_pts_template: Arc<Vec<u8>>,
        damaged_idx: u64,
    }
    impl SegmentFetcher for SingleDamagedFetcher {
        type Source = MemSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            let idx: u64 = req
                .uri
                .rsplit('/')
                .next()
                .and_then(|name| name.strip_prefix('s'))
                .and_then(|s| s.strip_suffix(".ts"))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            if idx == 0 {
                Ok(MemSource(Arc::clone(&self.seg0)))
            } else if idx == self.damaged_idx {
                let shifted = shift_ts_pes_timestamps(&self.no_video_pts_template, idx * 180_000);
                Ok(MemSource(Arc::new(shifted)))
            } else {
                let shifted = shift_ts_pes_timestamps(&self.seg0, idx * 180_000);
                Ok(MemSource(Arc::new(shifted)))
            }
        }
    }

    let mut m3u8 = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n");
    for i in 0..15 {
        use std::fmt::Write as _;
        let _ = writeln!(m3u8, "#EXTINF:2.0,\ns{i}.ts");
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");
    let Playlist::Media(pl) = parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media");
    };

    let mut d = HlsDemuxer::open(
        SingleDamagedFetcher {
            seg0: Arc::clone(&seg0_bytes),
            no_video_pts_template: Arc::clone(&seg_no_video_pts),
            damaged_idx: 10,
        },
        HeapAllocator,
        Limits::default(),
        pl,
    )
    .unwrap();

    let video_track_id = d
        .tracks()
        .iter()
        .find(|t| t.kind == huitzil_core::TrackKind::Video)
        .expect("expected video track")
        .id;

    let base_us = 128_090i64 * 1_000_000 / 90_000;
    let seg10_start_us = base_us + 20_000_000;
    let seg11_start_pts_90k = 128_090i64 + 11 * 180_000;
    let target_us = base_us + 20_500_000;

    let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek should succeed") else {
        panic!("expected Done");
    };
    assert_ne!(landed_us, target_us, "must not report target_us");
    assert!(
        landed_us <= target_us,
        "expected landing {landed_us} <= target {target_us}"
    );
    assert!(
        (landed_us - seg10_start_us).abs() <= 2_000_000,
        "expected landing {landed_us} within 2 s of seg10 start {seg10_start_us}"
    );
    let diags = d.take_diagnostics();
    assert!(
        diags.iter().any(|dg| dg.rule == "HLS-D13"),
        "expected HLS-D13 diagnostic when seeking into damaged segment"
    );

    // Subsequent packets must include normal timestamped video packets from segment 11
    // (MPEG-TS packet PTS is in 90 kHz ticks).
    let mut seg11_video_pts = Vec::new();
    while let Some(pkt) = d.read_packet().expect("read_packet should succeed") {
        if pkt.track_id == video_track_id
            && let Some(pts) = pkt.pts
            && pts >= seg11_start_pts_90k - 9_000
        {
            seg11_video_pts.push(pts);
            if seg11_video_pts.len() >= 5 {
                break;
            }
        }
    }
    assert!(
        seg11_video_pts.len() >= 5,
        "expected normal timestamped video packets from segment 11, got {}",
        seg11_video_pts.len()
    );
    assert!(
        (seg11_video_pts[0] - seg11_start_pts_90k).abs() <= 18_000,
        "expected first seg11 video PTS {} near {}",
        seg11_video_pts[0],
        seg11_start_pts_90k
    );
}

#[test]
fn seek_no_timestamps_on_any_track_lands_at_playlist_position() {
    let seg0_bytes = Arc::new(fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap());
    let seg_no_pts = Arc::new(strip_ts_pes_timestamps(&seg0_bytes, None));

    struct MemSource(Arc<Vec<u8>>);
    impl ByteSource for MemSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.0.len() {
                return Ok(0);
            }
            let n = (self.0.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.0[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct NoPtsFetcher {
        seg0: Arc<Vec<u8>>,
        other: Arc<Vec<u8>>,
    }
    impl SegmentFetcher for NoPtsFetcher {
        type Source = MemSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            if req.uri.ends_with("s0.ts") {
                Ok(MemSource(Arc::clone(&self.seg0)))
            } else {
                Ok(MemSource(Arc::clone(&self.other)))
            }
        }
    }

    let mut m3u8 = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n");
    for i in 0..20 {
        use std::fmt::Write as _;
        let _ = writeln!(m3u8, "#EXTINF:2.0,\ns{i}.ts");
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");
    let Playlist::Media(pl) = parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media");
    };

    let mut d = HlsDemuxer::open(
        NoPtsFetcher {
            seg0: seg0_bytes,
            other: seg_no_pts,
        },
        HeapAllocator,
        Limits {
            max_hls_seek_hold_packets: 64,
            ..Limits::default()
        },
        pl,
    )
    .unwrap();

    let first_pkt = d.read_packet().unwrap().unwrap();
    let base_us = first_pkt.pts.unwrap() * 1_000_000 / 90_000;

    // Seek to middle of segment 5 (10.5s after base_us).
    let target_us = base_us + 10_500_000;
    let expected_playlist_us = base_us + 10_000_000;
    let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek should succeed") else {
        panic!("expected Done");
    };
    assert_ne!(landed_us, target_us, "must never report target_us");
    assert_eq!(landed_us, expected_playlist_us);
    let diags = d.take_diagnostics();
    assert!(diags.iter().any(|dg| dg.rule == "HLS-D13"));
}

#[test]
fn seek_stops_and_lands_at_hold_byte_cap() {
    let m3u8_path = fixtures_dir().join("ts_vod/index.m3u8");
    let bytes = fs::read(&m3u8_path).unwrap();
    let Playlist::Media(pl) = parse(&bytes, &address(&m3u8_path)).unwrap() else {
        panic!("expected media");
    };

    let mut seq = HlsDemuxer::open(
        LocalFetcher::new(),
        HeapAllocator,
        Limits::default(),
        pl.clone(),
    )
    .unwrap();
    let seq_pkts = read_all_packets(&mut seq);
    let primary_id = seq.tracks()[0].id;
    let base_us = seq_pkts[0].pts.unwrap() * 1_000_000 / 90_000;

    // Small byte cap triggers well before the default 4096-packet cap.
    let limits = Limits {
        max_hls_seek_hold_bytes: 512,
        ..Limits::default()
    };
    let mut d = HlsDemuxer::open(LocalFetcher::new(), HeapAllocator, limits, pl).unwrap();
    let _ = d.read_packet().unwrap().unwrap();
    let SeekOutcome::Done { landed_us } = d.seek(base_us + 3_000_000).expect("seek should succeed")
    else {
        panic!("expected Done");
    };
    let diags = d.take_diagnostics();
    assert!(
        diags.iter().any(|dg| dg.rule == "HLS-D13"),
        "expected HLS-D13 when max_hls_seek_hold_bytes is reached"
    );

    let after_seek = read_all_packets(&mut d);
    let after_primary: Vec<_> = after_seek
        .iter()
        .filter(|p| p.track_id == primary_id)
        .collect();
    let ref_start = seq_pkts
        .iter()
        .position(|p| {
            p.track_id == primary_id
                && p.keyframe
                && p.pts.map(|t| t * 1_000_000 / 90_000) == Some(landed_us)
        })
        .expect("landed_us should match a primary keyframe");
    let ref_primary: Vec<_> = seq_pkts[ref_start..]
        .iter()
        .filter(|p| p.track_id == primary_id)
        .collect();
    assert_eq!(after_primary.len(), ref_primary.len());
}

#[test]
fn seek_restarting_timestamps_without_discontinuity_is_bounded() {
    let seg0_bytes = Arc::new(fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap());

    struct MemSource(Arc<Vec<u8>>);
    impl ByteSource for MemSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.0.len() {
                return Ok(0);
            }
            let n = (self.0.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.0[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct RestartFetcher {
        seg: Arc<Vec<u8>>,
        opens: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl SegmentFetcher for RestartFetcher {
        type Source = MemSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            if let RequestKind::Media { .. } = req.kind {
                self.opens.fetch_add(1, Ordering::Relaxed);
            }
            Ok(MemSource(Arc::clone(&self.seg)))
        }
    }

    const NUM_SEGS: usize = 200;
    let mut m3u8 = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n");
    for i in 0..NUM_SEGS {
        use std::fmt::Write as _;
        let _ = writeln!(m3u8, "#EXTINF:2.0,\ns{i}.ts");
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");
    let Playlist::Media(pl) = parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media");
    };

    let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut d = HlsDemuxer::open(
        RestartFetcher {
            seg: seg0_bytes,
            opens: Arc::clone(&opens),
        },
        HeapAllocator,
        Limits {
            max_hls_seek_hold_packets: 16,
            ..Limits::default()
        },
        pl,
    )
    .unwrap();

    let first_pkt = d.read_packet().unwrap().unwrap();
    let base_us = first_pkt.pts.unwrap() * 1_000_000 / 90_000;

    opens.store(0, Ordering::Relaxed);
    let target_us = base_us + 20_000_000;
    let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek should succeed") else {
        panic!("expected Done");
    };
    let seek_opens = opens.load(Ordering::Relaxed);
    assert!(
        seek_opens <= 10,
        "expected bounded segment opens when timestamps restart, got {seek_opens}"
    );
    assert_ne!(landed_us, target_us);
    let diags = d.take_diagnostics();
    assert!(diags.iter().any(|dg| dg.rule == "HLS-D13"));
}

#[test]
fn seek_stops_early_using_observed_keyframe_interval() {
    // Pad seg0.ts with MPEG-TS null packets (PID 0x1FFF) in the middle so each 2.0s segment
    // is > 200 KB (well above TsDemuxer's internal read buffer).
    let seg0_raw = fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap();
    let mid = (seg0_raw.len() / 2 / 188) * 188;
    let mut null_pkt = [0xFFu8; 188];
    null_pkt[0] = 0x47;
    null_pkt[1] = 0x1F;
    null_pkt[2] = 0xFF;
    null_pkt[3] = 0x10;
    let pad_seg = |ts: &[u8]| -> Arc<Vec<u8>> {
        let mut out = Vec::with_capacity(ts.len() + 1000 * 188);
        out.extend_from_slice(&ts[..mid]);
        for _ in 0..1000 {
            out.extend_from_slice(&null_pkt);
        }
        out.extend_from_slice(&ts[mid..]);
        Arc::new(out)
    };
    let segs = vec![
        pad_seg(&seg0_raw),
        pad_seg(&shift_ts_pes_timestamps(&seg0_raw, 180_000)),
        pad_seg(&shift_ts_pes_timestamps(&seg0_raw, 360_000)),
    ];

    struct CountingSliceSource {
        data: Arc<Vec<u8>>,
        bytes_read: Arc<std::sync::atomic::AtomicU64>,
    }

    impl ByteSource for CountingSliceSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.data[off..off + n]);
            self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct CountingMemFetcher {
        segs: Vec<Arc<Vec<u8>>>,
        bytes_read: Arc<std::sync::atomic::AtomicU64>,
    }

    impl SegmentFetcher for CountingMemFetcher {
        type Source = CountingSliceSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            let idx = match req.kind {
                RequestKind::Media { sequence } => sequence as usize,
                RequestKind::Init => 0,
            };
            Ok(CountingSliceSource {
                data: Arc::clone(&self.segs[idx]),
                bytes_read: Arc::clone(&self.bytes_read),
            })
        }
    }

    let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXTINF:2.0,
s0.ts
#EXTINF:2.0,
s1.ts
#EXTINF:2.0,
s2.ts
#EXT-X-ENDLIST
";

    let open_counting = |bytes_read: Arc<std::sync::atomic::AtomicU64>| {
        let Playlist::Media(pl) =
            parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
        else {
            panic!("expected media playlist");
        };
        HlsDemuxer::open(
            CountingMemFetcher {
                segs: segs.clone(),
                bytes_read,
            },
            HeapAllocator,
            Limits::default(),
            pl,
        )
        .unwrap()
    };

    // 1. Warm demuxer: read until at least two primary-track keyframes have been observed.
    let warm_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut warm = open_counting(Arc::clone(&warm_bytes));
    let primary_id = warm.tracks()[0].id;
    let mut kf_count = 0usize;
    let mut first_kf_us = None;
    while kf_count < 2 {
        let pkt = warm
            .read_packet()
            .unwrap()
            .expect("expected at least 2 keyframes");
        if pkt.track_id == primary_id && pkt.keyframe {
            if first_kf_us.is_none() {
                first_kf_us = pkt.pts.map(|t| t * 1_000_000 / 90_000);
            }
            kf_count += 1;
        }
    }
    let base_us = first_kf_us.expect("first keyframe should have PTS");
    // Target 3.5s into the stream: between the 2.0s keyframe and 4.0s keyframe.
    let target = base_us + 3_500_000;

    warm_bytes.store(0, Ordering::Relaxed);
    let SeekOutcome::Done {
        landed_us: warm_landed,
    } = warm.seek(target).unwrap()
    else {
        panic!("expected Done");
    };
    let warm_seek_bytes = warm_bytes.load(Ordering::Relaxed);
    assert!(
        warm.take_diagnostics().iter().all(|d| d.rule != "HLS-D13"),
        "early keyframe stop must not emit HLS-D13 diagnostic"
    );

    // 2. Fresh demuxer: no keyframe interval known yet.
    let fresh_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut fresh = open_counting(Arc::clone(&fresh_bytes));
    fresh_bytes.store(0, Ordering::Relaxed);
    let SeekOutcome::Done {
        landed_us: fresh_landed,
    } = fresh.seek(target).unwrap()
    else {
        panic!("expected Done");
    };
    let fresh_seek_bytes = fresh_bytes.load(Ordering::Relaxed);
    assert!(
        fresh.take_diagnostics().iter().all(|d| d.rule != "HLS-D13"),
        "fresh seek should not emit HLS-D13 diagnostic"
    );

    assert_eq!(warm_landed, fresh_landed);
    assert!(warm_landed <= target);
    assert!(
        warm_seek_bytes < fresh_seek_bytes,
        "warm demuxer should read fewer bytes during seek: warm={warm_seek_bytes}, fresh={fresh_seek_bytes}"
    );

    // Following packets must be identical.
    let warm_pkts = read_all_packets(&mut warm);
    let fresh_pkts = read_all_packets(&mut fresh);
    assert_eq!(warm_pkts.len(), fresh_pkts.len());
    for (w, f) in warm_pkts.iter().zip(fresh_pkts.iter()) {
        assert_eq!(w.track_id, f.track_id);
        assert_eq!(w.pts, f.pts);
        assert_eq!(w.dts, f.dts);
        assert_eq!(w.keyframe, f.keyframe);
        assert_eq!(w.data.as_slice(), f.data.as_slice());
    }
}

#[test]
fn seek_when_keyframe_interval_shrinks_still_lands_at_or_before_target() {
    let seg0_bytes = fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap();

    // Build a stream where the first two segments have keyframes 4.0s apart (0s, 4s),
    // and segment 2 has two keyframes 2.0s apart (8s and 10s) inside a 4.0s segment.
    let s0 = Arc::new(seg0_bytes.clone());
    let s1 = Arc::new(shift_ts_pes_timestamps(&seg0_bytes, 360_000)); // +4.0s
    let mut s2_bytes = shift_ts_pes_timestamps(&seg0_bytes, 720_000); // +8.0s
    s2_bytes.extend_from_slice(&shift_ts_pes_timestamps(&seg0_bytes, 900_000)); // +10.0s
    let s2 = Arc::new(s2_bytes);

    struct SliceSource(Arc<Vec<u8>>);
    impl ByteSource for SliceSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.0.len() {
                return Ok(0);
            }
            let n = (self.0.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.0[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct VaryingGopFetcher(Vec<Arc<Vec<u8>>>);
    impl SegmentFetcher for VaryingGopFetcher {
        type Source = SliceSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            let idx = match req.kind {
                RequestKind::Media { sequence } => sequence as usize,
                RequestKind::Init => 0,
            };
            Ok(SliceSource(Arc::clone(&self.0[idx])))
        }
    }

    let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
s0.ts
#EXTINF:4.0,
s1.ts
#EXTINF:4.0,
s2.ts
#EXT-X-ENDLIST
";
    let Playlist::Media(pl) = parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media playlist");
    };

    let mut d = HlsDemuxer::open(
        VaryingGopFetcher(vec![s0, s1, s2]),
        HeapAllocator,
        Limits::default(),
        pl,
    )
    .unwrap();
    let primary_id = d.tracks()[0].id;

    // Read through 2 keyframes (at 0s and +4s) so min_primary_kf_interval_us = 4.0s.
    let mut kf_times = Vec::new();
    while kf_times.len() < 2 {
        let pkt = d.read_packet().unwrap().expect("expected 2 keyframes");
        if pkt.track_id == primary_id && pkt.keyframe {
            kf_times.push(pkt.pts.unwrap() * 1_000_000 / 90_000);
        }
    }
    let base_us = kf_times[0];

    // Seek to +11.0s (inside s2, which has keyframes at +8.0s and +10.0s).
    // With observed interval 4.0s, 8.0s + 4.0s > 11.0s, so seek stops early at +8.0s (<= target).
    let target = base_us + 11_000_000;
    let SeekOutcome::Done { landed_us } = d.seek(target).unwrap() else {
        panic!("expected Done");
    };
    assert!(
        landed_us <= target,
        "landed_us {landed_us} must be <= target {target}"
    );

    let after = read_all_packets(&mut d);
    let primary_after: Vec<_> = after.iter().filter(|p| p.track_id == primary_id).collect();
    assert!(!primary_after.is_empty());
    assert!(primary_after[0].keyframe);
    assert_eq!(
        primary_after[0].pts.unwrap() * 1_000_000 / 90_000,
        landed_us
    );
    // Primary packets must be continuous and reach past the +10.0s keyframe.
    let last_primary_us = primary_after.last().unwrap().pts.unwrap() * 1_000_000 / 90_000;
    assert!(
        last_primary_us >= base_us + 10_000_000,
        "expected continuous playback past +10s keyframe, got {last_primary_us}"
    );
    for w in primary_after.windows(2) {
        assert!(
            w[1].dts.unwrap_or(w[1].pts.unwrap()) >= w[0].dts.unwrap_or(w[0].pts.unwrap()),
            "primary DTS must be non-decreasing after early-stop seek"
        );
    }
}

#[test]
fn seek_non_primary_audio_survives_timestamp_reset_in_same_run() {
    let seg0_raw = fs::read(fixtures_dir().join("ts_vod/seg0.ts")).unwrap();

    // Build a single run (no EXT-X-DISCONTINUITY) of 4 segments (2s each):
    // s0 (+50s), s1 (+52s), then a large backward timestamp reset to s2 (+0s) and s3 (+2s).
    // The 52s backward jump is far larger than the HLS-D19 overlap window (2 * 2s = 4s).
    let s0 = Arc::new(shift_ts_pes_timestamps(&seg0_raw, 50 * 90_000));
    let s1 = Arc::new(shift_ts_pes_timestamps(&seg0_raw, 52 * 90_000));
    let s2 = Arc::new(seg0_raw.clone());
    let s3 = Arc::new(shift_ts_pes_timestamps(&seg0_raw, 2 * 90_000));

    struct SliceSource(Arc<Vec<u8>>);
    impl ByteSource for SliceSource {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let off = offset as usize;
            if off >= self.0.len() {
                return Ok(0);
            }
            let n = (self.0.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.0[off..off + n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    struct MemFetcher(Vec<Arc<Vec<u8>>>);
    impl SegmentFetcher for MemFetcher {
        type Source = SliceSource;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
            let idx = match req.kind {
                RequestKind::Media { sequence } => sequence as usize,
                RequestKind::Init => 0,
            };
            Ok(SliceSource(Arc::clone(&self.0[idx])))
        }
    }

    // Reference sequential read of the post-reset segments [s2, s3] on a fresh demuxer.
    let ref_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXTINF:2.0,
s2.ts
#EXTINF:2.0,
s3.ts
#EXT-X-ENDLIST
";
    let Playlist::Media(ref_pl) =
        parse(ref_m3u8.as_bytes(), "https://example.invalid/ref.m3u8").unwrap()
    else {
        panic!("expected media playlist");
    };
    let mut ref_demuxer = HlsDemuxer::open(
        MemFetcher(vec![Arc::clone(&s2), Arc::clone(&s3)]),
        HeapAllocator,
        Limits::default(),
        ref_pl,
    )
    .unwrap();
    let ref_video_id = ref_demuxer.tracks()[0].id;
    let ref_audio_id = ref_demuxer
        .tracks()
        .iter()
        .find(|t| t.id != ref_video_id)
        .expect("fixture must have an audio track")
        .id;
    let ref_pkts = read_all_packets(&mut ref_demuxer);
    let ref_audio_pts: Vec<i64> = ref_pkts
        .iter()
        .filter(|p| p.track_id == ref_audio_id)
        .filter_map(|p| p.pts)
        .collect();
    let ref_video_pts: Vec<i64> = ref_pkts
        .iter()
        .filter(|p| p.track_id == ref_video_id)
        .filter_map(|p| p.pts)
        .collect();
    assert!(
        !ref_audio_pts.is_empty(),
        "expected reference audio packets"
    );
    assert!(
        !ref_video_pts.is_empty(),
        "expected reference video packets"
    );
    let max_reset_pts_us = ref_audio_pts
        .iter()
        .chain(ref_video_pts.iter())
        .copied()
        .max()
        .unwrap()
        * 1_000_000
        / 90_000;

    // Main demuxer on the full 4-segment run [s0, s1, s2, s3].
    let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXTINF:2.0,
s0.ts
#EXTINF:2.0,
s1.ts
#EXTINF:2.0,
s2.ts
#EXTINF:2.0,
s3.ts
#EXT-X-ENDLIST
";
    let Playlist::Media(pl) = parse(m3u8.as_bytes(), "https://example.invalid/index.m3u8").unwrap()
    else {
        panic!("expected media playlist");
    };
    let mut d = HlsDemuxer::open(
        MemFetcher(vec![s0, s1, s2, s3]),
        HeapAllocator,
        Limits::default(),
        pl,
    )
    .unwrap();
    let video_id = d.tracks()[0].id;
    let audio_id = d
        .tracks()
        .iter()
        .find(|t| t.id != video_id)
        .expect("fixture must have an audio track")
        .id;

    // Read first packet to anchor the s0 base timestamp (~50s), then seek into s0 (~50.5s).
    // The next keyframe in s1 (~52s) is past target_us, so seek stops in s0 well before the reset.
    let first_pkt = d.read_packet().unwrap().unwrap();
    let base_us = first_pkt.pts.unwrap() * 1_000_000 / 90_000;
    let target_us = base_us + 500_000;
    let SeekOutcome::Done { landed_us } = d.seek(target_us).unwrap() else {
        panic!("expected Done");
    };
    assert!(
        landed_us > max_reset_pts_us + 20_000_000,
        "expected seek to land well above post-reset timestamps (landed_us={landed_us}, max_reset_pts_us={max_reset_pts_us})"
    );

    // Read through the rest of the run (s1, then the timestamp reset in s2 and s3).
    let pkts = read_all_packets(&mut d);
    let post_reset_audio_pts: Vec<i64> = pkts
        .iter()
        .filter(|p| p.track_id == audio_id)
        .filter_map(|p| p.pts)
        .filter(|&pts| pts * 1_000_000 / 90_000 < landed_us)
        .collect();
    let post_reset_video_pts: Vec<i64> = pkts
        .iter()
        .filter(|p| p.track_id == video_id)
        .filter_map(|p| p.pts)
        .filter(|&pts| pts * 1_000_000 / 90_000 < landed_us)
        .collect();

    assert_eq!(
        post_reset_audio_pts, ref_audio_pts,
        "post-reset audio packets must not be dropped by the post-seek non-primary floor"
    );
    assert_eq!(
        post_reset_video_pts, ref_video_pts,
        "post-reset video packets must be delivered after the timestamp reset"
    );

    let diags = d.take_diagnostics();
    assert!(
        diags
            .iter()
            .any(|dg| dg.rule == "HLS-D19" && dg.offset == 2),
        "expected HLS-D19 diagnostic for large backward jump at segment 2, got {diags:?}"
    );
}

#[path = "support/start.rs"]
mod start;
