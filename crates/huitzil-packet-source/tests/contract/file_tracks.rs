// SPDX-License-Identifier: MPL-2.0
use crate::{file_tracks::describe, types::UNSUPPORTED};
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
        assert_eq!(describe(t, 0, None, None, false).err(), Some(UNSUPPORTED))
    };
    let v = &tracks[0];
    for codec in [C::Av1, C::Vp9, C::Unknown(*b"encv")] {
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
    for rate in [0, 16000, 24000] {
        let mut t = a.clone();
        t.codec.audio.as_mut().unwrap().sample_rate = rate;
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
        let one = describe(&t, 0, None, None, true).unwrap();
        t.codec.extradata = mkv;
        let two = describe(&t, 0, None, None, false).unwrap();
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
    ] {
        t.codec.extradata = setup.to_vec();
        assert_eq!(
            describe(&t, 0, None, None, true)
                .unwrap()
                .fields
                .sample_rate,
            rate
        );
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
    let m = describe(&t, 0, None, None, false).unwrap();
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
