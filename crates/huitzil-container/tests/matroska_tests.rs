// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use huitzil_container::matroska::{Error, MkvDemuxer, SeekOutcome, Timeline};
use huitzil_core::{
    ByteSource, CodecId, HeapAllocator, IoError, Limits, NalFormat, Rational, TrackKind,
    TransportHint,
};

struct SliceSource {
    data: Vec<u8>,
    read_limit: usize,
    boundary_ptr: Arc<AtomicUsize>,
    seekable: bool,
    pos: u64,
    reads: Vec<(u64, u64)>,
    hints: Arc<std::sync::Mutex<Vec<TransportHint>>>,
}

impl SliceSource {
    fn new(data: Vec<u8>, seekable: bool) -> Self {
        Self {
            data,
            read_limit: usize::MAX,
            boundary_ptr: Arc::default(),
            seekable,
            pos: 0,
            reads: Vec::new(),
            hints: Default::default(),
        }
    }

    fn from_fixture(name: &str, seekable: bool) -> Self {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push("tests/fixtures/mkv");
        p.push(name);
        let data = fs::read(&p).expect("read fixture");
        Self::new(data, seekable)
    }
}

impl ByteSource for SliceSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable && offset < self.pos {
            panic!(
                "backward read on non-seekable source: {offset} < {}",
                self.pos
            );
        }
        let off = offset as usize;
        if off >= self.data.len() {
            return Ok(0);
        }
        if off == 65536 {
            self.boundary_ptr
                .store(buf.as_ptr() as usize, Ordering::Relaxed);
        }
        let n = (self.data.len() - off).min(buf.len()).min(self.read_limit);
        buf[..n].copy_from_slice(&self.data[off..off + n]);
        self.reads.push((offset, n as u64));
        self.pos = offset + n as u64;
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }

    fn seekable(&self) -> bool {
        self.seekable
    }

    fn hint(&mut self, hint: TransportHint) {
        self.hints.lock().unwrap().push(hint);
    }
}

// -----------------------------------------------------------------------------
// Synthetic EBML builder helpers
// -----------------------------------------------------------------------------

fn encode_vint_size(size: u64) -> Vec<u8> {
    if size < 0x7F {
        vec![0x80 | (size as u8)]
    } else if size < 0x3FFF {
        vec![0x40 | ((size >> 8) as u8), size as u8]
    } else if size >= 0x1f_ffff {
        (0x1000_0000 | size as u32).to_be_bytes().to_vec()
    } else {
        vec![0x20 | ((size >> 16) as u8), (size >> 8) as u8, size as u8]
    }
}

fn ebml_elem(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if id > 0xFF_FFFF {
        out.extend_from_slice(&id.to_be_bytes());
    } else if id > 0xFFFF {
        out.extend_from_slice(&id.to_be_bytes()[1..]);
    } else if id > 0xFF {
        out.extend_from_slice(&id.to_be_bytes()[2..]);
    } else {
        out.push(id as u8);
    }
    out.extend_from_slice(&encode_vint_size(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

fn ebml_uint(id: u32, val: u64) -> Vec<u8> {
    let bytes = val.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_elem(id, &bytes[start..])
}

fn ebml_header(doc_type: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&ebml_elem(0x4282, doc_type.as_bytes()));
    ebml_elem(0x1A45_DFA3, &body)
}

fn minimal_segment(tracks_payload: &[u8], clusters: &[u8]) -> Vec<u8> {
    let mut seg = Vec::new();
    let info = ebml_uint(0x2AD7B1, 1_000_000);
    seg.extend_from_slice(&ebml_elem(0x1549_A966, &info));
    seg.extend_from_slice(&ebml_elem(0x1654_AE6B, tracks_payload));
    seg.extend_from_slice(clusters);
    ebml_elem(0x1853_8067, &seg)
}

fn simple_block(track_num: u8, rel_ts: i16, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + data.len());
    b.push(0x80 | track_num);
    b.extend_from_slice(&rel_ts.to_be_bytes());
    b.push(flags);
    b.extend_from_slice(data);
    ebml_elem(0xA3, &b)
}

fn audio_track_entry(tn: u64, codec_id: &str, extra: &[u8]) -> Vec<u8> {
    let mut te = Vec::new();
    te.extend_from_slice(&ebml_uint(0xD7, tn));
    te.extend_from_slice(&ebml_uint(0x83, 2)); // Audio
    te.extend_from_slice(&ebml_elem(0x86, codec_id.as_bytes()));
    te.extend_from_slice(extra);
    ebml_elem(0xAE, &te)
}

// -----------------------------------------------------------------------------
// Tests per rule (MKV-D01 .. MKV-D38)
// -----------------------------------------------------------------------------

#[test]
fn mkv_d01_ebml_header_and_doctype() {
    // Valid Matroska & WebM fixtures open cleanly.
    let d1 = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open mkv");
    assert_eq!(d1.tracks().len(), 2);

    let d2 = MkvDemuxer::open(
        SliceSource::from_fixture("webm_vp9_opus.webm", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open webm");
    assert_eq!(d2.tracks().len(), 2);

    // Invalid DocType rejected.
    let mut bad = ebml_header("notmkv");
    bad.extend_from_slice(&minimal_segment(&audio_track_entry(1, "A_AC3", &[]), &[]));
    assert!(matches!(
        MkvDemuxer::open(
            SliceSource::new(bad, true),
            HeapAllocator,
            Limits::default()
        ),
        Err(Error::InvalidData(_))
    ));

    // EBMLMaxIDLength > 4 rejected as Unsupported.
    let mut bad_id = Vec::new();
    bad_id.extend_from_slice(&ebml_uint(0x42F2, 5));
    let mut hdr = ebml_elem(0x1A45_DFA3, &bad_id);
    hdr.extend_from_slice(&minimal_segment(&audio_track_entry(1, "A_AC3", &[]), &[]));
    assert!(matches!(
        MkvDemuxer::open(
            SliceSource::new(hdr, true),
            HeapAllocator,
            Limits::default()
        ),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn mkv_d02_unknown_size_live() {
    for seekable in [true, false] {
        let mut d = MkvDemuxer::open(
            SliceSource::from_fixture("mkv_live_no_cues.mkv", seekable),
            HeapAllocator,
            Limits::default(),
        )
        .expect("open live mkv");
        assert!(d.is_live());
        assert_eq!(d.duration_us(), None);
        let mut count = 0usize;
        while d.read_packet().expect("read").is_some() {
            count += 1;
        }
        assert!(count > 50, "expected packets from live stream, got {count}");
    }
}

#[test]
fn mkv_d03_void_crc_and_unknown_elements() {
    let mut data = ebml_header("matroska");
    let mut cl = Vec::new();
    cl.extend_from_slice(&ebml_uint(0xE7, 0));
    cl.extend_from_slice(&ebml_elem(0xEC, &[0, 0, 0, 0])); // Void
    cl.extend_from_slice(&ebml_elem(0xBF, &[1, 2, 3, 4])); // CRC-32
    cl.extend_from_slice(&ebml_elem(0x4444, &[9, 9])); // Unrecognized bounded element
    cl.extend_from_slice(&simple_block(1, 0, 0x80, &[0xAA, 0xBB]));
    let cluster = ebml_elem(0x1F43_B675, &cl);
    data.extend_from_slice(&minimal_segment(
        &audio_track_entry(1, "A_AC3", &[]),
        &cluster,
    ));

    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let pkt = d.read_packet().expect("read").expect("pkt");
    assert_eq!(pkt.data.as_slice(), &[0xAA, 0xBB]);
    assert!(d.read_packet().expect("eof").is_none());
}

#[test]
fn mkv_d04_leading_void_and_concat_segments() {
    let mut data = ebml_header("matroska");
    data.extend_from_slice(&ebml_elem(0xEC, &[0u8; 16])); // Leading Void before Segment
    let cl1 = ebml_elem(0x1F43_B675, &simple_block(1, 0, 0x80, &[1, 2]));
    data.extend_from_slice(&minimal_segment(&audio_track_entry(1, "A_AC3", &[]), &cl1));
    // Concatenated second EBML + Segment
    data.extend_from_slice(&ebml_header("matroska"));
    let mut cl2_body = ebml_uint(0xE7, 100);
    cl2_body.extend_from_slice(&simple_block(1, 0, 0x80, &[3, 4]));
    let cl2 = ebml_elem(0x1F43_B675, &cl2_body);
    data.extend_from_slice(&minimal_segment(&audio_track_entry(1, "A_AC3", &[]), &cl2));

    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let p1 = d.read_packet().expect("p1").expect("some p1");
    let p2 = d.read_packet().expect("p2").expect("some p2");
    assert_eq!(p1.data.as_slice(), &[1, 2]);
    assert_eq!(p2.data.as_slice(), &[3, 4]);
    assert_eq!(p2.pts, Some(100));
}

#[test]
fn mkv_d05_seekhead_and_cues_front() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_cues_front.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open cues_front");
    let res = d.seek(800_000).expect("seek");
    assert!(matches!(res, SeekOutcome::Done { landed_us } if landed_us <= 800_000));
}

#[test]
fn mkv_d06_info_timescale_duration_title() {
    let d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    assert_eq!(
        d.tracks()[0].time_base,
        huitzil_core::Rational::new(1, 1000)
    );
    assert!(d.duration_us().unwrap_or(0) > 2_000_000);

    let d2 = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_laced_audio.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open laced");
    assert_eq!(
        d2.tracks()[0].time_base,
        huitzil_core::Rational::new(651, 31_250_000)
    );
}

#[test]
fn mkv_d07_chapters() {
    let d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    assert_eq!(d.chapters().len(), 2);
    assert_eq!(d.chapters()[0].title.as_deref(), Some("Part One"));
    assert_eq!(d.chapters()[0].start_ns, 0);
    assert_eq!(d.chapters()[1].title.as_deref(), Some("Part Two"));
    assert_eq!(d.chapters()[1].start_ns, 1_000_000_000);
}

#[test]
fn mkv_d08_attachments_on_demand() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_subs_attach.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open subs_attach");
    // Attachments are not exposed as tracks (Decision 6).
    assert_eq!(d.attachments().len(), 2);
    for i in 0..d.attachments().len() {
        let bytes = d.read_attachment(i).expect("read attachment");
        assert_eq!(bytes.len() as u64, d.attachments()[i].length);
    }
    // Non-seekable read_attachment returns NotSeekable.
    let mut d_fwd = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_subs_attach.mkv", false),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open fwd");
    assert!(matches!(d_fwd.read_attachment(0), Err(Error::NotSeekable)));
}

#[test]
fn mkv_d09_tags_skipped() {
    let mut data = ebml_header("matroska");
    let mut seg = Vec::new();
    seg.extend_from_slice(&ebml_elem(0x1549_A966, &ebml_uint(0x2AD7B1, 1_000_000)));
    seg.extend_from_slice(&ebml_elem(0x1654_AE6B, &audio_track_entry(1, "A_AC3", &[])));
    seg.extend_from_slice(&ebml_elem(0x1254_C367, &[0x73, 0x73, 0x80])); // Tags
    seg.extend_from_slice(&ebml_elem(0x1F43_B675, &simple_block(1, 0, 0x80, &[1])));
    data.extend_from_slice(&ebml_elem(0x1853_8067, &seg));

    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    assert!(d.read_packet().expect("read").is_some());
}

#[test]
fn mkv_d10_track_order_and_errors() {
    // Duplicate TrackNumber -> InvalidData
    let mut tracks = audio_track_entry(1, "A_AC3", &[]);
    tracks.extend_from_slice(&audio_track_entry(1, "A_OPUS", &[]));
    let mut data = ebml_header("matroska");
    data.extend_from_slice(&minimal_segment(&tracks, &[]));
    assert!(matches!(
        MkvDemuxer::open(
            SliceSource::new(data, true),
            HeapAllocator,
            Limits::default()
        ),
        Err(Error::InvalidData(_))
    ));
}

#[test]
fn mkv_d11_codec_mapping() {
    let d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_hevc_ac3_flac_vorbis.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open multi-codec");
    let codecs: Vec<CodecId> = d.tracks().iter().map(|t| t.codec.codec).collect();
    assert_eq!(
        codecs,
        vec![CodecId::Hevc, CodecId::Ac3, CodecId::Flac, CodecId::Vorbis]
    );
}

#[test]
fn mkv_d12_codec_private_conversion() {
    let d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    assert!(matches!(
        d.tracks()[0].codec.nal_format,
        Some(NalFormat::LengthPrefixed(4))
    ));
    assert!(!d.tracks()[0].codec.extradata.is_empty());

    let d_vp9 = MkvDemuxer::open(
        SliceSource::from_fixture("webm_vp9_opus.webm", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open webm");
    assert!(d_vp9.tracks()[0].codec.extradata.is_empty());
}

#[test]
fn mkv_d13_language_flags_and_name() {
    let d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_hevc_ac3_flac_vorbis.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    assert_eq!(d.tracks()[1].language.as_deref(), Some("eng"));
    assert!(d.tracks()[1].default);
    assert_eq!(d.tracks()[2].language.as_deref(), Some("fra"));
    assert!(d.tracks()[2].forced);
    assert_eq!(d.tracks()[3].language.as_deref(), Some("deu"));
    assert!(d.tracks()[3].hearing_impaired);
    assert!(d.tracks()[3].commentary);
}

#[test]
fn mkv_d14_video_metadata_and_crop() {
    let d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_av1_opus.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open av1");
    let vp = d.tracks()[0].codec.video.as_ref().expect("video params");
    assert_eq!(vp.width, 64);
    assert_eq!(vp.height, 64);
    let col = vp.color.expect("color info");
    assert_eq!(col.matrix, 9); // BT.2020nc
    assert_eq!(col.full_range, Some(false));
}

#[test]
fn mkv_d14_default_duration_frame_rate() {
    for (ns, num, den) in [
        (33_333_333, 30, 1),
        (16_666_667, 60, 1),
        (41_666_667, 24, 1),
        (40_000_000, 25, 1),
        (33_000_000, 1000, 33),
        (41_708_333, 24_000, 1001),
        (33_366_667, 30_000, 1001),
        (16_683_333, 60_000, 1001),
        (33_366_666, 30_000, 1001),
        (16_667_667, 1_000_000_000, 16_667_667),
        (33_332_333, 1_000_000_000, 33_332_333),
        (39_999_999, 1_000_000_000, 39_999_999),
        (33_334_334, 500_000_000, 16_667_167),
    ] {
        let mut entry = ebml_uint(0xD7, 1);
        entry.extend(ebml_uint(0x83, 1));
        entry.extend(ebml_elem(0x86, b"V_VP9"));
        entry.extend(ebml_uint(0x23E383, ns));
        let mut data = ebml_header("matroska");
        data.extend(minimal_segment(&ebml_elem(0xAE, &entry), &[]));
        let d = MkvDemuxer::open(
            SliceSource::new(data, true),
            HeapAllocator,
            Limits::default(),
        )
        .expect("open video track");
        let video = d.tracks()[0].codec.video.as_ref().expect("video params");
        assert_eq!(video.frame_rate, Some(Rational::new(num, den)), "{ns} ns");
    }
}

#[test]
fn mkv_d15_audio_metadata() {
    let d = MkvDemuxer::open(
        SliceSource::from_fixture("webm_vp9_opus.webm", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open webm");
    let opus = &d.tracks()[1];
    assert_eq!(opus.codec.codec, CodecId::Opus);
    assert_eq!(opus.codec.audio.unwrap().sample_rate, 48_000);
    assert!(opus.codec_delay_ns.unwrap_or(0) > 0);
}

#[test]
fn mkv_d16_block_addition_mapping() {
    let mut bam = Vec::new();
    bam.extend_from_slice(&ebml_uint(0x41E7, 0x6476_6343)); // dvcC
    bam.extend_from_slice(&ebml_elem(0x41ED, &[1, 0, 8, 16]));
    let mut te = Vec::new();
    te.extend_from_slice(&ebml_uint(0xD7, 1));
    te.extend_from_slice(&ebml_uint(0x83, 1)); // Video
    te.extend_from_slice(&ebml_elem(0x86, b"V_MPEGH/ISO/HEVC"));
    te.extend_from_slice(&ebml_elem(0x41E4, &bam));
    let mut data = ebml_header("matroska");
    data.extend_from_slice(&minimal_segment(&ebml_elem(0xAE, &te), &[]));

    let d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let dv = d.tracks()[0]
        .codec
        .video
        .as_ref()
        .unwrap()
        .dolby_vision_config
        .as_deref();
    assert_eq!(dv, Some(&[1u8, 0, 8, 16][..]));
}

#[test]
fn mkv_d17_content_encoding_zlib_and_header_strip() {
    // Zlib fixture
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_zlib_comp.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open zlib");
    let pkt = d.read_packet().expect("read").expect("pkt");
    assert_eq!(&pkt.data.as_slice()[0..2], &[0x0B, 0x77]); // AC-3 syncword after zlib inflate

    // Synthetic header stripping
    let mut comp = Vec::new();
    comp.extend_from_slice(&ebml_uint(0x4254, 3)); // header stripping
    comp.extend_from_slice(&ebml_elem(0x4255, &[0x0B, 0x77]));
    let enc = ebml_elem(0x6240, &ebml_elem(0x5034, &comp));
    let encs = ebml_elem(0x6D80, &enc);
    let mut data = ebml_header("matroska");
    let cl = ebml_elem(0x1F43_B675, &simple_block(1, 0, 0x80, &[0x11, 0x22]));
    data.extend_from_slice(&minimal_segment(&audio_track_entry(1, "A_AC3", &encs), &cl));

    let mut d2 = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open header strip");
    let p2 = d2.read_packet().expect("read").expect("pkt");
    assert_eq!(p2.data.as_slice(), &[0x0B, 0x77, 0x11, 0x22]);
}

#[test]
fn mkv_d18_simpleblock_vs_blockgroup() {
    let mut data = ebml_header("matroska");
    let mut cl = Vec::new();
    cl.extend_from_slice(&ebml_uint(0xE7, 0));
    // BlockGroup without ReferenceBlock -> keyframe = true
    let mut blk = vec![0x81, 0x00, 0x00, 0x00, 0xAA];
    let bg1 = ebml_elem(0xA0, &ebml_elem(0xA1, &blk));
    cl.extend_from_slice(&bg1);
    // BlockGroup with ReferenceBlock -> keyframe = false
    blk[4] = 0xBB;
    let mut bg2_body = ebml_elem(0xA1, &blk);
    bg2_body.extend_from_slice(&ebml_elem(0xFB, &[0xFF]));
    cl.extend_from_slice(&ebml_elem(0xA0, &bg2_body));
    data.extend_from_slice(&minimal_segment(
        &audio_track_entry(1, "A_AC3", &[]),
        &ebml_elem(0x1F43_B675, &cl),
    ));

    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let p1 = d.read_packet().expect("p1").expect("some");
    let p2 = d.read_packet().expect("p2").expect("some");
    assert!(p1.keyframe);
    assert!(!p2.keyframe);
}

#[test]
fn mkv_d19_relative_ts_and_pos() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_laced_audio.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open laced");
    let p1 = d.read_packet().expect("p1").expect("some");
    let p2 = d.read_packet().expect("p2").expect("some");
    assert_eq!(p1.pos, p2.pos);
}

#[test]
fn mkv_d20_lacing_modes() {
    // Fixed-size lacing: 2 frames of 2 bytes each
    let mut data = ebml_header("matroska");
    let cl = ebml_elem(
        0x1F43_B675,
        &simple_block(1, 0, 0x80 | (2 << 1), &[1, 0x11, 0x22, 0x33, 0x44]),
    );
    data.extend_from_slice(&minimal_segment(&audio_track_entry(1, "A_AC3", &[]), &cl));
    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let p1 = d.read_packet().expect("p1").expect("some");
    let p2 = d.read_packet().expect("p2").expect("some");
    assert_eq!(p1.data.as_slice(), &[0x11, 0x22]);
    assert_eq!(p2.data.as_slice(), &[0x33, 0x44]);
}

#[test]
fn mkv_d21_discardable_and_invisible() {
    let mut data = ebml_header("matroska");
    let cl = ebml_elem(0x1F43_B675, &simple_block(1, 0, 0x80 | 0x09, &[0xDE, 0xAD]));
    data.extend_from_slice(&minimal_segment(&audio_track_entry(1, "A_AC3", &[]), &cl));
    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let p = d.read_packet().expect("p").expect("some");
    assert_eq!(p.data.as_slice(), &[0xDE, 0xAD]);
}

#[test]
fn mkv_d22_discard_padding() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("webm_vp9_opus.webm", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open webm");
    let mut saw_trim_end = false;
    while let Some(p) = d.read_packet().expect("read") {
        if p.trim_end_samples > 0 {
            saw_trim_end = true;
        }
    }
    assert!(saw_trim_end, "expected trailing DiscardPadding on Opus");
}

#[test]
fn mkv_d25_pts_dts_video_vs_audio() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let mut saw_v = false;
    let mut saw_a = false;
    while let Some(p) = d.read_packet().expect("read") {
        if p.track_id == 1 {
            assert!(p.pts.is_some());
            assert!(p.dts.is_none());
            saw_v = true;
        } else if p.track_id == 2 {
            assert_eq!(p.pts, p.dts);
            saw_a = true;
        }
        if saw_v && saw_a {
            break;
        }
    }
    assert!(saw_v && saw_a);
}

#[test]
fn mkv_d26_derived_durations() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_hevc_ac3_flac_vorbis.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let mut saw_ac3_dur = false;
    while let Some(p) = d.read_packet().expect("read") {
        if p.track_id == 2 && p.duration > 0 {
            saw_ac3_dur = true;
            break;
        }
    }
    assert!(saw_ac3_dur);
}

fn assert_audio_boundaries(track: &[u8], blocks: &[u8], boundaries: &[i64]) {
    let mut cluster = ebml_uint(0xE7, 0);
    cluster.extend_from_slice(blocks);
    let mut data = ebml_header("matroska");
    data.extend_from_slice(&minimal_segment(track, &ebml_elem(0x1F43_B675, &cluster)));
    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let mut total = 0;
    for pair in boundaries.windows(2) {
        let packet = d.read_packet().expect("read").expect("packet");
        assert_eq!(packet.pts, Some(pair[0]));
        assert_eq!(packet.dts, packet.pts);
        assert_eq!(packet.duration, pair[1] - pair[0]);
        total += packet.duration;
    }
    assert_eq!(total, boundaries[boundaries.len() - 1] - boundaries[0]);
    assert!(d.read_packet().expect("end").is_none());
}

#[test]
fn mkv_d26_laced_default_duration() {
    let track = audio_track_entry(1, "A_DTS", &ebml_uint(0x23E383, 10_666_667));
    let block = simple_block(1, 0, 0x84, &[7, 1, 2, 3, 4, 5, 6, 7, 8]);
    assert_audio_boundaries(&track, &block, &[0, 11, 21, 32, 43, 53, 64, 75, 85]);
}

#[test]
fn mkv_d26_laced_block_duration() {
    let track = audio_track_entry(1, "A_AC3", &ebml_uint(0x23E383, 10_666_667));
    let mut group = ebml_elem(0xA1, &[0x81, 0, 0, 0x04, 2, 1, 2, 3]);
    group.extend_from_slice(&ebml_uint(0x9B, 100));
    assert_audio_boundaries(&track, &ebml_elem(0xA0, &group), &[0, 33, 67, 100]);
}

#[test]
fn mkv_d26_laced_samples() {
    let audio = ebml_elem(0xE1, &ebml_elem(0xB5, &44_100f64.to_be_bytes()));
    let track = audio_track_entry(1, "A_AC3", &audio);
    let block = simple_block(1, 0, 0x84, &[7, 1, 2, 3, 4, 5, 6, 7, 8]);
    // AC-3 has 1536 samples per frame.
    let boundaries: Vec<_> = (0..=8)
        .map(|i| (i * 1536 * 1000 + 22_050) / 44_100)
        .collect();
    assert_audio_boundaries(&track, &block, &boundaries);
}

#[test]
fn mkv_d26_unlaced_duration() {
    let track = audio_track_entry(1, "A_DTS", &ebml_uint(0x23E383, 10_666_667));
    assert_audio_boundaries(&track, &simple_block(1, 17, 0x80, &[1]), &[17, 28]);
}

#[test]
fn mkv_d27_codec_delay_and_priming() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("webm_vp9_opus.webm", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open webm");
    while let Some(p) = d.read_packet().expect("read") {
        if p.track_id == 2 {
            assert_eq!(p.pts, Some(-7));
            assert!(p.trim_start_samples > 0);
            return;
        }
    }
    panic!("no opus packet found");
}

#[test]
fn mkv_d27_lead_in_only_at_the_start_of_the_file() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("webm_vp9_opus.webm", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open webm");
    let mut first_sound = |target_us| {
        d.seek(target_us).expect("seek");
        loop {
            let p = d.read_packet().expect("read").expect("packet");
            if p.track_id == 2 {
                return (p.pts, p.trim_start_samples);
            }
        }
    };
    // Opened in the middle, nothing is cut. Back at the start it is, each time.
    let (pts, cut) = first_sound(1_000_000);
    assert!(pts > Some(0));
    assert_eq!(cut, 0);
    assert_eq!(first_sound(0), (Some(-7), 312));
    assert_eq!(first_sound(1_000_000).1, 0);
    assert_eq!(first_sound(0), (Some(-7), 312));
}

#[test]
fn mkv_d29_inband_extradata_and_pgs() {
    let mut te = Vec::new();
    te.extend_from_slice(&ebml_uint(0xD7, 1));
    te.extend_from_slice(&ebml_uint(0x83, 1)); // Video
    te.extend_from_slice(&ebml_elem(0x86, b"V_MPEG4/ISO/ASP"));
    let payload = [0x00, 0x00, 0x01, 0xB0, 0x01, 0x00, 0x00, 0x01, 0xB6, 0xAA];
    let cl = ebml_elem(0x1F43_B675, &simple_block(1, 0, 0x80, &payload));
    let mut data = ebml_header("matroska");
    data.extend_from_slice(&minimal_segment(&ebml_elem(0xAE, &te), &cl));

    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    assert!(d.tracks()[0].codec.extradata.is_empty());
    let _ = d.read_packet().expect("read").expect("pkt");
    assert_eq!(
        d.tracks()[0].codec.extradata,
        vec![0x00, 0x00, 0x01, 0xB0, 0x01]
    );
}

#[test]
fn mkv_d30_non_seekable_needs_reopen() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", false),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open fwd");
    let out = d.seek(800_000).expect("seek");
    assert_eq!(out, SeekOutcome::NeedsReopen { time_us: 800_000 });
    // State unchanged: can still read first packet.
    assert!(d.read_packet().expect("read").is_some());
}

#[test]
fn mkv_d31_seek_with_cues() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let SeekOutcome::Done { landed_us } = d.seek(800_000).expect("seek") else {
        panic!("expected Done");
    };
    assert_eq!(landed_us, 800_000);
    let first = d.read_packet().expect("read").expect("pkt");
    assert_eq!(first.track_id, 1);
    assert!(first.keyframe);
    assert_eq!(first.pts, Some(800));
}

#[test]
fn mkv_d32_seek_without_cues() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_live_no_cues.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let SeekOutcome::Done { landed_us } = d.seek(800_000).expect("seek") else {
        panic!("expected Done");
    };
    assert_eq!(landed_us, 800_000);
    let first = d.read_packet().expect("read").expect("pkt");
    assert_eq!(first.track_id, 1);
    assert!(first.keyframe);
    assert_eq!(first.pts, Some(800));
}

/// A seek to the start gives the same packets as an open, with and without cues.
#[test]
fn mkv_d33_back_to_the_start() {
    for name in [
        "mkv_h264_aac.mkv",
        "mkv_live_no_cues.mkv",
        "webm_vp9_opus.webm",
    ] {
        let source = SliceSource::from_fixture(name, true);
        let mut d = MkvDemuxer::open(source, HeapAllocator, Limits::default()).expect("open");
        let mut packets = || {
            let read = || d.read_packet().expect("read").expect("packet");
            let packets = std::iter::repeat_with(read).take(20);
            let packets: Vec<_> = packets
                .map(|p| (p.track_id, p.pts, p.trim_start_samples, p.data))
                .collect();
            d.seek(800_000).expect("seek");
            d.read_packet().expect("read").expect("packet");
            d.seek(0).expect("seek");
            packets
        };
        let opened = packets();
        assert_eq!(packets(), opened, "{name}");
    }
}

#[test]
fn mkv_d33_post_seek_and_truehd_sync() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    let SeekOutcome::Done { landed_us } = d.seek(800_000).expect("seek") else {
        panic!("expected Done");
    };
    let landed_ticks = landed_us / 1000;
    let first = d.read_packet().expect("read").expect("pkt");
    assert_eq!(first.track_id, 1);
    assert!(first.keyframe);
    // Decision 5: all subsequent audio packets have pts >= landed_ticks.
    while let Some(p) = d.read_packet().expect("read") {
        if p.track_id == 2 {
            assert!(p.pts.unwrap() >= landed_ticks);
            break;
        }
    }
}

#[test]
fn mkv_d34_resume_and_not_continuation() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", false),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open");
    // Incompatible stream -> NotContinuation, state unchanged.
    let err = d.resume(
        SliceSource::from_fixture("webm_vp9_opus.webm", false),
        Timeline::StartsAt(5_000_000),
    );
    assert!(matches!(err, Err(Error::NotContinuation)));

    // Compatible stream -> succeeds and applies StartsAt offset.
    d.resume(
        SliceSource::from_fixture("mkv_h264_aac.mkv", false),
        Timeline::StartsAt(5_000_000),
    )
    .expect("resume");
    let p = d.read_packet().expect("read").expect("pkt");
    assert!(p.pts.unwrap() >= 5000);
}

#[test]
fn mkv_d35_open_failures() {
    assert!(matches!(
        MkvDemuxer::open(
            SliceSource::new(Vec::new(), true),
            HeapAllocator,
            Limits::default()
        ),
        Err(Error::InvalidData(_))
    ));
    assert!(matches!(
        MkvDemuxer::open(
            SliceSource::new(vec![0, 1, 2, 3], true),
            HeapAllocator,
            Limits::default()
        ),
        Err(Error::InvalidData(_))
    ));
}

#[test]
fn mkv_d36_midstream_damage_resync() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_damaged.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open damaged");
    let mut count = 0usize;
    while d.read_packet().expect("read").is_some() {
        count += 1;
    }
    assert!(
        count > 10,
        "should recover packets after damage, got {count}"
    );
}

#[test]
fn mkv_d37_limits_enforcement() {
    let limits = Limits {
        max_mkv_ebml_header_size: 4,
        ..Limits::default()
    };
    assert!(matches!(
        MkvDemuxer::open(
            SliceSource::from_fixture("mkv_h264_aac.mkv", true),
            HeapAllocator,
            limits
        ),
        Err(Error::LimitExceeded { .. })
    ));
}

#[test]
fn mkv_d38_forward_only_and_hints() {
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_h264_aac.mkv", false),
        HeapAllocator,
        Limits::default(),
    )
    .expect("open fwd");
    let mut count = 0usize;
    while d.read_packet().expect("read").is_some() {
        count += 1;
    }
    assert!(count > 100);
    assert_eq!(d.tracks()[0].kind, TrackKind::Video);
}

#[test]
fn stress_800_corrupted_and_truncated() {
    let fixtures = [
        "mkv_h264_aac.mkv",
        "mkv_cues_front.mkv",
        "webm_vp9_opus.webm",
        "mkv_hevc_ac3_flac_vorbis.mkv",
        "mkv_av1_opus.mkv",
        "mkv_live_no_cues.mkv",
        "mkv_subs_attach.mkv",
        "mkv_laced_audio.mkv",
        "mkv_zlib_comp.mkv",
        "hdr_in_picture.mkv",
        "mkv_damaged.mkv",
    ];
    let loaded: Vec<Vec<u8>> = fixtures
        .iter()
        .map(|name| {
            let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            p.push("tests/fixtures/mkv");
            p.push(name);
            fs::read(&p).expect("read fixture")
        })
        .collect();

    let mut seed: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let mut opened_ok = 0usize;
    let mut open_err = 0usize;
    let mut read_err = 0usize;
    let mut total_pkts = 0usize;
    let mut diag_counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();

    for i in 0..800usize {
        let orig = &loaded[i % loaded.len()];
        let mut buf = orig.clone();
        let mode = next_u64() % 3;
        if mode == 0 && !buf.is_empty() {
            // Truncate
            let new_len = (next_u64() as usize) % buf.len();
            buf.truncate(new_len);
        } else if mode == 1 && !buf.is_empty() {
            // Corrupt 1..=32 random bytes
            let n = (next_u64() as usize % 32) + 1;
            for _ in 0..n {
                let idx = (next_u64() as usize) % buf.len();
                buf[idx] ^= (next_u64() as u8) | 1;
            }
        } else if !buf.is_empty() {
            // Zero out a random slice of up to 64 bytes
            let start = (next_u64() as usize) % buf.len();
            let len = ((next_u64() as usize) % 64).min(buf.len() - start);
            for b in &mut buf[start..start + len] {
                *b = 0xFF;
            }
        }

        for seekable in [true, false] {
            let src = SliceSource::new(buf.clone(), seekable);
            match MkvDemuxer::open(src, HeapAllocator, Limits::default()) {
                Ok(mut d) => {
                    opened_ok += 1;
                    let mut guard = 0usize;
                    while guard < 10_000 {
                        guard += 1;
                        match d.read_packet() {
                            Ok(Some(_)) => total_pkts += 1,
                            Ok(None) => break,
                            Err(_) => {
                                read_err += 1;
                                break;
                            }
                        }
                    }
                    for diag in d.take_diagnostics() {
                        *diag_counts.entry(diag.rule).or_insert(0) += 1;
                    }
                }
                Err(_) => {
                    open_err += 1;
                }
            }
        }
    }

    println!(
        "STRESS_RESULT: cases=800x2 opened_ok={opened_ok} open_err={open_err} read_err={read_err} total_pkts={total_pkts} diags={diag_counts:?}"
    );
}

struct CountingFileSource {
    file: fs::File,
    size: Option<u64>,
    pos: u64,
    seekable: bool,
    read_calls: usize,
    read_bytes: u64,
}

impl CountingFileSource {
    fn open(path: &str, seekable: bool) -> Self {
        let file = fs::File::open(path).expect("open file");
        let size = file.metadata().ok().map(|m| m.len());
        Self {
            file,
            size,
            pos: 0,
            seekable,
            read_calls: 0,
            read_bytes: 0,
        }
    }
}

impl ByteSource for CountingFileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        use std::io::{Read, Seek, SeekFrom};
        if !self.seekable && offset < self.pos {
            panic!(
                "backward read on forward-only source: {offset} < {}",
                self.pos
            );
        }
        if offset != self.pos {
            self.file.seek(SeekFrom::Start(offset))?;
            self.pos = offset;
        }
        let n = self.file.read(buf)?;
        self.read_calls += 1;
        self.read_bytes += n as u64;
        self.pos += n as u64;
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        self.size
    }

    fn seekable(&self) -> bool {
        self.seekable
    }
}

#[test]
#[ignore]
fn verify_long_1080p_seeks_and_reopen() {
    let targets_s: [i64; 10] = [0, 10, 60, 120, 240, 300, 420, 500, 580, 700];

    let long_mkv = std::env::var("HUITZIL_LONG_MKV").expect("set HUITZIL_LONG_MKV");
    let nocues_mkv = std::env::var("HUITZIL_LONG_NOCUES_MKV").expect("set HUITZIL_LONG_NOCUES_MKV");
    let ss300_mkv = std::env::var("HUITZIL_LONG_SS300_MKV").expect("set HUITZIL_LONG_SS300_MKV");

    for (label, path) in [("cues", long_mkv.as_str()), ("nocues", nocues_mkv.as_str())] {
        let src = CountingFileSource::open(path, true);
        let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
        for &t_s in &targets_s {
            let target_us = t_s * 1_000_000;
            let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek") else {
                panic!("expected Done");
            };
            let first = d.read_packet().expect("read").expect("first pkt");
            assert_eq!(
                first.track_id, 1,
                "{label} t={t_s}s: first pkt must be video"
            );
            assert!(
                first.keyframe,
                "{label} t={t_s}s: first pkt must be keyframe"
            );
            let first_pts = first.pts.unwrap();
            let target_ticks = t_s * 1000;
            assert!(
                first_pts <= target_ticks || t_s == 0,
                "{label} t={t_s}s: first_pts={first_pts} > target={target_ticks}"
            );
            // Check next audio packet >= landed
            let mut audio_ok = false;
            for _ in 0..500 {
                if let Some(p) = d.read_packet().expect("read") {
                    if p.track_id == 2 {
                        assert!(
                            p.pts.unwrap() >= first_pts,
                            "{label} t={t_s}s: audio pts {} < landed {}",
                            p.pts.unwrap(),
                            first_pts
                        );
                        audio_ok = true;
                        break;
                    }
                } else {
                    break;
                }
            }
            println!(
                "SEEK [{label}] target={t_s}s landed_us={landed_us} first_pts={first_pts} audio_ok={audio_ok}"
            );
        }
    }

    // Reopen test on forward-only long_1080p.mkv
    let src_fwd = CountingFileSource::open(&long_mkv, false);
    let mut d_fwd = MkvDemuxer::open(src_fwd, HeapAllocator, Limits::default()).expect("open fwd");
    let out = d_fwd.seek(300_000_000).expect("seek fwd");
    assert_eq!(
        out,
        SeekOutcome::NeedsReopen {
            time_us: 300_000_000
        }
    );

    // Resume on ffmpeg -ss 300 output with Timeline::StartsAt(300_000_000)
    let src_ss = CountingFileSource::open(&ss300_mkv, false);
    d_fwd
        .resume(src_ss, Timeline::StartsAt(300_000_000))
        .expect("resume");
    let resumed_pkt = d_fwd.read_packet().expect("read").expect("pkt");
    println!(
        "REOPEN: track={} kf={} pts={:?}",
        resumed_pkt.track_id, resumed_pkt.keyframe, resumed_pkt.pts
    );

    // NotContinuation check
    let src_wrong = CountingFileSource::open(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mkv/webm_vp9_opus.webm"
        ),
        false,
    );
    assert!(matches!(
        d_fwd.resume(src_wrong, Timeline::Continues),
        Err(Error::NotContinuation)
    ));
    println!("NOT_CONTINUATION: OK");
}

#[test]
fn mkv_d31_d32_seek_without_keyframes_caps_scan_and_lands_at_cluster() {
    // Video track (TrackNumber=1, TrackType=1, CodecID="V_VP9").
    let mut track = Vec::new();
    track.extend_from_slice(&ebml_uint(0xD7, 1));
    track.extend_from_slice(&ebml_uint(0x83, 1));
    track.extend_from_slice(&ebml_elem(0x86, b"V_VP9"));
    let tracks_payload = ebml_elem(0xAE, &track);

    // Cluster 0 at 0 ms with a keyframe.
    let mut c0_body = Vec::new();
    c0_body.extend_from_slice(&ebml_uint(0xE7, 0));
    c0_body.extend_from_slice(&simple_block(1, 0, 0x80, &[0xAA; 16]));
    let cluster0 = ebml_elem(0x1F43_B675, &c0_body);

    // Cluster 1 at 5000 ms with 50 non-keyframe blocks (~13 KiB total).
    let mut c1_body = Vec::new();
    c1_body.extend_from_slice(&ebml_uint(0xE7, 5000));
    for i in 0..50i16 {
        c1_body.extend_from_slice(&simple_block(1, i * 40, 0x00, &[0xBB; 256]));
    }
    let cluster1 = ebml_elem(0x1F43_B675, &c1_body);

    // Cluster 2 at 10000 ms with 50 non-keyframe blocks.
    let mut c2_body = Vec::new();
    c2_body.extend_from_slice(&ebml_uint(0xE7, 10000));
    for i in 0..50i16 {
        c2_body.extend_from_slice(&simple_block(1, i * 40, 0x00, &[0xCC; 256]));
    }
    let cluster2 = ebml_elem(0x1F43_B675, &c2_body);

    // Build Info + Tracks + Cues (placed before clusters so open records Cues).
    let info_elem = ebml_elem(0x1549_A966, &ebml_uint(0x2AD7B1, 1_000_000));
    let tracks_elem = ebml_elem(0x1654_AE6B, &tracks_payload);

    // Build a helper to construct Cues given cluster0 and cluster1 segment-relative offsets.
    let make_cues = |c0_pos: u64, c1_pos: u64| {
        let mut cp0 = Vec::new();
        cp0.extend_from_slice(&ebml_uint(0xB3, 0));
        let mut ctp0 = Vec::new();
        ctp0.extend_from_slice(&ebml_uint(0xF7, 1));
        ctp0.extend_from_slice(&ebml_uint(0xF1, c0_pos));
        cp0.extend_from_slice(&ebml_elem(0xB7, &ctp0));

        let mut cp1 = Vec::new();
        cp1.extend_from_slice(&ebml_uint(0xB3, 5000));
        let mut ctp1 = Vec::new();
        ctp1.extend_from_slice(&ebml_uint(0xF7, 1));
        ctp1.extend_from_slice(&ebml_uint(0xF1, c1_pos));
        cp1.extend_from_slice(&ebml_elem(0xB7, &ctp1));

        let mut body = Vec::new();
        body.extend_from_slice(&ebml_elem(0xBB, &cp0));
        body.extend_from_slice(&ebml_elem(0xBB, &cp1));
        ebml_elem(0x1C53_BB6B, &body)
    };

    // Fixed-point compute Cues length so cluster offsets are exact.
    let mut cues_elem = make_cues(0, 0);
    for _ in 0..4 {
        let c0_pos = (info_elem.len() + tracks_elem.len() + cues_elem.len()) as u64;
        let c1_pos = c0_pos + cluster0.len() as u64;
        cues_elem = make_cues(c0_pos, c1_pos);
    }

    let mut seg_body = Vec::new();
    seg_body.extend_from_slice(&info_elem);
    seg_body.extend_from_slice(&tracks_elem);
    seg_body.extend_from_slice(&cues_elem);
    seg_body.extend_from_slice(&cluster0);
    seg_body.extend_from_slice(&cluster1);
    seg_body.extend_from_slice(&cluster2);

    let mut file = ebml_header("matroska");
    file.extend_from_slice(&ebml_elem(0x1853_8067, &seg_body));

    let limits = Limits {
        max_mkv_seek_scan_bytes: 1024,
        ..Limits::default()
    };
    let mut d =
        MkvDemuxer::open(SliceSource::new(file, true), HeapAllocator, limits).expect("open");

    // Seek into cluster 1 (5500 ms). No keyframes exist after cluster 0, so scan stops at
    // max_mkv_seek_scan_bytes, seeks back to cluster 1, and lands at 5000 ms (never 0).
    let SeekOutcome::Done { landed_us } = d.seek(5_500_000).expect("seek") else {
        panic!("expected Done");
    };
    assert_eq!(landed_us, 5_000_000);

    let first = d.read_packet().expect("read").expect("first packet");
    assert_eq!(first.track_id, 1);
    assert_eq!(first.pts, Some(5000));
    assert_eq!(first.data.len(), 256);
    assert_eq!(first.data.as_slice()[0], 0xBB);
}

#[test]
fn mkv_d41_profiles() {
    use huitzil_core::AudioProfile::*;
    for (id, expected) in [
        ("A_DTS", None),
        ("A_DTS/LOSSLESS", Some(DtsHdMa)),
        ("A_DTS/EXPRESS", Some(DtsExpress)),
    ] {
        let mut data = ebml_header("matroska");
        let cluster = ebml_elem(0x1F43_B675, &ebml_uint(0xE7, 0));
        data.extend_from_slice(&minimal_segment(&audio_track_entry(1, id, &[]), &cluster));
        let d = MkvDemuxer::open(
            SliceSource::new(data, true),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap();
        assert_eq!(d.tracks()[0].codec.audio.unwrap().profile, expected);
    }
}

struct SeekSource {
    inner: SliceSource,
    offsets: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    known: bool,
}
impl ByteSource for SeekSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.offsets.lock().unwrap().push(offset);
        self.inner.read_at(offset, buf)
    }
    fn seekable(&self) -> bool {
        true
    }
    fn size(&self) -> Option<u64> {
        self.known.then_some(self.inner.data.len() as u64)
    }
}

#[test]
fn mkv_d43_cluster_probes() {
    let track = ebml_elem(
        0xae,
        &[
            ebml_uint(0xd7, 1),
            ebml_uint(0x83, 1),
            ebml_elem(0x86, b"V_VP9"),
        ]
        .concat(),
    );
    for (known, gop, target) in [
        (true, 1, 0),
        (true, 1, 1375),
        (true, 8, 1435),
        (true, 1, 3000),
        (false, 1, 1375),
        (false, 8, 1435),
    ] {
        let mut clusters = Vec::new();
        for i in 1..=256 {
            let mut body = ebml_uint(0xe7, i * 10);
            body.extend(simple_block(
                1,
                0,
                if (i - 1) % gop == 0 { 128 } else { 0 },
                &[42; 32768],
            ));
            clusters.extend(ebml_elem(0x1f43_b675, &body));
        }
        let data = [ebml_header("matroska"), minimal_segment(&track, &clusters)].concat();
        let offsets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let src = SeekSource {
            inner: SliceSource::new(data, true),
            offsets: offsets.clone(),
            known,
        };
        let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
        offsets.lock().unwrap().clear();
        let expected = ((target / 10).clamp(1, 256) - 1) / gop * gop * 10 + 10;
        assert_eq!(
            d.seek(target as i64 * 1000).unwrap(),
            SeekOutcome::Done {
                landed_us: expected as i64 * 1000
            }
        );
        let reads = offsets.lock().unwrap();
        let distinct = reads.iter().collect::<std::collections::HashSet<_>>().len();
        eprintln!("{known} {gop} {target} {} {distinct}", reads.len());
        if known {
            assert!(reads.len() <= 4 * 256usize.ilog2() as usize + 4);
            assert!(distinct <= 36);
        }
        assert_eq!(
            d.take_diagnostics()
                .iter()
                .any(|diag| diag.rule == "MKV-D43"),
            !known
        );
        drop(reads);
        assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(expected as i64));
    }
}

#[test]
fn mkv_d43_void_cues_and_compare_packets() {
    let mut data =
        fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test-media/open/avc.mkv"))
            .unwrap();
    // The final element is Cues. Preserve the SeekHead offsets.
    let start = data
        .windows(4)
        .rposition(|id| id == [0x1c, 0x53, 0xbb, 0x6b])
        .unwrap();
    let void = ebml_elem(0xec, &vec![0; data.len() - start - 2]);
    data[start..].copy_from_slice(&void);
    let open = || {
        MkvDemuxer::open(
            SliceSource::new(data.clone(), true),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap()
    };
    let mut reference = open();
    let mut keys = Vec::new();
    while let Some(p) = reference.read_packet().unwrap() {
        if p.track_id == 1 && p.keyframe {
            keys.push(p.pts.unwrap());
        }
    }
    assert!(keys.len() > 1);
    let mut d = open();
    for target in [2000, 100, 1200, 9000, 500] {
        let expected = keys
            .iter()
            .copied()
            .filter(|&pts| pts <= target)
            .max()
            .unwrap_or(keys[0]);
        assert_eq!(
            d.seek(target * 1000).unwrap(),
            SeekOutcome::Done {
                landed_us: expected * 1000
            }
        );
        let mut first = d.read_packet().unwrap().unwrap();
        // The sound begins ahead of the first keyframe (MKV-D33).
        while expected == keys[0] && first.track_id != 1 {
            first = d.read_packet().unwrap().unwrap();
        }
        assert_eq!((first.track_id, first.pts), (1, Some(expected)));
        assert!(
            !d.take_diagnostics()
                .iter()
                .any(|diag| diag.rule == "MKV-D43")
        );
    }
}

#[test]
fn mkv_d43_unknown_clusters() {
    let track = audio_track_entry(1, "A_OPUS", &[]);
    let mut clusters = Vec::new();
    for t in [0, 100, 200] {
        clusters.extend([0x1f, 0x43, 0xb6, 0x75, 0xff]);
        clusters.extend(ebml_uint(0xe7, t));
        clusters.extend(simple_block(1, 0, 128, &[1; 8]));
        clusters.extend(simple_block(1, 50, 128, &[2; 8]));
    }
    let data = [ebml_header("webm"), minimal_segment(&track, &clusters)].concat();
    let mut d = MkvDemuxer::open(
        SliceSource::new(data, true),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    for t in [150, 50, 250, 100] {
        assert_eq!(
            d.seek(t * 1000).unwrap(),
            SeekOutcome::Done {
                landed_us: t * 1000
            }
        );
        assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(t));
        assert!(
            !d.take_diagnostics()
                .iter()
                .any(|diag| diag.rule == "MKV-D43")
        );
    }
}

#[test]
fn mkv_d43_exhausted_probe_falls_back() {
    let limits = Limits {
        max_resync_scan: 3,
        ..Limits::default()
    };
    let mut d = MkvDemuxer::open(
        SliceSource::from_fixture("mkv_live_no_cues.mkv", true),
        HeapAllocator,
        limits,
    )
    .unwrap();
    assert_eq!(
        d.seek(800_000).unwrap(),
        SeekOutcome::Done { landed_us: 800_000 }
    );
    assert!(
        d.take_diagnostics()
            .iter()
            .any(|diag| diag.rule == "MKV-D43")
    );
}

fn packet_stream(extra: &[u8], blocks: &[u8]) -> Vec<u8> {
    let mut data = ebml_header("matroska");
    data.extend(minimal_segment(
        &audio_track_entry(1, "A_AC3", extra),
        &ebml_elem(0x1F43_B675, blocks),
    ));
    data
}

#[test]
fn direct_packet_spans_read_ahead_and_preserves_following_block() {
    let bytes: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
    for grouped in [false, true] {
        let mut blocks = simple_block(1, 0, 0x80, &bytes);
        if grouped {
            blocks[0] = 0xA1;
            blocks.extend(ebml_uint(0x9B, 42));
            blocks = ebml_elem(0xA0, &blocks);
        }
        blocks.extend(simple_block(1, 42, 0x80, &[9]));
        let data = packet_stream(&[], &blocks);
        let start = data
            .windows(64)
            .position(|w| w == &bytes[..64])
            .expect("payload");
        let src = SliceSource::new(data, false);
        let ptr = src.boundary_ptr.clone();
        let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
        let p = d.read_packet().expect("read").expect("packet");
        assert_eq!(
            ptr.load(Ordering::Relaxed),
            p.data.as_slice()[65536 - start..].as_ptr() as usize
        );
        assert_eq!(p.data.as_slice(), bytes);
        if grouped {
            assert_eq!(p.duration, 42);
        }
        assert_eq!(
            d.read_packet()
                .expect("read")
                .expect("next")
                .data
                .as_slice(),
            &[9]
        );
    }
}

#[test]
fn direct_packet_one_byte_forward_reads() {
    let bytes = [0xa5; 512];
    let mut src = SliceSource::new(packet_stream(&[], &simple_block(1, 0, 0x80, &bytes)), false);
    src.read_limit = 1;
    let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    assert_eq!(
        d.read_packet()
            .expect("read")
            .expect("packet")
            .data
            .as_slice(),
        bytes
    );
    assert!(d.read_packet().expect("eof").is_none());
}

struct FailOn(usize);
impl huitzil_core::Allocator for FailOn {
    fn alloc(&mut self, size: usize) -> Result<huitzil_core::PacketBuf, huitzil_core::AllocError> {
        self.0 = self.0.saturating_sub(1);
        if self.0 == 0 {
            self.0 = usize::MAX;
            return Err(huitzil_core::AllocError::OutOfMemory { requested: size });
        }
        HeapAllocator.alloc(size)
    }
}

#[test]
fn direct_packet_failure_skips_undeclared_track_and_consumes_payload() {
    let mut blocks = simple_block(2, 0, 0x80, &[1]);
    blocks.extend(simple_block(1, 0, 0x80, &[7; 70000]));
    blocks.extend(simple_block(1, 1, 0x80, &[8]));
    let src = SliceSource::new(packet_stream(&[], &blocks), false);
    let mut d = MkvDemuxer::open(src, FailOn(1), Limits::default()).expect("open");
    assert!(matches!(
        d.read_packet(),
        Err(Error::Alloc(huitzil_core::AllocError::OutOfMemory {
            requested: 70000
        }))
    ));
    assert_eq!(
        d.read_packet()
            .expect("read")
            .expect("next")
            .data
            .as_slice(),
        &[8]
    );
}

#[test]
fn laced_header_stripping_reports_failure_at_failed_frame() {
    let mut comp = ebml_uint(0x4254, 3);
    comp.extend(ebml_elem(0x4255, &[0x0b, 0x77]));
    let enc = ebml_elem(0x6D80, &ebml_elem(0x6240, &ebml_elem(0x5034, &comp)));
    let blocks = simple_block(1, 0, 0x84, &[2, 11, 22, 33]);
    let src = SliceSource::new(packet_stream(&enc, &blocks), false);
    let mut d = MkvDemuxer::open(src, FailOn(2), Limits::default()).expect("open");
    assert_eq!(
        d.read_packet()
            .expect("read")
            .expect("first")
            .data
            .as_slice(),
        &[0x0b, 0x77, 11]
    );
    assert!(matches!(d.read_packet(), Err(Error::Alloc(_))));
    assert_eq!(
        d.read_packet()
            .expect("read")
            .expect("third")
            .data
            .as_slice(),
        &[0x0b, 0x77, 33]
    );
}

#[test]
fn seekhead_pins_bounded_cues_window_once() {
    for extra in [0, 65536] {
        let mut data = include_bytes!("../../../test-media/open/avc.mkv").to_vec();
        let offset = data
            .windows(4)
            .rposition(|id| id == [0x1c, 0x53, 0xbb, 0x6b])
            .unwrap();
        data.resize(data.len() + extra, 0);
        let len = (data.len() - offset).min(65536);
        let src = SliceSource::new(data, true);
        let hints = src.hints.clone();
        let _d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
        assert_eq!(
            *hints.lock().unwrap(),
            [TransportHint::IndexAt {
                offset: offset as u64,
                len: len as u64
            }]
        );
    }
}

fn addition_file(mapping: &[u8], additions: &[u8], frame: &[u8]) -> Vec<u8> {
    let group = ebml_elem(
        0xa0,
        &[ebml_elem(0x75a1, additions), ebml_elem(0xa1, frame)].concat(),
    );
    let unknown = ebml_elem(
        0xa0,
        &[
            ebml_elem(0xa1, &[0x82, 0, 0, 0, 9]),
            ebml_elem(0x75a1, &[0]),
        ]
        .concat(),
    );
    let cluster = ebml_elem(
        0x1f43b675,
        &[
            ebml_uint(0xe7, 0),
            unknown,
            group,
            simple_block(1, 10, 0, b"end"),
        ]
        .concat(),
    );
    [
        ebml_header("matroska"),
        minimal_segment(&audio_track_entry(1, "A_OPUS", mapping), &cluster),
    ]
    .concat()
}

#[test]
fn mkv_d44_additions() {
    use huitzil_core::SideDataKind::{BlockAdditional, Hdr10Plus};
    let hdr = [0xb5, 0, 0x3c, 0, 1, 4, 8];
    let more = |id, bytes: &[u8]| {
        ebml_elem(
            0xa6,
            &[ebml_elem(0xa5, bytes), ebml_uint(0xee, id)].concat(),
        )
    };
    let additions = [
        ebml_elem(0xa6, &ebml_elem(0xa5, b"default")),
        more(5, &hdr),
        more(4, &hdr),
        more(5, b"other"),
    ]
    .concat();
    let mapping = |id, ty| {
        ebml_elem(
            0x41e4,
            &[
                ebml_uint(0x41f0, id),
                ebml_uint(0x41e7, ty),
                ebml_elem(0x41ed, b"x"),
            ]
            .concat(),
        )
    };
    for override_four in [false, true] {
        let mut maps = mapping(5, 4);
        if override_four {
            maps.extend(mapping(4, 7));
        }
        // Xiph lace, empty first slot.
        let file = addition_file(&maps, &additions, &[0x81, 0, 0, 2, 2, 0, 1, 8, 9]);
        let mut d = MkvDemuxer::open(
            SliceSource::new(file, true),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap();
        assert_eq!(d.tracks()[0].block_addition_mappings[0].extra_data, b"x");
        let p = d.read_packet().unwrap().unwrap();
        assert_eq!(p.data.as_slice(), [8]);
        assert_eq!(
            p.side_data
                .iter()
                .map(|s| (s.kind, s.id, s.mapping_type))
                .collect::<Vec<_>>(),
            [
                (BlockAdditional, 1, 0),
                (Hdr10Plus, 5, 4),
                if override_four {
                    (BlockAdditional, 4, 7)
                } else {
                    (Hdr10Plus, 4, 0)
                },
                (BlockAdditional, 5, 4)
            ]
        );
        assert_eq!(p.side_data[1].data, hdr);
        assert!(d.read_packet().unwrap().unwrap().side_data.is_empty());
        assert!(d.take_diagnostics().is_empty());
    }
}

#[test]
fn mkv_d44_damage() {
    let more = ebml_elem(0xa6, &ebml_elem(0xa5, b"12345"));
    for (bytes, count, size) in [
        ([more.clone(), more.clone()].concat(), 1, 100),
        ([more.clone(), more.clone()].concat(), 2, 9),
        ([more, vec![0xa6, 0x82, 0xa5, 0x83]].concat(), 2, 100),
    ] {
        let file = addition_file(&[], &bytes, &[0x81, 0, 0, 0, 1]);
        let mut d = MkvDemuxer::open(
            SliceSource::new(file, true),
            HeapAllocator,
            Limits {
                max_packet_size: size,
                max_block_additions: count,
                ..Limits::default()
            },
        )
        .unwrap();
        let p = d.read_packet().unwrap().unwrap();
        assert_eq!(p.data.as_slice(), [1]);
        assert!(p.side_data.is_empty());
        assert_eq!(d.read_packet().unwrap().unwrap().data.as_slice(), b"end");
        assert_eq!(
            d.take_diagnostics()
                .iter()
                .map(|d| d.rule)
                .collect::<Vec<_>>(),
            ["MKV-D44"]
        );
    }
}

#[cfg(feature = "webvtt")]
#[test]
fn webvtt_muxed_and_sidecar() {
    let mut mkv = MkvDemuxer::open(
        SliceSource::from_fixture("cues.mkv", true),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let mut vtt = huitzil_container::webvtt::WebVttDemuxer::open(
        SliceSource::from_fixture("cues.vtt", true),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    for i in 0..4 {
        let a = mkv.read_packet().unwrap().unwrap();
        let b = vtt.read_packet().unwrap().unwrap();
        assert_eq!(
            (a.pts, a.dts, a.duration, a.data.as_slice()),
            (b.pts, b.dts, b.duration, b.data.as_slice())
        );
        assert_eq!(a.side_data, b.side_data);
        assert_eq!(a.side_data.is_empty(), i == 3);
    }
    mkv.seek(1_000_000).unwrap();
    assert_eq!(
        mkv.read_packet().unwrap().unwrap().side_data[0].data,
        b"align:end line:1\nfirst\n"
    );
}

#[test]
fn mkv_d44_oversized_group_is_jumped_over() {
    struct Counting(SliceSource, std::rc::Rc<std::cell::Cell<usize>>);
    impl ByteSource for Counting {
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let n = self.0.read_at(off, buf)?;
            self.1.update(|v| v + n);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            self.0.size()
        }
        fn seekable(&self) -> bool {
            self.0.seekable()
        }
    }
    let group = ebml_elem(
        0xa0,
        &[
            ebml_elem(0xa1, &[0x81, 0, 0, 0, 1]),
            ebml_elem(0xec, &vec![0; 4 << 20]),
        ]
        .concat(),
    );
    let cluster = ebml_elem(
        0x1f43b675,
        &[ebml_uint(0xe7, 0), group, simple_block(1, 10, 0, b"end")].concat(),
    );
    let file = [
        ebml_header("matroska"),
        minimal_segment(&audio_track_entry(1, "A_OPUS", &[]), &cluster),
    ]
    .concat();
    let read = std::rc::Rc::default();
    let limits = Limits {
        max_packet_size: 100,
        ..Limits::default()
    };
    let source = Counting(SliceSource::new(file, true), std::rc::Rc::clone(&read));
    let mut d = MkvDemuxer::open(source, HeapAllocator, limits).unwrap();
    assert_eq!(d.read_packet().unwrap().unwrap().data.as_slice(), b"end");
    assert_eq!(d.take_diagnostics()[0].rule, "MKV-D37");
    assert!(read.get() < 1 << 20, "read {} bytes", read.get());
}

#[test]
fn mkv_d44_truncated_outer() {
    let group = ebml_elem(
        0xa0,
        &[
            ebml_elem(0xa1, &[0x81, 0, 0, 0, 1]),
            vec![0x75, 0xa1, 0x85, 0xa6],
        ]
        .concat(),
    );
    let cluster = ebml_elem(
        0x1f43b675,
        &[ebml_uint(0xe7, 0), group, simple_block(1, 10, 0, b"end")].concat(),
    );
    let file = [
        ebml_header("matroska"),
        minimal_segment(&audio_track_entry(1, "A_OPUS", &[]), &cluster),
    ]
    .concat();
    let mut d = MkvDemuxer::open(
        SliceSource::new(file, true),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    assert_eq!(d.read_packet().unwrap().unwrap().data.as_slice(), [1]);
    assert_eq!(d.read_packet().unwrap().unwrap().data.as_slice(), b"end");
    assert_eq!(d.take_diagnostics()[0].rule, "MKV-D44");
}

#[test]
fn mkv_d44_mapping_without_id_and_dv_override() {
    let maps = [
        ebml_elem(0x41e4, &ebml_uint(0x41e7, 9)),
        ebml_elem(
            0x41e4,
            &[ebml_uint(0x41f0, 4), ebml_uint(0x41e7, 0x6476_6343)].concat(),
        ),
    ]
    .concat();
    let more = ebml_elem(
        0xa6,
        &[
            ebml_uint(0xee, 4),
            ebml_elem(0xa5, &[0xb5, 0, 0x3c, 0, 1, 4]),
        ]
        .concat(),
    );
    let file = addition_file(&maps, &more, &[0x81, 0, 0, 0, 1]);
    let mut d = MkvDemuxer::open(
        SliceSource::new(file, true),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let p = d.read_packet().unwrap().unwrap();
    assert_eq!(
        p.side_data[0].kind,
        huitzil_core::SideDataKind::BlockAdditional
    );
    assert_eq!(p.side_data[0].mapping_type, 0x6476_6343);
    let mappings = &d.tracks()[0].block_addition_mappings;
    assert_eq!(mappings.len(), 1);
    assert_eq!((mappings[0].id, mappings[0].mapping_type), (0, 9));
}

// Header stripping removes the first three bytes of each NAL length.
fn keyframe_hdr_mkv(blocks: Vec<u8>) -> Vec<u8> {
    let comp = [ebml_uint(0x4254, 3), ebml_elem(0x4255, &[0, 0, 0])].concat();
    let mut config = [0; 23];
    config[0] = 1;
    config[21] = 3;
    let track = ebml_elem(
        0xae,
        &[
            ebml_uint(0xd7, 1),
            ebml_uint(0x83, 1),
            ebml_elem(0x86, b"V_MPEGH/ISO/HEVC"),
            ebml_elem(0x63a2, &config),
            ebml_elem(
                0xe0,
                &[
                    ebml_uint(0xb0, 64),
                    ebml_uint(0xba, 64),
                    ebml_elem(
                        0x55b0,
                        &[ebml_uint(0x55bc, 42), ebml_uint(0x55bd, 12)].concat(),
                    ),
                ]
                .concat(),
            ),
            ebml_elem(0x6d80, &ebml_elem(0x6240, &ebml_elem(0x5034, &comp))),
        ]
        .concat(),
    );
    let cluster = ebml_elem(0x1f43_b675, &[ebml_uint(0xe7, 0), blocks].concat());
    [ebml_header("matroska"), minimal_segment(&track, &cluster)].concat()
}

fn stripped_hdr_sample() -> Vec<u8> {
    [
        vec![35, 78, 1, 144, 4, 3, 232, 1, 144, 137, 24],
        vec![1; 24],
        vec![128],
    ]
    .concat()
}

#[test]
fn keyframe_hdr_blocks() {
    let sample = stripped_hdr_sample();
    let mut block = vec![0x81, 0, 0, 0];
    block.extend(&sample);
    let referenced = ebml_elem(
        0xa0,
        &[ebml_elem(0xa1, &block), ebml_uint(0xfb, 1)].concat(),
    );
    for key in [
        simple_block(1, 0, 128, &sample),
        ebml_elem(0xa0, &ebml_elem(0xa1, &block)),
    ] {
        let offsets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let src = SeekSource {
            inner: SliceSource::new(keyframe_hdr_mkv([referenced.clone(), key].concat()), true),
            offsets: offsets.clone(),
            known: true,
        };
        let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
        assert_eq!(offsets.lock().unwrap().len(), 1);
        assert!(!d.read_packet().unwrap().unwrap().keyframe);
        assert!(
            d.tracks()[0]
                .codec
                .video
                .as_ref()
                .unwrap()
                .mastering_display
                .is_none()
        );
        let p = d.read_packet().unwrap().unwrap();
        assert!(p.keyframe);
        assert_eq!(p.data.as_slice(), [&[0, 0, 0][..], &sample].concat());
        let v = d.tracks()[0].codec.video.as_ref().unwrap();
        assert_eq!(v.content_light.unwrap().max_cll, 42);
        assert_eq!(v.mastering_display.unwrap().white_point_xy, (257, 257));
    }
}

/// MKV-D53. `mkvmerge` leaves the brightness of an HDR film in the pictures.
#[test]
fn what_the_first_picture_says() {
    use huitzil_container::any::AnyDemuxer;
    let film = include_bytes!("fixtures/mkv/hdr_in_picture.mkv").to_vec();
    let find = |bytes: &[u8]| film.windows(bytes.len()).position(|w| w == bytes).unwrap();
    // A message of another kind, a first picture that isn't a keyframe.
    let (mut silent, mut middle) = (film.clone(), film.clone());
    for head in [[78, 1, 137, 24], [78, 1, 144, 4]] {
        silent[find(&head) + 2] = 200;
    }
    let flags = find(&[0x1f, 0x43, 0xb6, 0x75]) + 4;
    let flags = flags
        + film[flags..]
            .windows(4)
            .position(|w| w == [0x81, 0, 0, 0x80])
            .unwrap()
        + 3;
    middle[flags] = 0;
    let sdr = include_bytes!("fixtures/mkv/mkv_h264_aac.mkv").to_vec();
    for (film, at_open, known, light) in [
        (sdr, true, true, None),
        (film.clone(), false, true, Some(1000)),
        (silent, false, true, None),
        (middle, false, false, None),
    ] {
        let source = SliceSource::new(film, true);
        let mut d = AnyDemuxer::open("mkv", source, HeapAllocator, Limits::default()).unwrap();
        assert_eq!(d.picture_known(), at_open);
        d.first_times().unwrap();
        assert_eq!(d.picture_known(), known);
        let video = d.tracks()[0].codec.video.clone().unwrap();
        assert_eq!(video.content_light.map(|l| l.max_cll), light);
        assert_eq!(video.mastering_display.is_some(), light.is_some());
    }
}

#[test]
fn keyframe_hdr_only_once() {
    for first in [&[2, 38, 1][..], &[99, 78, 1], &[]] {
        let blocks = [
            simple_block(1, 0, 128, first),
            simple_block(1, 1, 128, &stripped_hdr_sample()),
        ]
        .concat();
        let mut d = MkvDemuxer::open(
            SliceSource::new(keyframe_hdr_mkv(blocks), true),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap();
        for _ in 0..2 {
            assert!(d.read_packet().unwrap().unwrap().keyframe);
            assert!(
                d.tracks()[0]
                    .codec
                    .video
                    .as_ref()
                    .unwrap()
                    .mastering_display
                    .is_none()
            );
        }
    }
}
