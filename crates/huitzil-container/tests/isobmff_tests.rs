// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use huitzil_container::isobmff::FragmentedMp4Demuxer;
use huitzil_container::isobmff::boxes::{
    ElstEntry, compute_edit_offset, parse_clli, parse_colr, parse_elst, parse_esds_dsi, parse_hdlr,
    parse_mdcv, parse_mdhd, parse_mfhd, parse_moof, parse_mvhd_timescale, parse_stsd, parse_tfdt,
    parse_tfhd, parse_tkhd, parse_trex,
};
use huitzil_core::{ByteSource, CodecConfig, CodecId, HeapAllocator, IoError, Limits, TrackKind};

/// A non-seekable `ByteSource` that panics if any read requests an offset
/// below the end of what has already been consumed.
struct ForwardOnlyPanickingSource<'a> {
    data: &'a [u8],
    consumed: u64,
}

impl<'a> ForwardOnlyPanickingSource<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, consumed: 0 }
    }
}

impl ByteSource for ForwardOnlyPanickingSource<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        assert!(
            offset >= self.consumed,
            "backwards read detected: requested offset {offset} < consumed {}",
            self.consumed
        );
        if offset as usize >= self.data.len() {
            return Ok(0);
        }
        let avail = &self.data[offset as usize..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.consumed = offset + n as u64;
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }

    fn seekable(&self) -> bool {
        false
    }
}

fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

#[test]
fn parse_mvhd_v0_and_v1() {
    let mut v0 = vec![0u8; 16];
    v0[12..16].copy_from_slice(&1000u32.to_be_bytes());
    assert_eq!(parse_mvhd_timescale(&v0), Some(1000));

    let mut v1 = vec![0u8; 24];
    v1[0] = 1;
    v1[20..24].copy_from_slice(&90_000u32.to_be_bytes());
    assert_eq!(parse_mvhd_timescale(&v1), Some(90_000));
}

#[test]
fn parse_tkhd_v0() {
    let mut v0 = vec![0u8; 16];
    v0[3] = 0x03; // enabled + in_movie
    v0[12..16].copy_from_slice(&2u32.to_be_bytes());
    assert_eq!(parse_tkhd(&v0), Some((2, true)));
}

#[test]
fn parse_mdhd_and_hdlr() {
    let mut mdhd = vec![0u8; 24];
    mdhd[12..16].copy_from_slice(&48_000u32.to_be_bytes());
    mdhd[16..20].copy_from_slice(&96_000u32.to_be_bytes());
    // "eng" = (5 << 10) | (14 << 5) | 7 = 0x15c7
    mdhd[20..22].copy_from_slice(&0x15c7u16.to_be_bytes());
    assert_eq!(
        parse_mdhd(&mdhd),
        Some((48_000, Some(96_000), Some("eng".to_string())))
    );

    let mut hdlr = vec![0u8; 12];
    hdlr[8..12].copy_from_slice(b"vide");
    assert_eq!(parse_hdlr(&hdlr), Some(TrackKind::Video));
    hdlr[8..12].copy_from_slice(b"soun");
    assert_eq!(parse_hdlr(&hdlr), Some(TrackKind::Audio));
}

#[test]
fn parse_elst_and_edit_offset() {
    let mut elst = vec![0u8; 8 + 24];
    elst[4..8].copy_from_slice(&2u32.to_be_bytes());
    // Entry 0: empty edit, seg_dur=500, media_time=-1
    elst[8..12].copy_from_slice(&500u32.to_be_bytes());
    elst[12..16].copy_from_slice(&(-1i32).to_be_bytes());
    elst[16..18].copy_from_slice(&1i16.to_be_bytes());
    // Entry 1: media edit, seg_dur=1000, media_time=1024
    elst[20..24].copy_from_slice(&1000u32.to_be_bytes());
    elst[24..28].copy_from_slice(&1024i32.to_be_bytes());
    elst[28..30].copy_from_slice(&1i16.to_be_bytes());

    let entries = parse_elst(&elst);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0],
        ElstEntry {
            segment_duration: 500,
            media_time: -1,
            media_rate_integer: 1
        }
    );
    // 500 / 1000 * 48000 = 24000; 24000 - 1024 = 22976
    assert_eq!(compute_edit_offset(&entries, 1000, 48_000), 22_976);
}

#[test]
fn parse_stsd_video_and_hdr_boxes() {
    let colr = parse_colr(b"nclx\x00\x09\x00\x10\x00\x09\x80").unwrap();
    assert_eq!(colr.primaries, 9);
    assert_eq!(colr.transfer, 16);
    assert_eq!(colr.matrix, 9);
    assert_eq!(colr.full_range, Some(true));

    let mut mdcv_bytes = [0u8; 24];
    mdcv_bytes[16..20].copy_from_slice(&10_000_000u32.to_be_bytes());
    mdcv_bytes[20..24].copy_from_slice(&50u32.to_be_bytes());
    let mdcv = parse_mdcv(&mdcv_bytes).unwrap();
    assert_eq!(mdcv.max_luminance, 10_000_000);
    assert_eq!(mdcv.min_luminance, 50);

    let clli = parse_clli(&[0x03, 0xE8, 0x01, 0x90]).unwrap();
    assert_eq!(clli.max_cll, 1000);
    assert_eq!(clli.max_fall, 400);

    // Build minimal avc1 stsd entry
    let mut avc1_payload = vec![0u8; 78];
    avc1_payload[24..26].copy_from_slice(&1920u16.to_be_bytes());
    avc1_payload[26..28].copy_from_slice(&1080u16.to_be_bytes());
    avc1_payload.extend_from_slice(&make_box(b"avcC", &[0x01, 0x64, 0x00, 0x28]));
    avc1_payload.extend_from_slice(&make_box(b"dvcC", &[0x01, 0x00, 0x08, 0x00]));

    let mut stsd = vec![0u8; 8];
    stsd[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsd.extend_from_slice(&make_box(b"avc1", &avc1_payload));

    let cfg = parse_stsd(&stsd).unwrap();
    assert_eq!(cfg.codec, CodecId::H264);
    assert_eq!(cfg.extradata, vec![0x01, 0x64, 0x00, 0x28]);
    let v = cfg.video.unwrap();
    assert_eq!(v.width, 1920);
    assert_eq!(v.height, 1080);
    assert_eq!(v.dolby_vision_config, Some(vec![0x01, 0x00, 0x08, 0x00]));
}

// Sound entry with a QTFF version 1 or 2 extension and boxes after it.
fn sound_entry(kind: &[u8; 4], bits: u16, extension: &[u8], boxes: &[u8]) -> CodecConfig {
    let mut entry = vec![0u8; 28];
    entry[9] = match extension.len() {
        0 => 0,
        16 => 1,
        _ => 2,
    };
    entry[17] = if entry[9] == 2 { 3 } else { 2 };
    entry[18..20].copy_from_slice(&bits.to_be_bytes());
    let rate: u32 = if entry[9] == 2 { 1 } else { 48_000 };
    entry[24..28].copy_from_slice(&(rate << 16).to_be_bytes());
    entry.extend_from_slice(extension);
    entry.extend_from_slice(boxes);
    let mut stsd = vec![0u8; 8];
    stsd[7] = 1;
    stsd.extend_from_slice(&make_box(kind, &entry));
    parse_stsd(&stsd).unwrap()
}

#[test]
fn quicktime_pcm_byte_order() {
    let enda = |v: u8| make_box(b"wave", &make_box(b"enda", &[0, v]));
    for (kind, bits, float) in [
        (b"in24", 24, false),
        (b"in32", 32, false),
        (b"fl32", 32, true),
        (b"fl64", 64, true),
    ] {
        for (boxes, big_endian) in [(Vec::new(), true), (enda(0), true), (enda(1), false)] {
            assert_eq!(
                sound_entry(kind, 16, &[0; 16], &boxes).codec,
                CodecId::Pcm {
                    bits,
                    float,
                    big_endian
                }
            );
        }
    }
    let pcm = |bits, big_endian| CodecId::Pcm {
        bits,
        float: false,
        big_endian,
    };
    assert_eq!(sound_entry(b"sowt", 16, &[], &[]).codec, pcm(16, false));
    assert_eq!(sound_entry(b"twos", 16, &[], &[]).codec, pcm(16, true));
    assert_eq!(sound_entry(b"raw ", 8, &[], &[]).codec, pcm(8, true));
    // Eight bits are signed here (`PcmS8`), unlike `raw ` (unsigned).
    for kind in [b"sowt", b"twos"] {
        assert_eq!(sound_entry(kind, 8, &[], &[]).codec, CodecId::PcmS8);
        for bits in [0, 12] {
            assert_eq!(
                sound_entry(kind, bits, &[], &[]).codec,
                CodecId::Unknown(*kind)
            );
        }
    }
}

#[test]
fn pcm_with_a_configuration_box() {
    let entry = |kind, setup: &[u8]| sound_entry(kind, 16, &[], &make_box(b"pcmC", setup));
    let codec = |kind, flags, bits| entry(kind, &[0, 0, 0, 0, flags, bits]).codec;
    for (flags, big_endian) in [(0, true), (1, false)] {
        for (kind, bits, float) in [
            (b"ipcm", 16, false),
            (b"ipcm", 24, false),
            (b"ipcm", 32, false),
            (b"fpcm", 32, true),
            (b"fpcm", 64, true),
        ] {
            let expected = CodecId::Pcm {
                bits,
                float,
                big_endian,
            };
            assert_eq!(codec(kind, flags, bits), expected);
        }
    }
    let audio = entry(b"ipcm", &[0, 0, 0, 0, 1, 24]).audio.unwrap();
    assert_eq!((audio.channels, audio.sample_rate), (2, 48_000));
    // Eight bits, odd sizes, other versions and a missing or short box.
    for (kind, bits) in [(b"ipcm", 8), (b"ipcm", 20), (b"ipcm", 64), (b"fpcm", 16)] {
        assert_eq!(codec(kind, 1, bits), CodecId::Unknown(*kind));
    }
    for setup in [&[1, 0, 0, 0, 1, 16][..], &[0, 0, 0, 0, 1], &[]] {
        assert_eq!(entry(b"ipcm", setup).codec, CodecId::Unknown(*b"ipcm"));
    }
    assert_eq!(
        sound_entry(b"ipcm", 16, &[], &[]).codec,
        CodecId::Unknown(*b"ipcm")
    );
}

#[test]
fn sample_rates_above_65535_hz() {
    let rate = |version, kind: &[u8; 4], boxes: &[u8]| {
        let mut entry = vec![0u8; 28];
        entry[9] = version;
        entry[17] = 2;
        entry[19] = 16;
        entry[24..26].copy_from_slice(&48_000u16.to_be_bytes());
        entry.extend_from_slice(boxes);
        let mut stsd = vec![version, 0, 0, 0, 0, 0, 0, 1];
        stsd.extend(make_box(kind, &entry));
        let config = parse_stsd(&stsd).unwrap();
        (config.codec, config.audio.unwrap().sample_rate)
    };
    let pcm = CodecId::Pcm {
        bits: 24,
        float: false,
        big_endian: false,
    };
    let setup = make_box(b"pcmC", &[0, 0, 0, 0, 1, 24]);
    let srat = make_box(b"srat", &[0, 0, 0, 0, 0, 1, 0x77, 0]);
    // Version 1 here only adds boxes, in any order. QuickTime adds fields.
    assert_eq!(
        rate(1, b"ipcm", &[srat.clone(), setup.clone()].concat()),
        (pcm, 96_000)
    );
    assert_eq!(
        rate(1, b"ipcm", &[setup.clone(), srat].concat()),
        (pcm, 96_000)
    );
    assert_eq!(rate(1, b"ipcm", &setup), (pcm, 48_000));
    let zero = make_box(b"srat", &[0; 8]);
    assert_eq!(rate(1, b"ipcm", &[setup, zero].concat()), (pcm, 48_000));

    // FLAC and ALAC have the real rate in their setup.
    let mut flac = vec![0u8; 42];
    flac[4..8].copy_from_slice(&[0x80, 0, 0, 34]);
    let flac = |hz: u32| {
        let mut b = flac.clone();
        b[18..22].copy_from_slice(&(hz << 12 | 0x2f0).to_be_bytes());
        make_box(b"dfLa", &b)
    };
    assert_eq!(rate(0, b"fLaC", &flac(192_000)), (CodecId::Flac, 192_000));
    assert_eq!(rate(0, b"fLaC", &flac(0)), (CodecId::Flac, 48_000));
    let alac = |hz: u32| {
        let mut b = vec![0u8; 28];
        b[24..].copy_from_slice(&hz.to_be_bytes());
        make_box(b"alac", &b)
    };
    assert_eq!(rate(0, b"alac", &alac(88_200)), (CodecId::Alac, 88_200));
    assert_eq!(rate(0, b"alac", &alac(0)), (CodecId::Alac, 48_000));
}

#[test]
fn quicktime_setup_inside_wave() {
    let mut esds = vec![0, 0, 0, 0, 3, 22, 0, 1, 0, 4, 17, 0x40, 0x15];
    esds.extend([0; 11]);
    esds.extend([5, 2, 0x11, 0x90]);
    let wave = [
        make_box(b"frma", b"mp4a"),
        make_box(b"esds", &esds),
        make_box(&[0; 4], &[]),
    ]
    .concat();
    let cfg = sound_entry(b"mp4a", 16, &[0; 16], &make_box(b"wave", &wave));
    assert_eq!((cfg.codec, cfg.extradata), (CodecId::Aac, vec![0x11, 0x90]));
    let cookie = make_box(b"alac", &[7; 28]);
    let cfg = sound_entry(b"alac", 16, &[0; 16], &make_box(b"wave", &cookie));
    assert_eq!((cfg.codec, cfg.extradata), (CodecId::Alac, cookie));
}

#[test]
fn quicktime_version_2_sound() {
    let mut extension = 72u32.to_be_bytes().to_vec();
    extension.extend(96_000f64.to_be_bytes());
    extension.extend(6u32.to_be_bytes());
    extension.resize(36, 0);
    for kind in [b"alac", b"mp4a"] {
        let audio = sound_entry(kind, 16, &extension, &[]).audio.unwrap();
        assert_eq!((audio.sample_rate, audio.channels), (96_000, 6));
    }
    extension[4..12].copy_from_slice(&f64::NAN.to_be_bytes());
    extension[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
    let audio = sound_entry(b"alac", 16, &extension, &[]).audio.unwrap();
    assert_eq!((audio.sample_rate, audio.channels), (0, 0));
}

#[test]
fn parse_esds_extracts_aac_dsi() {
    // FullBox(4) + ES_Descr(0x03, len=23, ES_ID=1, flags=0)
    //   + DecoderConfig(0x04, len=18, 13 bytes)
    //     + DecoderSpecificInfo(0x05, len=2, [0x11, 0x90])
    let mut esds = vec![0u8; 4];
    esds.extend_from_slice(&[0x03, 22, 0x00, 0x01, 0x00]);
    esds.extend_from_slice(&[0x04, 17]);
    esds.extend_from_slice(&[0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    esds.extend_from_slice(&[0x05, 0x02, 0x11, 0x90]);
    assert_eq!(parse_esds_dsi(&esds), Some(vec![0x11, 0x90]));
}

#[test]
fn parse_trex_and_moof_tfhd_tfdt_trun() {
    let mut trex_bytes = vec![0u8; 24];
    trex_bytes[4..8].copy_from_slice(&1u32.to_be_bytes());
    trex_bytes[8..12].copy_from_slice(&1u32.to_be_bytes());
    trex_bytes[12..16].copy_from_slice(&512u32.to_be_bytes());
    let trex = parse_trex(&trex_bytes).unwrap();
    assert_eq!(trex.track_id, 1);
    assert_eq!(trex.default_sample_duration, 512);

    let mut mfhd_bytes = vec![0u8; 8];
    mfhd_bytes[4..8].copy_from_slice(&7u32.to_be_bytes());
    assert_eq!(parse_mfhd(&mfhd_bytes), Some(7));

    let mut tfhd_bytes = vec![0u8; 8];
    tfhd_bytes[1] = 0x02; // default_base_is_moof (0x020000)
    tfhd_bytes[4..8].copy_from_slice(&1u32.to_be_bytes());
    let tfhd = parse_tfhd(&tfhd_bytes).unwrap();
    assert_eq!(tfhd.track_id, 1);
    assert!(tfhd.default_base_is_moof);

    let mut tfdt_bytes = vec![0u8; 8];
    tfdt_bytes[4..8].copy_from_slice(&1024u32.to_be_bytes());
    assert_eq!(parse_tfdt(&tfdt_bytes), Some(1024));

    // trun with data_offset (0x01) + sample_size (0x200), 1 sample of size 100
    let mut trun_bytes = vec![0u8; 16];
    trun_bytes[2] = 0x02;
    trun_bytes[3] = 0x01;
    trun_bytes[4..8].copy_from_slice(&1u32.to_be_bytes());
    trun_bytes[8..12].copy_from_slice(&128i32.to_be_bytes());
    trun_bytes[12..16].copy_from_slice(&100u32.to_be_bytes());

    let mut traf_payload = Vec::new();
    traf_payload.extend_from_slice(&make_box(b"tfhd", &tfhd_bytes));
    traf_payload.extend_from_slice(&make_box(b"tfdt", &tfdt_bytes));
    traf_payload.extend_from_slice(&make_box(b"trun", &trun_bytes));

    let mut moof_payload = Vec::new();
    moof_payload.extend_from_slice(&make_box(b"mfhd", &mfhd_bytes));
    moof_payload.extend_from_slice(&make_box(b"traf", &traf_payload));

    let moof = parse_moof(&moof_payload, &Limits::default()).unwrap();
    assert_eq!(moof.sequence_number, 7);
    assert_eq!(moof.trafs.len(), 1);
    assert_eq!(moof.trafs[0].truns[0].samples.len(), 1);
    assert_eq!(moof.trafs[0].truns[0].samples[0].size, Some(100));
}

fn load_tiny_fixture() -> &'static [u8] {
    include_bytes!("fixtures/tiny_h264_aac.mp4")
}

/// Finds all top-level `moof` offsets in a valid fMP4 buffer.
fn find_top_level_boxes(data: &[u8]) -> Vec<(usize, usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= data.len() {
        let sz =
            u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        let fourcc = [data[off + 4], data[off + 5], data[off + 6], data[off + 7]];
        if sz < 8 || off + sz > data.len() {
            break;
        }
        out.push((off, sz, fourcc));
        off += sz;
    }
    out
}

fn cuts_of_sound(source: impl ByteSource) -> Vec<u32> {
    use huitzil_container::isobmff::Mp4Demuxer;
    let mut d = Mp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();
    let mut found = vec![];
    while let Some(p) = d.read_packet().unwrap() {
        let track = d.tracks().iter().find(|t| t.id == p.track_id).unwrap();
        if track.kind == TrackKind::Audio {
            found.push(p.trim_start_samples);
        } else {
            assert_eq!(p.trim_start_samples, 0);
        }
    }
    found
}

/// As many samples as in ffprobe's `skip_samples`, which has them all at the first packet, even if that one is shorter.
#[test]
fn sound_before_the_start_is_to_be_cut() {
    for (media_time, cuts) in [
        (1024, [1024, 0]),
        (1500, [1024, 476]),
        (312, [312, 0]),
        (0, [0, 0]),
    ] {
        let mut data = load_tiny_fixture().to_vec();
        // The edit list of the sound track is the last one.
        let list = data.windows(4).rposition(|w| w == b"elst").unwrap();
        data[list + 16..list + 20].copy_from_slice(&i32::to_be_bytes(media_time));
        for found in [
            cuts_of_sound(ForwardOnlyPanickingSource::new(&data)),
            cuts_of_sound(SeekableMemSource { data: &data }),
        ] {
            assert_eq!(found[..2], cuts, "{media_time}");
            assert!(found[2..].iter().all(|&n| n == 0));
        }
    }
}

/// HE-AAC with 24 kHz in the sample entry and 48 kHz for the listener. The cut counts samples of what is heard.
#[test]
fn sound_to_be_cut_counts_at_the_decoded_rate() {
    // SBR at 48 kHz over 24 kHz, named first or after the plain part
    for setup in [[0x2b, 0x09, 0x88, 0, 0], [0x13, 0x08, 0x56, 0xe5, 0x98]] {
        let mut data = load_tiny_fixture().to_vec();
        let entry = data.windows(4).position(|w| w == b"mp4a").unwrap();
        assert_eq!(data[entry + 28..entry + 30], [0xbb, 0x80]);
        data[entry + 28..entry + 30].copy_from_slice(&24000u16.to_be_bytes());
        let config = [0x11, 0x88, 0x56, 0xe5, 0];
        let config = data.windows(5).position(|w| w == config).unwrap();
        data[config..config + 5].copy_from_slice(&setup);
        let list = data.windows(4).rposition(|w| w == b"elst").unwrap();
        data[list + 16..list + 20].copy_from_slice(&i32::to_be_bytes(1500));
        let found = cuts_of_sound(SeekableMemSource { data: &data });
        assert_eq!(found[..3], [1024, 476, 0]);
    }
}

#[test]
fn committed_fixture_forward_only_no_backwards_reads() {
    let data = load_tiny_fixture();
    let source = ForwardOnlyPanickingSource::new(data);
    let mut demuxer = FragmentedMp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();

    assert_eq!(demuxer.tracks().len(), 2);
    assert_eq!(demuxer.tracks()[0].kind, TrackKind::Video);
    assert_eq!(demuxer.tracks()[0].codec.codec, CodecId::H264);
    assert_eq!(demuxer.tracks()[1].kind, TrackKind::Audio);
    assert_eq!(demuxer.tracks()[1].codec.codec, CodecId::Aac);

    let mut count = 0usize;
    let mut keyframes = 0usize;
    while let Some(pkt) = demuxer.read_packet().unwrap() {
        count += 1;
        if pkt.keyframe {
            keyframes += 1;
        }
        assert!(!pkt.data.is_empty());
    }
    assert!(count > 30, "expected >30 packets, got {count}");
    assert!(keyframes > 0);
    assert!(demuxer.take_diagnostics().is_empty());
}

#[test]
fn truncated_mid_fragment_returns_clean_eof() {
    let full = load_tiny_fixture();
    let truncated = &full[..full.len() / 2];
    let source = ForwardOnlyPanickingSource::new(truncated);
    let mut demuxer = FragmentedMp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();

    let mut count = 0usize;
    while let Some(_pkt) = demuxer.read_packet().unwrap() {
        count += 1;
    }
    assert!(count > 0);
    let diags = demuxer.take_diagnostics();
    assert!(
        diags.iter().any(|d| d.rule == "MP4-D05"),
        "expected MP4-D05 diagnostic, got {diags:?}"
    );
}

#[test]
fn resync_on_corrupt_moof_size() {
    let full = load_tiny_fixture();
    let boxes = find_top_level_boxes(full);
    let moofs: Vec<_> = boxes.iter().filter(|b| &b.2 == b"moof").collect();
    assert!(moofs.len() >= 3, "need at least 3 fragments");

    // Count packets in intact file
    let intact_count = {
        let mut d = FragmentedMp4Demuxer::open(
            ForwardOnlyPanickingSource::new(full),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap();
        let mut c = 0;
        while d.read_packet().unwrap().is_some() {
            c += 1;
        }
        c
    };

    // Corrupt the second moof's size field to exceed max_box_size (0x7FFF_FFFF)
    let mut damaged = full.to_vec();
    let (moof2_off, _, _) = *moofs[1];
    damaged[moof2_off..moof2_off + 4].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());

    let mut demuxer = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&damaged),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();

    let mut recovered_count = 0usize;
    while demuxer.read_packet().unwrap().is_some() {
        recovered_count += 1;
    }

    assert!(
        recovered_count > 0 && recovered_count < intact_count,
        "expected partial recovery: recovered={recovered_count}, intact={intact_count}"
    );
    let diags = demuxer.take_diagnostics();
    assert!(diags.iter().any(|d| d.rule == "MP4-D01"), "{diags:?}");
    assert!(diags.iter().any(|d| d.rule == "MP4-D10"), "{diags:?}");
}

#[test]
fn resync_on_corrupt_trun_sample_count() {
    let full = load_tiny_fixture();
    let boxes = find_top_level_boxes(full);
    let moofs: Vec<_> = boxes.iter().filter(|b| &b.2 == b"moof").collect();
    assert!(moofs.len() >= 3);

    let mut damaged = full.to_vec();
    let (moof2_off, moof2_sz, _) = *moofs[1];
    // Find "trun" inside moof2 and corrupt its sample_count (8 bytes after "trun")
    let slice = &mut damaged[moof2_off..moof2_off + moof2_sz];
    let trun_pos = slice
        .windows(4)
        .position(|w| w == b"trun")
        .expect("trun in moof2");
    slice[trun_pos + 8..trun_pos + 12].copy_from_slice(&0x0FFF_FFFFu32.to_be_bytes());

    let mut demuxer = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&damaged),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();

    let mut recovered_count = 0usize;
    while demuxer.read_packet().unwrap().is_some() {
        recovered_count += 1;
    }
    assert!(recovered_count > 0);
    let diags = demuxer.take_diagnostics();
    assert!(diags.iter().any(|d| d.rule == "MP4-D02"), "{diags:?}");
    assert!(diags.iter().any(|d| d.rule == "MP4-D10"), "{diags:?}");
}

#[test]
fn resync_on_corrupt_mdat_size() {
    let full = load_tiny_fixture();
    let boxes = find_top_level_boxes(full);
    let mdats: Vec<_> = boxes.iter().filter(|b| &b.2 == b"mdat").collect();
    assert!(mdats.len() >= 3);

    let mut damaged = full.to_vec();
    let (mdat2_off, _, _) = *mdats[1];
    // Set mdat2 size to 8 (smaller than samples declared by moof2)
    damaged[mdat2_off..mdat2_off + 4].copy_from_slice(&8u32.to_be_bytes());

    let mut demuxer = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&damaged),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();

    let mut recovered_count = 0usize;
    while demuxer.read_packet().unwrap().is_some() {
        recovered_count += 1;
    }
    assert!(recovered_count > 0);
    let diags = demuxer.take_diagnostics();
    assert!(diags.iter().any(|d| d.rule == "MP4-D03"), "{diags:?}");
    assert!(diags.iter().any(|d| d.rule == "MP4-D10"), "{diags:?}");
}

fn build_minimal_trak(
    track_id: u32,
    handler: &[u8; 4],
    codec_fourcc: &[u8; 4],
    timescale: u32,
    elst_media_time: Option<i32>,
    stsz_sample_count: u32,
) -> Vec<u8> {
    let mut tkhd = vec![0u8; 16];
    tkhd[3] = 0x03;
    tkhd[12..16].copy_from_slice(&track_id.to_be_bytes());

    let mut mdhd = vec![0u8; 24];
    mdhd[12..16].copy_from_slice(&timescale.to_be_bytes());

    let mut hdlr = vec![0u8; 12];
    hdlr[8..12].copy_from_slice(handler);

    let mut stsd = vec![0u8; 8];
    stsd[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsd.extend_from_slice(&make_box(codec_fourcc, &[0u8; 16]));

    let mut stbl_payload = make_box(b"stsd", &stsd);
    if stsz_sample_count > 0 {
        let mut stsz = vec![0u8; 12];
        stsz[8..12].copy_from_slice(&stsz_sample_count.to_be_bytes());
        stbl_payload.extend_from_slice(&make_box(b"stsz", &stsz));
    }

    let minf = make_box(b"minf", &make_box(b"stbl", &stbl_payload));
    let mut mdia_payload = Vec::new();
    mdia_payload.extend_from_slice(&make_box(b"mdhd", &mdhd));
    mdia_payload.extend_from_slice(&make_box(b"hdlr", &hdlr));
    mdia_payload.extend_from_slice(&minf);

    let mut trak_payload = make_box(b"tkhd", &tkhd);
    if let Some(mt) = elst_media_time {
        let mut elst = vec![0u8; 8 + 12];
        elst[4..8].copy_from_slice(&1u32.to_be_bytes());
        elst[12..16].copy_from_slice(&mt.to_be_bytes());
        elst[16..18].copy_from_slice(&1i16.to_be_bytes());
        trak_payload.extend_from_slice(&make_box(b"edts", &make_box(b"elst", &elst)));
    }
    trak_payload.extend_from_slice(&make_box(b"mdia", &mdia_payload));
    make_box(b"trak", &trak_payload)
}

#[test]
fn multi_trun_continuation_and_multi_traf_chaining() {
    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&build_minimal_trak(1, b"vide", b"mp4v", 1000, None, 0));
    moov_payload.extend_from_slice(&build_minimal_trak(2, b"soun", b"mp4s", 1000, None, 0));
    let moov = make_box(b"moov", &moov_payload);

    let mut mfhd = vec![0u8; 8];
    mfhd[4..8].copy_from_slice(&1u32.to_be_bytes());

    // traf 1 (track 1): no base_data_offset, no default_base_is_moof -> starts at moof_offset
    // trun 1: data_offset points to mdat payload; 1 sample of 4 bytes (0xAA)
    // trun 2: NO data_offset -> continues immediately after trun 1; 1 sample of 4 bytes (0xBB)
    let mut tfhd1 = vec![0u8; 12];
    tfhd1[3] = 0x08; // default_sample_duration_present
    tfhd1[4..8].copy_from_slice(&1u32.to_be_bytes());
    tfhd1[8..12].copy_from_slice(&10u32.to_be_bytes());

    let mut trun1_a = vec![0u8; 16];
    trun1_a[2] = 0x02;
    trun1_a[3] = 0x01; // data_offset + sample_size
    trun1_a[4..8].copy_from_slice(&1u32.to_be_bytes());
    trun1_a[12..16].copy_from_slice(&4u32.to_be_bytes());

    let mut trun1_b = vec![0u8; 12];
    trun1_b[2] = 0x02; // sample_size only, NO data_offset
    trun1_b[4..8].copy_from_slice(&1u32.to_be_bytes());
    trun1_b[8..12].copy_from_slice(&4u32.to_be_bytes());

    // traf 2 (track 2): no base_data_offset, no default_base_is_moof -> chains from traf 1 end!
    let mut tfhd2 = vec![0u8; 12];
    tfhd2[3] = 0x08;
    tfhd2[4..8].copy_from_slice(&2u32.to_be_bytes());
    tfhd2[8..12].copy_from_slice(&20u32.to_be_bytes());

    let mut trun2 = vec![0u8; 12];
    trun2[2] = 0x02; // sample_size only, NO data_offset
    trun2[4..8].copy_from_slice(&1u32.to_be_bytes());
    trun2[8..12].copy_from_slice(&4u32.to_be_bytes());

    // Compute moof size to fill in trun1_a.data_offset = moof_size + 8
    let make_moof = |data_offset: i32| {
        let mut t1a = trun1_a.clone();
        t1a[8..12].copy_from_slice(&data_offset.to_be_bytes());
        let mut traf1_p = make_box(b"tfhd", &tfhd1);
        traf1_p.extend_from_slice(&make_box(b"trun", &t1a));
        traf1_p.extend_from_slice(&make_box(b"trun", &trun1_b));
        let mut traf2_p = make_box(b"tfhd", &tfhd2);
        traf2_p.extend_from_slice(&make_box(b"trun", &trun2));
        let mut mp = make_box(b"mfhd", &mfhd);
        mp.extend_from_slice(&make_box(b"traf", &traf1_p));
        mp.extend_from_slice(&make_box(b"traf", &traf2_p));
        make_box(b"moof", &mp)
    };
    let moof_len = make_moof(0).len();
    let moof = make_moof((moof_len + 8) as i32);
    let mdat = make_box(
        b"mdat",
        &[
            0xAA, 0xAA, 0xAA, 0xAA, 0xBB, 0xBB, 0xBB, 0xBB, 0xCC, 0xCC, 0xCC, 0xCC,
        ],
    );

    let mut stream = Vec::new();
    stream.extend_from_slice(&moov);
    stream.extend_from_slice(&moof);
    stream.extend_from_slice(&mdat);

    let mut demuxer = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&stream),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    assert_eq!(demuxer.tracks()[0].codec.codec, CodecId::Unknown(*b"mp4v"));
    assert_eq!(demuxer.tracks()[1].codec.codec, CodecId::Unknown(*b"mp4s"));

    let p1 = demuxer.read_packet().unwrap().unwrap();
    let p2 = demuxer.read_packet().unwrap().unwrap();
    let p3 = demuxer.read_packet().unwrap().unwrap();
    assert!(demuxer.read_packet().unwrap().is_none());

    assert_eq!((p1.track_id, p1.data.as_slice()), (1, &[0xAA; 4][..]));
    assert_eq!((p2.track_id, p2.data.as_slice()), (1, &[0xBB; 4][..]));
    assert_eq!((p3.track_id, p3.data.as_slice()), (2, &[0xCC; 4][..]));
}

#[test]
fn non_empty_stbl_no_longer_emits_mp4_d12() {
    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&build_minimal_trak(1, b"vide", b"mp4v", 1000, None, 5));
    let moov = make_box(b"moov", &moov_payload);

    let mut demuxer = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&moov),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let diags = demuxer.take_diagnostics();
    assert!(!diags.iter().any(|d| d.rule == "MP4-D12"), "{diags:?}");
}

struct SeekableMemSource<'a> {
    data: &'a [u8],
}

impl<'a> SeekableMemSource<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }
}

impl ByteSource for SeekableMemSource<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if offset as usize >= self.data.len() {
            return Ok(0);
        }
        let avail = &self.data[offset as usize..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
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
fn backwards_base_data_offset_seekable_and_non_seekable() {
    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&build_minimal_trak(1, b"vide", b"mp4v", 1000, None, 0));
    let moov = make_box(b"moov", &moov_payload);

    let early_mdat = make_box(b"mdat", &[1, 2, 3, 4]);

    let mut mfhd = vec![0u8; 8];
    mfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
    let mut tfhd = vec![0u8; 16];
    tfhd[3] = 0x01; // base_data_offset_present
    tfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
    // Point backwards into early_mdat (offset = moov.len() + 8)
    tfhd[8..16].copy_from_slice(&((moov.len() + 8) as u64).to_be_bytes());

    let mut trun = vec![0u8; 12];
    trun[2] = 0x02;
    trun[4..8].copy_from_slice(&1u32.to_be_bytes());
    trun[8..12].copy_from_slice(&4u32.to_be_bytes());

    let mut traf_p = make_box(b"tfhd", &tfhd);
    traf_p.extend_from_slice(&make_box(b"trun", &trun));
    let mut moof_p = make_box(b"mfhd", &mfhd);
    moof_p.extend_from_slice(&make_box(b"traf", &traf_p));
    let moof = make_box(b"moof", &moof_p);

    let mut stream = Vec::new();
    stream.extend_from_slice(&moov);
    stream.extend_from_slice(&early_mdat);
    stream.extend_from_slice(&moof);

    // Non-seekable: emits MP4-D11 and never reads backwards.
    let mut non_seek = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&stream),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    assert!(non_seek.read_packet().unwrap().is_none());
    let diags = non_seek.take_diagnostics();
    assert!(diags.iter().any(|d| d.rule == "MP4-D11"), "{diags:?}");

    // Seekable: demuxes the packet via read_at with no diagnostics.
    let mut seek = FragmentedMp4Demuxer::open(
        SeekableMemSource::new(&stream),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let pkt = seek.read_packet().unwrap().unwrap();
    assert_eq!(pkt.data.as_slice(), &[1, 2, 3, 4]);
    assert!(seek.read_packet().unwrap().is_none());
    assert!(seek.take_diagnostics().is_empty());
}

#[test]
fn single_track_alternating_regions_preserves_decode_order() {
    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&build_minimal_trak(1, b"vide", b"avc1", 1000, None, 0));
    let moov = make_box(b"moov", &moov_payload);

    let mut mfhd = vec![0u8; 8];
    mfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
    let mut tfhd = vec![0u8; 12];
    tfhd[1] = 0x02; // default_base_is_moof
    tfhd[3] = 0x08; // default_sample_duration
    tfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
    tfhd[8..12].copy_from_slice(&10u32.to_be_bytes());

    // 4 truns alternating between region A (offset 0, 4) and region B (offset 100, 104) inside mdat
    let make_trun = |rel_off: i32| {
        let mut t = vec![0u8; 16];
        t[2] = 0x02; // sample_size
        t[3] = 0x01; // data_offset
        t[4..8].copy_from_slice(&1u32.to_be_bytes());
        t[8..12].copy_from_slice(&rel_off.to_be_bytes());
        t[12..16].copy_from_slice(&4u32.to_be_bytes());
        make_box(b"trun", &t)
    };
    let make_moof = |mdat_payload_rel: i32| {
        let mut traf_p = make_box(b"tfhd", &tfhd);
        traf_p.extend_from_slice(&make_trun(mdat_payload_rel));
        traf_p.extend_from_slice(&make_trun(mdat_payload_rel + 100));
        traf_p.extend_from_slice(&make_trun(mdat_payload_rel + 4));
        traf_p.extend_from_slice(&make_trun(mdat_payload_rel + 104));
        let mut moof_p = make_box(b"mfhd", &mfhd);
        moof_p.extend_from_slice(&make_box(b"traf", &traf_p));
        make_box(b"moof", &moof_p)
    };
    let moof_len = make_moof(0).len();
    let moof = make_moof((moof_len + 8) as i32);

    let mut mdat_payload = vec![0u8; 108];
    mdat_payload[0..4].copy_from_slice(b"AAA0");
    mdat_payload[4..8].copy_from_slice(b"AAA2");
    mdat_payload[100..104].copy_from_slice(b"BBB1");
    mdat_payload[104..108].copy_from_slice(b"BBB3");
    let mdat = make_box(b"mdat", &mdat_payload);

    let mut stream = Vec::new();
    stream.extend_from_slice(&moov);
    stream.extend_from_slice(&moof);
    stream.extend_from_slice(&mdat);

    let expected: [(&[u8], i64); 4] = [(b"AAA0", 0), (b"BBB1", 10), (b"AAA2", 20), (b"BBB3", 30)];

    // 1. Seekable mode
    let mut seek = FragmentedMp4Demuxer::open(
        SeekableMemSource::new(&stream),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    for (bytes, dts) in expected {
        let pkt = seek.read_packet().unwrap().unwrap();
        assert_eq!(pkt.dts, Some(dts));
        assert_eq!(pkt.data.as_slice(), bytes);
    }
    assert!(seek.read_packet().unwrap().is_none());
    assert!(seek.take_diagnostics().is_empty());

    // 2. Non-seekable mode (within max_reorder_buffer)
    let mut fwd = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&stream),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    for (bytes, dts) in expected {
        let pkt = fwd.read_packet().unwrap().unwrap();
        assert_eq!(pkt.dts, Some(dts));
        assert_eq!(pkt.data.as_slice(), bytes);
    }
    assert!(fwd.read_packet().unwrap().is_none());
    assert!(fwd.take_diagnostics().is_empty());

    // 3. Non-seekable mode with tiny max_reorder_buffer -> emits MP4-D14 and skips AAA2
    let limits = Limits {
        max_reorder_buffer: 8,
        ..Default::default()
    };
    let mut capped = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&stream),
        HeapAllocator,
        limits,
    )
    .unwrap();
    let mut got = Vec::new();
    while let Some(pkt) = capped.read_packet().unwrap() {
        got.push(pkt.data.into_vec());
    }
    assert_eq!(
        got,
        vec![b"AAA0".to_vec(), b"BBB1".to_vec(), b"BBB3".to_vec()]
    );
    let diags = capped.take_diagnostics();
    assert!(diags.iter().any(|d| d.rule == "MP4-D14"), "{diags:?}");
}

#[test]
fn trun_v1_negative_cto_matches_ffprobe() {
    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&100u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    // elst with media_time = 8
    moov_payload.extend_from_slice(&build_minimal_trak(1, b"vide", b"avc1", 100, Some(8), 0));
    let moov = make_box(b"moov", &moov_payload);

    let mut mfhd = vec![0u8; 8];
    mfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
    let mut tfhd = vec![0u8; 12];
    tfhd[1] = 0x02; // default_base_is_moof
    tfhd[3] = 0x08; // default_sample_duration
    tfhd[4..8].copy_from_slice(&1u32.to_be_bytes());
    tfhd[8..12].copy_from_slice(&4u32.to_be_bytes());

    // trun v1 with data_offset(0x01) + sample_size(0x200) + cto(0x800), 2 samples: cto=0 and cto=-8
    let make_moof = |data_offset: i32| {
        let mut trun = vec![0u8; 12 + 16];
        trun[0] = 1; // version 1
        trun[2] = 0x0A; // 0x0200 | 0x0800
        trun[3] = 0x01; // data_offset
        trun[4..8].copy_from_slice(&2u32.to_be_bytes());
        trun[8..12].copy_from_slice(&data_offset.to_be_bytes());
        // sample 0: size=2, cto=0
        trun[12..16].copy_from_slice(&2u32.to_be_bytes());
        trun[16..20].copy_from_slice(&0i32.to_be_bytes());
        // sample 1: size=2, cto=-8
        trun[20..24].copy_from_slice(&2u32.to_be_bytes());
        trun[24..28].copy_from_slice(&(-8i32).to_be_bytes());

        let mut traf_p = make_box(b"tfhd", &tfhd);
        traf_p.extend_from_slice(&make_box(b"trun", &trun));
        let mut moof_p = make_box(b"mfhd", &mfhd);
        moof_p.extend_from_slice(&make_box(b"traf", &traf_p));
        make_box(b"moof", &moof_p)
    };
    let moof_len = make_moof(0).len();
    let moof = make_moof((moof_len + 8) as i32);
    let mdat = make_box(b"mdat", &[1, 2, 3, 4]);

    let mut stream = Vec::new();
    stream.extend_from_slice(&moov);
    stream.extend_from_slice(&moof);
    stream.extend_from_slice(&mdat);

    let mut demuxer = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&stream),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let p0 = demuxer.read_packet().unwrap().unwrap();
    let p1 = demuxer.read_packet().unwrap().unwrap();
    assert_eq!((p0.dts, p0.pts), (Some(-8), Some(0)));
    assert_eq!((p1.dts, p1.pts), (Some(-4), Some(-4)));
}

/// Counting seekable `ByteSource` for verifying `open()` and `seek()` request counts.
struct CountingSeekableSource<'a> {
    data: &'a [u8],
    report_size: bool,
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl<'a> CountingSeekableSource<'a> {
    fn new(
        data: &'a [u8],
        report_size: bool,
    ) -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Self {
                data,
                report_size,
                reads: reads.clone(),
            },
            reads,
        )
    }
}

impl ByteSource for CountingSeekableSource<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if offset as usize >= self.data.len() {
            return Ok(0);
        }
        let avail = &self.data[offset as usize..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        self.report_size.then_some(self.data.len() as u64)
    }

    fn seekable(&self) -> bool {
        true
    }
}

#[test]
fn parse_stz2_4_8_16_and_co64() {
    use huitzil_container::isobmff::stbl::{parse_co64, parse_stz2};

    // stz2 field_size=4, 3 samples: 5, 10, 3 -> bytes [0x5A, 0x30]
    let mut p4 = vec![0u8; 12 + 2];
    p4[7] = 4;
    p4[8..12].copy_from_slice(&3u32.to_be_bytes());
    p4[12] = 0x5A;
    p4[13] = 0x30;
    let s4 = parse_stz2(&p4).unwrap();
    assert_eq!(s4.len(), 3);
    assert_eq!(s4.get(0), Some(5));
    assert_eq!(s4.get(1), Some(10));
    assert_eq!(s4.get(2), Some(3));
    assert_eq!(s4.get(3), None);

    // stz2 field_size=8, 2 samples: 100, 250
    let mut p8 = vec![0u8; 12 + 2];
    p8[7] = 8;
    p8[8..12].copy_from_slice(&2u32.to_be_bytes());
    p8[12] = 100;
    p8[13] = 250;
    let s8 = parse_stz2(&p8).unwrap();
    assert_eq!(s8.get(0), Some(100));
    assert_eq!(s8.get(1), Some(250));

    // stz2 field_size=16, 2 samples: 1000, 65000
    let mut p16 = vec![0u8; 12 + 4];
    p16[7] = 16;
    p16[8..12].copy_from_slice(&2u32.to_be_bytes());
    p16[12..14].copy_from_slice(&1000u16.to_be_bytes());
    p16[14..16].copy_from_slice(&65000u16.to_be_bytes());
    let s16 = parse_stz2(&p16).unwrap();
    assert_eq!(s16.get(0), Some(1000));
    assert_eq!(s16.get(1), Some(65000));

    // co64
    let mut co64 = vec![0u8; 8 + 16];
    co64[4..8].copy_from_slice(&2u32.to_be_bytes());
    co64[8..16].copy_from_slice(&0x1_0000_0100u64.to_be_bytes());
    co64[16..24].copy_from_slice(&0x2_0000_0200u64.to_be_bytes());
    let chunks = parse_co64(&co64).unwrap();
    assert_eq!(chunks.get(0), Some(0x1_0000_0100));
    assert_eq!(chunks.get(1), Some(0x2_0000_0200));
}

#[test]
fn parse_sidx_and_mfra_tfra_mfro() {
    use huitzil_container::isobmff::boxes::{parse_mfra, parse_mfro_tail, parse_sidx};

    // sidx v0 with 2 references
    let mut sidx = vec![0u8; 24 + 24];
    sidx[4..8].copy_from_slice(&1u32.to_be_bytes()); // ref_id
    sidx[8..12].copy_from_slice(&1000u32.to_be_bytes()); // timescale
    sidx[12..16].copy_from_slice(&0u32.to_be_bytes()); // ept
    sidx[16..20].copy_from_slice(&16u32.to_be_bytes()); // first_offset
    sidx[22..24].copy_from_slice(&2u16.to_be_bytes()); // ref_count
    // ref 0: size=500, dur=1000, sap=1
    sidx[24..28].copy_from_slice(&500u32.to_be_bytes());
    sidx[28..32].copy_from_slice(&1000u32.to_be_bytes());
    sidx[32..36].copy_from_slice(&0x8000_0000u32.to_be_bytes());
    // ref 1: size=600, dur=1000, sap=1
    sidx[36..40].copy_from_slice(&600u32.to_be_bytes());
    sidx[40..44].copy_from_slice(&1000u32.to_be_bytes());
    sidx[44..48].copy_from_slice(&0x8000_0000u32.to_be_bytes());

    let parsed = parse_sidx(&sidx, 1000).unwrap();
    assert_eq!(parsed.references.len(), 2);
    assert_eq!(parsed.references[0].offset, 1016);
    assert_eq!(parsed.references[0].start_time, 0);
    assert_eq!(parsed.references[1].offset, 1516);
    assert_eq!(parsed.references[1].start_time, 1000);

    // tfra v0 + mfro
    let mut tfra = vec![0u8; 16 + 11];
    tfra[4..8].copy_from_slice(&1u32.to_be_bytes()); // track_id
    tfra[8..12].copy_from_slice(&0u32.to_be_bytes()); // 1-byte lengths
    tfra[12..16].copy_from_slice(&1u32.to_be_bytes()); // 1 entry
    tfra[16..20].copy_from_slice(&2000u32.to_be_bytes()); // time
    tfra[20..24].copy_from_slice(&4096u32.to_be_bytes()); // moof_offset
    tfra[24] = 1;
    tfra[25] = 1;
    tfra[26] = 1;
    let mfra_payload = make_box(b"tfra", &tfra);
    let tfras = parse_mfra(&mfra_payload).unwrap();
    assert_eq!(tfras.len(), 1);
    assert_eq!(tfras[0].entries[0].time, 2000);
    assert_eq!(tfras[0].entries[0].moof_offset, 4096);

    let mut mfro = [0u8; 16];
    mfro[0..4].copy_from_slice(&16u32.to_be_bytes());
    mfro[4..8].copy_from_slice(b"mfro");
    mfro[12..16].copy_from_slice(&64u32.to_be_bytes());
    assert_eq!(parse_mfro_tail(&mfro), Some(64));
}

#[test]
fn open_request_counts_faststart_and_moovend() {
    use huitzil_container::isobmff::Mp4Demuxer;
    use std::sync::atomic::Ordering;

    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&build_minimal_trak(1, b"vide", b"avc1", 1000, None, 0));
    let small_moov = make_box(b"moov", &moov_payload);
    let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
    let big_mdat = make_box(b"mdat", &vec![0u8; 128 * 1024]);

    // 1. Small moov at start -> 1 read (<= 2)
    let mut fast_small = Vec::new();
    fast_small.extend_from_slice(&ftyp);
    fast_small.extend_from_slice(&small_moov);
    fast_small.extend_from_slice(&big_mdat);
    let (src, reads) = CountingSeekableSource::new(&fast_small, true);
    let _d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    assert!(
        reads.load(Ordering::Relaxed) <= 2,
        "reads={}",
        reads.load(Ordering::Relaxed)
    );

    // 2. Large moov (> 64 KiB) at start -> 2 reads (<= 2)
    let mut big_moov_payload = moov_payload.clone();
    big_moov_payload.extend_from_slice(&make_box(b"free", &vec![0u8; 80 * 1024]));
    let big_moov = make_box(b"moov", &big_moov_payload);
    let mut fast_big = Vec::new();
    fast_big.extend_from_slice(&ftyp);
    fast_big.extend_from_slice(&big_moov);
    let (src, reads) = CountingSeekableSource::new(&fast_big, true);
    let _d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    assert!(
        reads.load(Ordering::Relaxed) <= 2,
        "reads={}",
        reads.load(Ordering::Relaxed)
    );

    // 3. moov at end (known size) -> <= 3 reads (actually 2)
    let mut moov_end = Vec::new();
    moov_end.extend_from_slice(&ftyp);
    moov_end.extend_from_slice(&big_mdat);
    moov_end.extend_from_slice(&small_moov);
    let (src, reads) = CountingSeekableSource::new(&moov_end, true);
    let _d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    assert!(
        reads.load(Ordering::Relaxed) <= 3,
        "reads={}",
        reads.load(Ordering::Relaxed)
    );

    // 4. moov at end (unknown size) -> <= 3 reads
    let (src, reads) = CountingSeekableSource::new(&moov_end, false);
    let _d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    assert!(
        reads.load(Ordering::Relaxed) <= 3,
        "reads={}",
        reads.load(Ordering::Relaxed)
    );

    // 5. moov at end on non-seekable source -> clear open error
    let res = Mp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&moov_end),
        HeapAllocator,
        Limits::default(),
    );
    assert!(res.is_err());
}

#[test]
fn seek_on_non_seekable_returns_needs_reopen() {
    use huitzil_container::isobmff::{Mp4Demuxer, SeekOutcome};

    let data = include_bytes!("fixtures/tiny_h264_aac.mp4").to_vec();
    let mut d = Mp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&data),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let first = d.read_packet().unwrap().expect("first packet");
    assert_eq!(
        d.seek(5_000_000).unwrap(),
        SeekOutcome::NeedsReopen { time_us: 5_000_000 }
    );
    // State is unchanged: reading continues on the old stream.
    let second = d.read_packet().unwrap().expect("second packet");
    assert_ne!(second.pos, first.pos);
}

type HintLog = std::sync::Arc<std::sync::Mutex<Vec<huitzil_core::TransportHint>>>;
type ReadLog = std::sync::Arc<std::sync::Mutex<Vec<(u64, u64)>>>;

struct RecordingSource {
    data: Vec<u8>,
    seekable: bool,
    known_size: bool,
    pos: u64,
    reads_at_hint: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
    hints: HintLog,
    reads: ReadLog,
}

impl RecordingSource {
    fn new(data: Vec<u8>, seekable: bool, known_size: bool) -> (Self, HintLog, ReadLog) {
        let hints = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                data,
                seekable,
                known_size,
                pos: 0,
                reads_at_hint: Default::default(),
                hints: hints.clone(),
                reads: reads.clone(),
            },
            hints,
            reads,
        )
    }
}

impl ByteSource for RecordingSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable && offset < self.pos {
            panic!(
                "backwards read on non-seekable source: {offset} < {}",
                self.pos
            );
        }
        let off = offset as usize;
        if off >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - off);
        buf[..n].copy_from_slice(&self.data[off..off + n]);
        self.pos = offset + n as u64;
        self.reads.lock().unwrap().push((offset, n as u64));
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        self.known_size.then_some(self.data.len() as u64)
    }

    fn seekable(&self) -> bool {
        self.seekable
    }

    fn hint(&mut self, hint: huitzil_core::TransportHint) {
        self.reads_at_hint
            .lock()
            .unwrap()
            .push(self.reads.lock().unwrap().len());
        self.hints.lock().unwrap().push(hint);
    }
}

#[test]
fn hints_index_at_sidx_mfro_and_non_fragmented() {
    use huitzil_container::isobmff::Mp4Demuxer;
    use huitzil_core::TransportHint;

    // 1. Fragmented file with sidx after moov -> IndexAt for sidx (MP4-D24).
    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&build_minimal_trak(1, b"vide", b"avc1", 1000, None, 0));
    let mut trex = vec![0u8; 24];
    trex[4..8].copy_from_slice(&1u32.to_be_bytes());
    moov_payload.extend_from_slice(&make_box(b"mvex", &make_box(b"trex", &trex)));
    let moov = make_box(b"moov", &moov_payload);
    let mut sidx_payload = vec![0u8; 20];
    sidx_payload[8..12].copy_from_slice(&1000u32.to_be_bytes()); // timescale
    let sidx = make_box(b"sidx", &sidx_payload);
    let sidx_off = moov.len() as u64;
    let sidx_len = sidx.len() as u64;
    let mut with_sidx = moov.clone();
    with_sidx.extend_from_slice(&sidx);

    let (src, hints, _) = RecordingSource::new(with_sidx, true, true);
    let _d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    assert!(
        hints.lock().unwrap().contains(&TransportHint::IndexAt {
            offset: sidx_off,
            len: sidx_len,
        }),
        "expected IndexAt for sidx, got {:?}",
        hints.lock().unwrap()
    );

    // 2. Fragmented file on seekable source of known size without sidx -> IndexAt bounded tail.
    let fixture = include_bytes!("fixtures/tiny_h264_aac.mp4").to_vec();
    let sz = fixture.len() as u64;
    let (src, hints, _) = RecordingSource::new(fixture.clone(), true, true);
    let _d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    assert_eq!(
        *hints.lock().unwrap(),
        [TransportHint::IndexAt { offset: 0, len: sz }]
    );

    // 3. Fragmented file on non-seekable source -> Sequential immediately, no mfro IndexAt.
    let (src, hints, _) = RecordingSource::new(fixture, false, false);
    let _d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    let h = hints.lock().unwrap().clone();
    assert!(h.contains(&TransportHint::Sequential));
    assert!(!h.iter().any(|x| matches!(x, TransportHint::IndexAt { .. })));
}

#[test]
fn hints_seek_target_will_read_and_invariants() {
    use huitzil_container::isobmff::{Mp4Demuxer, SeekOutcome};
    use huitzil_core::{HintPriority, TransportHint};

    let fixture = include_bytes!("fixtures/tiny_h264_aac.mp4").to_vec();
    let sz = fixture.len() as u64;
    let (src, hints, _) = RecordingSource::new(fixture, true, true);
    let mut d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();

    // Read a few packets so first fragment WillRead(Now) fires.
    let _ = d.read_packet().unwrap();
    assert!(hints.lock().unwrap().iter().any(|h| matches!(
        h,
        TransportHint::WillRead {
            priority: HintPriority::Now,
            ..
        }
    )));

    hints.lock().unwrap().clear();
    let outcome = d.seek(0).unwrap();
    assert!(matches!(outcome, SeekOutcome::Done { .. }));
    let after_seek = hints.lock().unwrap().clone();
    assert!(
        after_seek
            .iter()
            .any(|h| matches!(h, TransportHint::SeekTarget { len, .. } if *len > 0)),
        "expected SeekTarget after seek, got {after_seek:?}"
    );
    assert!(
        after_seek.iter().any(|h| matches!(
            h,
            TransportHint::WillRead {
                priority: HintPriority::Now,
                len,
                ..
            } if *len > 0
        )),
        "expected WillRead(Now) after seek, got {after_seek:?}"
    );

    // Check invariants on all emitted hints: len > 0 and offset + len <= size.
    for h in &after_seek {
        match *h {
            TransportHint::WillRead { offset, len, .. }
            | TransportHint::Landing { offset, len }
            | TransportHint::Keep { offset, len }
            | TransportHint::IndexAt { offset, len }
            | TransportHint::SeekTarget { offset, len } => {
                assert!(len > 0);
                assert!(offset + len <= sz);
            }
            TransportHint::Sequential => {}
        }
    }
}

#[test]
fn resume_continues_and_starts_at_and_rejects_mismatch() {
    use huitzil_container::isobmff::{Error, Mp4Demuxer, Timeline};

    let fixture = include_bytes!("fixtures/tiny_h264_aac.mp4").to_vec();

    // 1. Resume with Timeline::StartsAt(300_000_000) shifts pts/dts by 300s in each track's time base.
    let mut d = Mp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&fixture),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let orig_tracks = d.tracks().to_vec();
    let first_orig = d.read_packet().unwrap().expect("first orig packet");

    d.resume(
        ForwardOnlyPanickingSource::new(&fixture),
        Timeline::StartsAt(300_000_000),
    )
    .unwrap();
    assert_eq!(d.tracks(), orig_tracks.as_slice());

    let first_resumed = d.read_packet().unwrap().expect("first resumed packet");
    let ts = orig_tracks
        .iter()
        .find(|t| t.id == first_resumed.track_id)
        .unwrap()
        .time_base
        .den;
    let expected_shift = 300i64 * i64::from(ts);
    assert_eq!(first_resumed.track_id, first_orig.track_id);
    assert_eq!(
        first_resumed.pts,
        first_orig.pts.map(|v| v + expected_shift)
    );
    assert_eq!(
        first_resumed.dts,
        first_orig.dts.map(|v| v + expected_shift)
    );

    // 2. Resume with Timeline::Continues keeps original timestamps.
    d.resume(
        ForwardOnlyPanickingSource::new(&fixture),
        Timeline::Continues,
    )
    .unwrap();
    let first_cont = d.read_packet().unwrap().expect("first cont packet");
    assert_eq!(first_cont.pts, first_orig.pts);
    assert_eq!(first_cont.dts, first_orig.dts);

    // 3. Mismatched stream returns NotContinuation and leaves demuxer state unchanged.
    let mut mvhd = vec![0u8; 16];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    let mut moov_payload = make_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&build_minimal_trak(99, b"vide", b"avc1", 1000, None, 0));
    let wrong_moov = make_box(b"moov", &moov_payload);

    let err = d.resume(
        ForwardOnlyPanickingSource::new(&wrong_moov),
        Timeline::Continues,
    );
    assert!(matches!(err, Err(Error::NotContinuation)));
    assert_eq!(d.tracks(), orig_tracks.as_slice());
    // Reading still continues on the previous stream.
    let next_after_err = d.read_packet().unwrap().expect("next after failed resume");
    assert_ne!(next_after_err.pos, first_cont.pos);
}

#[test]
fn stbl_robustness_rules_d16_to_d20() {
    use huitzil_container::isobmff::stbl::{
        SampleTable, finalize_sample_table, parse_ctts, parse_stsc, parse_stsz, parse_stts,
    };

    // MP4-D16: zero stts delta
    let mut diags = Vec::new();
    let mut stts = vec![0u8; 8 + 8];
    stts[4..8].copy_from_slice(&1u32.to_be_bytes());
    stts[8..12].copy_from_slice(&2u32.to_be_bytes());
    stts[12..16].copy_from_slice(&0u32.to_be_bytes()); // delta=0
    let _ = parse_stts(&stts, Some(1), &mut diags).unwrap();
    assert!(diags.iter().any(|d| d.rule == "MP4-D16"));

    // MP4-D18: non-increasing stsc first_chunk
    let mut diags = Vec::new();
    let mut stsc = vec![0u8; 8 + 24];
    stsc[4..8].copy_from_slice(&2u32.to_be_bytes());
    stsc[8..12].copy_from_slice(&2u32.to_be_bytes());
    stsc[12..16].copy_from_slice(&1u32.to_be_bytes());
    stsc[16..20].copy_from_slice(&1u32.to_be_bytes());
    stsc[20..24].copy_from_slice(&2u32.to_be_bytes()); // non-increasing
    stsc[24..28].copy_from_slice(&1u32.to_be_bytes());
    stsc[28..32].copy_from_slice(&1u32.to_be_bytes());
    let entries = parse_stsc(&stsc, Some(1), &mut diags).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(diags.iter().any(|d| d.rule == "MP4-D18"));

    // MP4-D17 & MP4-D19: ctts length mismatch & stsz/stts count mismatch
    let mut diags = Vec::new();
    let mut stsz = vec![0u8; 12];
    stsz[4..8].copy_from_slice(&10u32.to_be_bytes()); // constant size 10
    stsz[8..12].copy_from_slice(&5u32.to_be_bytes()); // 5 samples
    let mut ctts = vec![0u8; 8 + 8];
    ctts[4..8].copy_from_slice(&1u32.to_be_bytes());
    ctts[8..12].copy_from_slice(&1u32.to_be_bytes()); // only 1 sample
    ctts[12..16].copy_from_slice(&100u32.to_be_bytes());
    let tbl = SampleTable {
        stts: parse_stts(&stts, Some(1), &mut diags).unwrap(), // 2 samples
        sizes: parse_stsz(&stsz).unwrap(),                     // 5 samples
        ctts: Some(parse_ctts(&ctts).unwrap()),                // 1 sample
        ..Default::default()
    };
    let finalized = finalize_sample_table(tbl, Some(1), &mut diags);
    assert_eq!(finalized.sample_count, 2);
    assert!(diags.iter().any(|d| d.rule == "MP4-D19"));
    assert!(diags.iter().any(|d| d.rule == "MP4-D17"));
}

#[test]
fn faststart_seek_hints_only_the_landing_sample() {
    use huitzil_core::{HintPriority, TransportHint};
    // Move the first video sample across a block boundary. Adjust both
    // stco tables, its stsz entry and the mdat size, leaving leading audio in place.
    let mut data = include_bytes!("../../../test-media/open/avc.mp4").to_vec();
    let offset = 3_000_000u32;
    let len = 400_000u32;
    for (start, count) in [(958, 53), (2161, 54)] {
        for i in 0..count {
            let p = start + i * 4;
            let old = u32::from_be_bytes(data[p..p + 4].try_into().unwrap());
            let new = match old {
                2508 => 2508,
                2787 => offset,
                _ => offset + len + old - 5563,
            };
            data[p..p + 4].copy_from_slice(&new.to_be_bytes());
        }
    }
    data[730..734].copy_from_slice(&len.to_be_bytes());
    data.resize(5_000_000, 0);
    data[2500..2504].copy_from_slice(&4_997_500u32.to_be_bytes());
    // Replace the front moov with an equal-sized free box so the same
    // sample offsets work with a trailing moov too.
    let mut trailing = data.clone();
    trailing[36..40].copy_from_slice(b"free");
    trailing.extend_from_slice(&data[32..2492]);
    for (data, expected_reads) in [
        (data, vec![(0, 65536)]),
        (trailing, vec![(0, 65536), (5_000_000, 2460)]),
    ] {
        let (src, h, r) = RecordingSource::new(data, true, true);
        let mut d =
            huitzil_container::isobmff::Mp4Demuxer::open(src, HeapAllocator, Limits::default())
                .unwrap();
        assert_eq!(*r.lock().unwrap(), expected_reads);
        // Every read after the first was announced, and then the first sample.
        let announced: Vec<_> = expected_reads[1..]
            .iter()
            .chain(&[(2508, 279)])
            .map(|&(offset, len)| TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Now,
            })
            .collect();
        assert_eq!(*h.lock().unwrap(), announced);
        h.lock().unwrap().clear();
        r.lock().unwrap().clear();
        d.seek(1_000_000).unwrap();
        d.read_packet().unwrap();
        assert_eq!(*r.lock().unwrap(), [(3_000_000, 400_000)]);
        assert_eq!(
            *h.lock().unwrap(),
            [
                TransportHint::SeekTarget {
                    offset: 3_000_000,
                    len: 400_000
                },
                TransportHint::WillRead {
                    offset: 3_000_000,
                    len: 400_000,
                    priority: HintPriority::Now
                },
            ]
        );
    }
}

#[test]
fn mfra_seek_announces_tail_and_only_missing_prefix() {
    use huitzil_container::isobmff::Mp4Demuxer;
    use huitzil_core::{HintPriority, TransportHint};
    let now = |offset, len| TransportHint::WillRead {
        offset,
        len,
        priority: HintPriority::Now,
    };
    for size in [0u32, 1024, 200_000] {
        let mut bytes = include_bytes!("fixtures/tiny_h264_aac.mp4").to_vec();
        bytes.extend(make_box(b"free", &vec![0; 70000]));
        let start = bytes.len() as u64;
        if size > 0 {
            let mut body = make_box(b"free", &vec![0; size as usize - 32]);
            let mut footer = vec![0; 4];
            footer.extend(size.to_be_bytes());
            body.extend(make_box(b"mfro", &footer));
            bytes.extend(make_box(b"mfra", &body));
        }
        let tail = bytes.len() as u64 - 65536;
        let (src, hints, _) = RecordingSource::new(bytes, true, true);
        let mut d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
        assert!(hints.lock().unwrap().contains(&TransportHint::IndexAt {
            offset: tail,
            len: 65536
        }));
        hints.lock().unwrap().clear();
        d.seek(0).unwrap();
        let h = hints.lock().unwrap();
        assert_eq!(h.first(), Some(&now(tail, 65536)));
        if size > 65536 {
            assert!(h.contains(&now(start, tail - start)));
        }
        drop(h);
        assert!(d.read_packet().unwrap().is_some());
    }
}

mod recovery_tests;

fn indexed_fragments(keys: &[u32]) -> (Vec<u8>, Vec<u64>) {
    indexed_fragments_with_delay(keys, 0)
}

fn indexed_fragments_with_delay(keys: &[u32], delay: u32) -> (Vec<u8>, Vec<u64>) {
    let mut data = include_bytes!("../../huitzil-hls/tests/fixtures/fmp4_vod/init.mp4").to_vec();
    // Keep the empty edit (357 ticks) and cancel the added presentation delay.
    let elst = data.windows(4).position(|b| b == b"elst").unwrap();
    data[elst + 28..elst + 32].copy_from_slice(&delay.to_be_bytes());
    let words = |values: &[u32]| {
        values
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect::<Vec<_>>()
    };
    let mut index = words(&[0, 1, 0, 10]);
    let mut offsets = vec![];
    for i in 0..10 {
        offsets.push(data.len() as u64);
        index.extend(words(&[i * 15360, data.len() as u32]));
        index.extend([1, 1, 1]);
        let flags = if keys.contains(&i) { 0 } else { 1 << 16 };
        let mut traf = make_box(b"tfhd", &words(&[0x20038, 1, 15360, 1, flags]));
        traf.extend(make_box(b"tfdt", &words(&[0, i * 15360 + delay])));
        traf.extend(make_box(b"trun", &words(&[1, 1, 104])));
        let mut moof = make_box(b"mfhd", &words(&[0, i + 1]));
        moof.extend(make_box(b"traf", &traf));
        data.extend(make_box(b"moof", &moof));
        data.extend(make_box(b"mdat", &vec![i as u8; 131072]));
    }
    let mut body = make_box(b"tfra", &index);
    body.extend(make_box(b"mfro", &words(&[0, body.len() as u32 + 24])));
    data.extend(make_box(b"mfra", &body));
    (data, offsets)
}

#[test]
fn tfra_batches_walk_back() {
    use huitzil_container::isobmff::Mp4Demuxer;
    use huitzil_core::{HintPriority, TransportHint::*};
    let (data, o) = indexed_fragments(&[0, 3, 6, 9]);
    let (src, h, r) = RecordingSource::new(data, true, true);
    let counts = src.reads_at_hint.clone();
    let mut d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    let now = |i: usize| WillRead {
        offset: o[i],
        len: 160,
        priority: HintPriority::Now,
    };
    let target = |i: usize| SeekTarget {
        offset: o[i],
        len: 524288,
    };
    r.lock().unwrap().clear();
    d.seek(5_500_000).unwrap();
    let hints = h.lock().unwrap().clone();
    let start = hints.iter().position(|x| *x == target(5)).unwrap();
    assert_eq!(
        &hints[start..start + 5],
        &[
            target(5),
            SeekTarget {
                offset: o[4],
                len: 160
            },
            now(3),
            now(2),
            now(1)
        ]
    );
    let counts_before = counts.lock().unwrap().clone();
    assert_eq!(
        &counts_before[start + 1..start + 5],
        &[counts_before[start] + 3; 4]
    );
    let expected_reads: Vec<_> = [5, 4, 3]
        .into_iter()
        .flat_map(|i| [(o[i], 8), (o[i] + 8, 88), (o[i] + 96, 8)])
        .collect();
    assert!(r.lock().unwrap().ends_with(&expected_reads));
    d.seek(500_000).unwrap();
    counts.lock().unwrap().clear();
    h.lock().unwrap().clear();
    r.lock().unwrap().clear();
    d.seek(5_500_000).unwrap();
    assert_eq!(
        &h.lock().unwrap()[..3],
        &[
            SeekTarget {
                offset: o[3],
                len: 169
            },
            now(5),
            now(4)
        ]
    );
    assert_eq!(&counts.lock().unwrap()[..3], &[0; 3]);
    assert_eq!(*r.lock().unwrap(), expected_reads);
    h.lock().unwrap().clear();
    d.seek(3_500_000).unwrap();
    assert_eq!(h.lock().unwrap()[0], target(3));
    assert!(matches!(h.lock().unwrap()[1], SeekTarget { .. }));
}

#[test]
fn tfra_history_preserves_packets() {
    use huitzil_container::isobmff::{Mp4Demuxer, SeekOutcome};
    for keys in [[0, 3, 6, 9], [0, 3, 5, 9], [0, 1, 2, 9]] {
        let (bytes, _) = indexed_fragments(&keys);
        let open = || {
            Mp4Demuxer::open(
                RecordingSource::new(bytes.clone(), true, true).0,
                HeapAllocator,
                Limits::default(),
            )
            .unwrap()
        };
        let packets = |d: &mut Mp4Demuxer<RecordingSource, HeapAllocator>| {
            std::iter::from_fn(|| d.read_packet().unwrap())
                .map(|p| {
                    (
                        p.pts.unwrap(),
                        p.keyframe,
                        p.pos,
                        p.dts,
                        p.duration,
                        p.track_id,
                        p.data.as_slice().to_vec(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let mut warm = open();
        let all = packets(&mut warm);
        assert_eq!(all.len(), 10);
        for i in [8, 5, 3, 7, 1, 9, 0] {
            let target = i * 1_000_000 + 500_000;
            let start = all
                .iter()
                .rposition(|p| p.1 && p.0 <= i * 15360 + 7680)
                .unwrap();
            for d in [&mut open(), &mut warm] {
                assert_eq!(
                    d.seek(target).unwrap(),
                    SeekOutcome::Done {
                        landed_us: all[start].0 * 1_000_000 / 15360
                    }
                );
                assert_eq!(packets(d), all[start..]);
            }
        }
    }
}

#[test]
fn tfra_predicts_with_shifted_index() {
    use huitzil_container::isobmff::Mp4Demuxer;
    use huitzil_core::TransportHint;
    let (data, o) = indexed_fragments_with_delay(&[0, 3, 6, 9], 1024);
    let (src, h, _) = RecordingSource::new(data, true, true);
    let mut d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    d.seek(500_000).unwrap();
    for _ in 0..4 {
        d.read_packet().unwrap().unwrap();
    }
    h.lock().unwrap().clear();
    d.seek(5_500_000).unwrap();
    assert_eq!(
        h.lock().unwrap()[0],
        TransportHint::SeekTarget {
            offset: o[3],
            len: 169
        }
    );
}

#[test]
fn tfra_cold_batch_includes_known_keyframe_extent() {
    use huitzil_container::isobmff::Mp4Demuxer;
    use huitzil_core::{HintPriority, TransportHint::*};
    let (data, o) = indexed_fragments(&[0, 3, 6, 9]);
    let (src, h, _) = RecordingSource::new(data, true, true);
    let mut d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    d.seek(500_000).unwrap();
    h.lock().unwrap().clear();
    d.seek(5_500_000).unwrap();
    let now = |i: usize| WillRead {
        offset: o[i],
        len: 169,
        priority: HintPriority::Now,
    };
    assert_eq!(
        &h.lock().unwrap()[..5],
        &[
            SeekTarget {
                offset: o[5],
                len: 524288
            },
            SeekTarget {
                offset: o[4],
                len: 169
            },
            now(3),
            now(2),
            now(1)
        ]
    );
}

struct SparseMovie {
    prefix: Vec<u8>,
    len: u64,
}

impl ByteSource for SparseMovie {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let n = self.len.saturating_sub(offset).min(buf.len() as u64) as usize;
        buf[..n].fill(0);
        if let Some(bytes) = self.prefix.get(offset as usize..) {
            let take = bytes.len().min(n);
            buf[..take].copy_from_slice(&bytes[..take]);
        }
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.len)
    }
    fn seekable(&self) -> bool {
        true
    }
}

fn append_tables(trak: &mut Vec<u8>, entries: &[(&[u8; 4], &[u32])]) {
    let mut tables = Vec::new();
    for &(kind, words) in entries {
        tables.extend(make_box(
            kind,
            &words
                .iter()
                .flat_map(|w| w.to_be_bytes())
                .collect::<Vec<_>>(),
        ));
    }
    for kind in [b"trak", b"mdia", b"minf", b"stbl"] {
        let pos = trak.windows(4).position(|w| w == kind).unwrap() - 4;
        let size = (trak.len() - pos + tables.len()) as u32;
        trak[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
    }
    trak.extend(tables);
}

fn indexed_movie(sizes: &[u32], reordered: bool, payload: &[u8]) -> Vec<u8> {
    let count = sizes[2];
    let audio_first = sizes[1] == 3;
    let moov = |base: u32| {
        let mut video = build_minimal_trak(1, b"vide", b"mp4v", 1000, None, 0);
        append_tables(
            &mut video,
            &[
                (b"stts", &[0, 1, 2, 10000]),
                (b"stsc", &[0, 1, 1, 2, 1]),
                (b"stsz", &[0, 1, 2]),
                (b"stco", &[0, 1, base + if audio_first { 3 } else { 0 }]),
            ],
        );
        let mut audio = build_minimal_trak(2, b"soun", b"mp4s", 1000, None, 0);
        append_tables(
            &mut audio,
            &[
                (b"stts", &[0, 1, count, 1]),
                (b"stsc", &[0, 1, 1, count, 1]),
                (b"stsz", sizes),
                (b"stco", &[0, 1, base + if audio_first { 0 } else { 2 }]),
            ],
        );
        if reordered {
            // Only the first and last audio samples reach the seek floor.
            append_tables(&mut audio, &[(b"ctts", &[0, 2, 1, 10000, count - 1, 0])]);
        }
        video.extend(audio);
        make_box(b"moov", &video)
    };
    let mut movie = moov(moov(0).len() as u32 + 8);
    movie.extend(make_box(b"mdat", payload));
    movie
}

fn check_constant_skip(source: impl ByteSource) {
    let limits = Limits {
        max_packet_size: 2,
        ..Limits::default()
    };
    let mut d = FragmentedMp4Demuxer::open(source, HeapAllocator, limits).unwrap();
    for byte in [41, 42] {
        let packet = d.read_packet().unwrap().unwrap();
        assert_eq!(packet.track_id, 1);
        assert_eq!(packet.data.as_slice(), &[byte]);
    }
    assert!(d.read_packet().unwrap().is_none());
    assert_eq!(
        d.take_diagnostics()
            .iter()
            .filter(|d| d.rule == "MP4-D02")
            .count(),
        1
    );
}

#[test]
fn constant_oversize_seekable() {
    // Fail cheaply on a regression before exercising the large count.
    for count in [3, 1_000_000_000] {
        let movie = indexed_movie(&[0, 3, count], false, &[0, 0, 0, 41, 42]);
        check_constant_skip(CountingSeekableSource::new(&movie, true).0);
    }
}

#[test]
fn constant_oversize_forward_only() {
    for count in [3, 1_000_000_000] {
        let movie = indexed_movie(&[0, 3, count], false, &[0, 0, 0, 41, 42]);
        check_constant_skip(ForwardOnlyPanickingSource::new(&movie));
    }
}

#[test]
fn listed_oversize_skips_one_sample() {
    let movie = indexed_movie(&[0, 0, 3, 1, 3, 1], false, &[41, 42, 43, 0, 0, 0, 44]);
    let limits = Limits {
        max_packet_size: 2,
        ..Limits::default()
    };
    let mut d = FragmentedMp4Demuxer::open(
        CountingSeekableSource::new(&movie, true).0,
        HeapAllocator,
        limits,
    )
    .unwrap();
    let mut audio = Vec::new();
    while let Some(p) = d.read_packet().unwrap() {
        if p.track_id == 2 {
            audio.extend_from_slice(p.data.as_slice());
        }
    }
    assert_eq!(audio, [43, 44]);
    assert_eq!(
        d.take_diagnostics()
            .iter()
            .filter(|d| d.rule == "MP4-D02")
            .count(),
        1
    );
}

#[test]
fn abort_below_seek_floor() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct AbortAfter<'a>(CountingSeekableSource<'a>, Arc<AtomicUsize>);
    impl ByteSource for AbortAfter<'_> {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.0.read_at(offset, buf)
        }
        fn size(&self) -> Option<u64> {
            self.0.size()
        }
        fn seekable(&self) -> bool {
            true
        }
        fn aborted(&self) -> bool {
            self.1.fetch_sub(1, Ordering::Relaxed) == 1
        }
    }
    let movie = indexed_movie(&[0, 1, 10001], true, &[1; 10003]);
    let checks = Arc::new(AtomicUsize::new(usize::MAX));
    let source = AbortAfter(CountingSeekableSource::new(&movie, true).0, checks.clone());
    let mut d = FragmentedMp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();
    d.seek(10_000_000).unwrap();
    let first = d.read_packet().unwrap().unwrap();
    assert_eq!(first.track_id, 2);
    assert_eq!(first.pts, Some(10000));
    checks.store(100, Ordering::Relaxed);
    assert!(matches!(
        d.read_packet(),
        Err(huitzil_container::isobmff::Error::Io(IoError::Aborted))
    ));
    checks.store(usize::MAX, Ordering::Relaxed);
    let mut remaining = Vec::new();
    while let Some(p) = d.read_packet().unwrap() {
        remaining.push(p.pos);
    }
    remaining.sort_unstable();
    assert_eq!(remaining, [first.pos - 1, movie.len() as u64 - 1]);
}

#[test]
fn oversized_sparse_moov_reads_packet() {
    let mut trak = build_minimal_trak(1, b"vide", b"mp4v", 1000, None, 0);
    append_tables(
        &mut trak,
        &[
            (b"stts", &[0u32, 1, 1, 40][..]),
            (b"stsc", &[0, 1, 1, 1, 1]),
            (b"stsz", &[0, 1, 1]),
            (b"stco", &[0, 1, 8]),
        ],
    );
    let mut prefix = make_box(b"mdat", &[42]);
    let padding = 1u32 << 24;
    prefix.extend((padding + 8 + trak.len() as u32).to_be_bytes());
    prefix.extend(b"moov");
    prefix.extend(trak);
    prefix.extend(padding.to_be_bytes());
    prefix.extend(b"free");
    let len = prefix.len() as u64 + u64::from(padding) - 8;
    let mut demux = FragmentedMp4Demuxer::open(
        SparseMovie { prefix, len },
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    assert_eq!(demux.read_packet().unwrap().unwrap().data.as_slice(), &[42]);
}

#[test]
fn keyframe_hdr_stbl_after_seek() {
    let mut data = include_bytes!("fixtures/hdr.mp4").to_vec();
    // Hide the configuration arrays, leaving repeated headers in the first sample.
    let hvcc = data.windows(4).position(|b| b == b"hvcC").unwrap();
    data[hvcc + 4 + 22] = 0;
    let (src, reads) = CountingSeekableSource::new(&data, true);
    let mut d = FragmentedMp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
    let before = d.tracks()[0].codec.video.as_ref().unwrap();
    assert!(
        before.content_light.is_none()
            && before.mastering_display.is_none()
            && before.color.is_none()
    );
    d.seek(0).unwrap();
    let p = d.read_packet().unwrap().unwrap();
    assert!(p.keyframe);
    assert_eq!(p.data.as_slice(), &data[p.pos as usize..][..152]);
    let v = d.tracks()[0].codec.video.as_ref().unwrap();
    assert_eq!(v.content_light.unwrap().max_cll, 1000);
    assert_eq!(v.mastering_display.unwrap().primaries_xy[0], (13250, 34500));
    assert_eq!(v.color.unwrap().transfer, 16);
    assert_eq!(v.color.unwrap().full_range, Some(false));
}

#[test]
fn keyframe_hdr_fragment() {
    let (mut data, offsets) = indexed_fragments(&[0]);
    let first = offsets[0] as usize;
    let sample = [0, 0, 0, 8, 6, 144, 4, 3, 232, 1, 144, 128];
    let tfhd = first + data[first..].windows(4).position(|b| b == b"tfhd").unwrap();
    data[tfhd + 16..tfhd + 20].copy_from_slice(&(sample.len() as u32).to_be_bytes());
    data[first + 104..first + 104 + sample.len()].copy_from_slice(&sample);
    let mut d = FragmentedMp4Demuxer::open(
        ForwardOnlyPanickingSource::new(&data),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let p = d.read_packet().unwrap().unwrap();
    assert!(p.keyframe);
    assert_eq!(p.data.as_slice(), sample);
    assert_eq!(
        d.tracks()[0]
            .codec
            .video
            .as_ref()
            .unwrap()
            .content_light
            .unwrap()
            .max_fall,
        400
    );
}

#[test]
fn quicktime_lpcm() {
    let entry = |bits: u32, flags: u32, stride: u32| {
        let mut ext = 72u32.to_be_bytes().to_vec();
        ext.extend(96000f64.to_be_bytes());
        for word in [6, 0x7f000000, bits, flags, stride, 1] {
            ext.extend(word.to_be_bytes())
        }
        sound_entry(b"lpcm", 16, &ext, &[])
    };
    for (bits, flags) in [(8, 10), (16, 12), (24, 12), (32, 14), (32, 9), (64, 11)] {
        let cfg = entry(bits, flags, bits / 8 * 6);
        assert_eq!(
            cfg.codec,
            CodecId::Pcm {
                bits: bits as u8,
                float: flags & 1 != 0,
                big_endian: flags & 2 != 0
            }
        );
        let audio = cfg.audio.unwrap();
        assert_eq!((audio.sample_rate, audio.channels), (96000, 6));
    }
    assert_eq!(entry(8, 12, 6).codec, CodecId::PcmS8);
    for (bits, flags, stride) in [
        (16, 8, 12),
        (24, 4, 18),
        (24, 12, 24),
        (32, 41, 24),
        (16, 9, 12),
        (32, 13, 24),
    ] {
        assert_eq!(entry(bits, flags, stride).codec, CodecId::Unknown(*b"lpcm"));
    }
    assert_eq!(
        sound_entry(b"lpcm", 16, &[], &[]).codec,
        CodecId::Unknown(*b"lpcm")
    );
}
