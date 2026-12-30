// SPDX-License-Identifier: MPL-2.0
use crate::{file::FileFormat, file_tracks::describe, types::UNSUPPORTED};
use huitzil_core::{ByteSource, CodecId as C, HeapAllocator, IoError, Limits, MasteringDisplay};

struct Bytes;
impl Bytes {
    const DATA: &'static [u8] =
        include_bytes!("../../../huitzil-container/tests/fixtures/mkv/mkv_h264_aac.mkv");
}
impl ByteSource for Bytes {
    fn read_at(&mut self, at: u64, b: &mut [u8]) -> Result<usize, IoError> {
        let bytes = Self::DATA.get(at as usize..).unwrap_or_default();
        let n = bytes.len().min(b.len());
        b[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(Self::DATA.len() as _)
    }
    fn seekable(&self) -> bool {
        true
    }
}
fn tracks() -> Vec<huitzil_core::Track> {
    huitzil_container::matroska::MkvDemuxer::open(Bytes, HeapAllocator, Limits::default())
        .unwrap()
        .tracks()
        .to_vec()
}
#[test]
fn refused_tracks() {
    let tracks = tracks();
    let check = |t: &huitzil_core::Track| {
        assert_eq!(
            describe(t, 0, None, None, FileFormat::Mkv).err(),
            Some(UNSUPPORTED)
        )
    };
    let v = &tracks[0];
    for codec in [C::Vp8, C::Theora, C::Unknown(*b"encv")] {
        let mut t = v.clone();
        t.codec.codec = codec;
        check(&t);
    }
    let mut t = v.clone();
    t.codec.extradata.clear();
    check(&t);
    let mut t = v.clone();
    t.codec.video.as_mut().unwrap().width = 0;
    check(&t);
    let a = &tracks[1];
    for codec in [C::Mp1, C::Unknown(*b"enca")] {
        let mut t = a.clone();
        t.codec.codec = codec;
        check(&t);
    }
    let mut t = a.clone();
    t.codec.extradata.clear();
    check(&t);
    let mut t = a.clone();
    t.codec.audio.as_mut().unwrap().channels = 0;
    check(&t);
    let mut t = a.clone();
    t.codec.audio.as_mut().unwrap().sample_rate = 0;
    check(&t);
    // Plain AAC-LC at 16 and 24 kHz, which may hold SBR without saying so
    for setup in [
        &[0x14, 0x10][..],
        &[0x13, 0x10],
        // Cut off before it says whether there is SBR, then a reserved rate, then an unread list of speakers
        &[0x13, 0x10, 0x56, 0xe5],
        &[0x13, 0x10, 0x56, 0xe5, 0xf0],
        &[0x13, 0x00, 0x56, 0xe5, 0x98],
    ] {
        let mut t = a.clone();
        t.codec.extradata = setup.to_vec();
        check(&t);
    }
}
#[test]
fn normalized_setup() {
    let mut t = tracks().remove(1);
    for (codec, mkv, mp4) in [
        (
            C::Opus,
            b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0".to_vec(),
            vec![0, 2, 1, 56, 0, 0, 187, 128, 0, 0, 0],
        ),
        (C::Flac, vec![1; 34], [vec![0; 8], vec![1; 34]].concat()),
    ] {
        t.codec.codec = codec;
        t.codec.extradata = mp4;
        let one = describe(&t, 0, None, None, FileFormat::Mp4).unwrap();
        t.codec.extradata = mkv;
        let two = describe(&t, 0, None, None, FileFormat::Mkv).unwrap();
        assert_eq!(one.extra, two.extra);
    }
}
// A sample entry has no room for 96 kHz, so files name another rate there.
#[test]
fn aac_rate_from_the_setup() {
    let mut t = tracks().remove(1);
    t.codec.audio.as_mut().unwrap().sample_rate = 48_000;
    for (setup, rate) in [
        (&[0x10, 0x10][..], 96_000),
        (&[0x11, 0x90], 48_000),
        // Index 15, then 24 bits
        (&[0x17, 0x80, 0xbb, 0x80, 0x10], 96_000),
        // An extension after AAC-LC at 24 kHz: SBR at 48 kHz, then without SBR
        (&[0x13, 0x10, 0x56, 0xe5, 0x98], 48_000),
        (&[0x13, 0x10, 0x56, 0xe5, 0], 24_000),
        // The same with 24 bits for the rate, with a delay in front, then with everything at its longest
        (&[0x13, 0x10, 0x56, 0xe5, 0xf8, 0x05, 0xdc, 0], 48_000),
        (&[0x13, 0x12, 0x26, 0x91, 0x5b, 0x96, 0x60], 48_000),
        (
            &[
                0x17, 0x80, 0x2e, 0xe0, 0x12, 0x26, 0x91, 0x5b, 0x97, 0xe0, 0x17, 0x70, 0,
            ],
            48_000,
        ),
    ] {
        t.codec.extradata = setup.to_vec();
        assert_eq!(
            describe(&t, 0, None, None, FileFormat::Mp4)
                .unwrap()
                .fields
                .sample_rate,
            rate
        );
    }
}
/// Files also claim a depth for lossy sound, and an app that believes it would throw precision away.
#[test]
fn depth_of_lossless_sound_only() {
    use huitzil_core::AudioProfile as P;
    let flac = |bits: u8| {
        let mut info = vec![0; 34];
        info[12] = (bits - 1) >> 4;
        info[13] = (bits - 1) << 4;
        info
    };
    let alac = |bits| [&[0, 0, 0, 36][..], b"alac", &[0; 9], &[bits], &[0; 18]].concat();
    let pcm = C::Pcm {
        bits: 24,
        float: false,
        big_endian: false,
    };
    let mut t = tracks().remove(1);
    for (codec, setup, profile, bits) in [
        (C::Flac, flac(16), None, 16),
        (C::Flac, flac(24), None, 24),
        (C::Alac, alac(20), None, 20),
        (C::TrueHd, vec![], None, 24),
        (C::Dts, vec![], Some(P::DtsHdMa), 24),
        (C::Dts, vec![], Some(P::DtsX), 24),
        (C::Dts, vec![], Some(P::DtsHdHra), 0),
        (C::Dts, vec![], None, 0),
        (pcm, vec![], None, 24),
        (C::Aac, vec![0x11, 0x90], None, 0),
        (C::Ac3, vec![], None, 0),
        (C::Eac3, vec![], None, 0),
        (C::Vorbis, vec![1], None, 0),
        (C::Mp3, vec![], None, 0),
    ] {
        t.codec.codec = codec;
        t.codec.extradata = setup;
        let audio = t.codec.audio.as_mut().unwrap();
        audio.sample_rate = 48_000;
        audio.bits_per_sample = Some(8);
        audio.profile = profile;
        let found = describe(&t, 0, None, None, FileFormat::Mkv).unwrap().fields;
        assert_eq!(found.bits_per_sample, bits, "{codec:?}");
        assert_eq!(found.valid & 4096 != 0, bits > 0, "{codec:?}");
    }
}
#[test]
fn rgb_order() {
    let mut t = tracks().remove(0);
    t.codec.video.as_mut().unwrap().mastering_display = Some(MasteringDisplay {
        primaries_xy: [(3, 4), (5, 6), (1, 2)],
        white_point_xy: (7, 8),
        min_luminance: 1,
        max_luminance: 100,
    });
    let m = describe(&t, 0, None, None, FileFormat::Mkv).unwrap();
    assert_eq!(m.fields.mastering_xy, [1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn failed_allocation() {
    use huitzil_core::Allocator;
    let failed = crate::memory::Aligned.alloc(usize::MAX).unwrap_err();
    assert_eq!(
        crate::file::error(huitzil_container::any::Error::Alloc(failed.to_string())),
        crate::types::NOMEM
    );
}
