// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
#![cfg(any(feature = "flac", feature = "wav"))]
use huitzil_container::SeekOutcome;
#[cfg(feature = "flac")]
use huitzil_container::flac::FlacDemuxer;
use huitzil_core::*;
struct Input(Vec<u8>, bool, u64);
impl ByteSource for Input {
    fn read_at(&mut self, p: u64, b: &mut [u8]) -> Result<usize, IoError> {
        assert!(self.1 || p >= self.2);
        let d = self.0.get(p as usize..).unwrap_or_default();
        let n = b.len().min(d.len());
        b[..n].copy_from_slice(&d[..n]);
        self.2 = p + n as u64;
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        self.1
    }
}
macro_rules! fixture {
    ($demux:ident,$name:literal,$codec:expr,$ch:expr,$count:expr,$first:expr,$last:expr) => {{
        let bytes = include_bytes!(concat!("../../../test-media/open/", $name));
        let open =
            |d: Vec<u8>, s| $demux::open(Input(d, s, 0), HeapAllocator, Limits::default()).unwrap();
        let mut m = open(bytes.to_vec(), true);
        let t = &m.tracks()[0];
        assert_eq!(t.codec.codec, $codec);
        let a = t.codec.audio.as_ref().unwrap();
        assert_eq!((a.sample_rate, a.channels), (48000, $ch));
        let mut pts = vec![];
        while let Some(p) = m.read_packet().unwrap() {
            pts.push(p.pts.unwrap())
        }
        assert_eq!(
            (pts.len(), pts[0], *pts.last().unwrap()),
            ($count, $first, $last)
        );
        assert!(m.take_diagnostics().is_empty());
        assert!(matches!(
            m.seek(160000).unwrap(),
            SeekOutcome::Done {
                landed_us: 50000..=160000
            }
        ));
        assert!(m.read_packet().unwrap().unwrap().pts.unwrap() <= 7680);
        let mut f = open(bytes.to_vec(), false);
        assert!(matches!(
            f.seek(0).unwrap(),
            SeekOutcome::NeedsReopen { .. }
        ));
        while f.read_packet().unwrap().is_some() {}
        let mut d = open(bytes[..bytes.len() - 1].to_vec(), false);
        while d.read_packet().unwrap().is_some() {}
        assert!(!d.take_diagnostics().is_empty());
    }};
}
#[test]
#[cfg(feature = "flac")]
fn native() {
    fixture!(FlacDemuxer, "tone.flac", CodecId::Flac, 1, 15, 0, 14336);
    fixture!(FlacDemuxer, "table.flac", CodecId::Flac, 1, 15, 0, 14336);
}
#[cfg(feature = "ogg")]
#[test]
fn ogg() {
    use huitzil_container::ogg::OggDemuxer;
    fixture!(OggDemuxer, "tone.opus", CodecId::Opus, 1, 17, -312, 15048);
    fixture!(OggDemuxer, "vorbis.ogg", CodecId::Vorbis, 1, 17, 0, 15040);
    fixture!(OggDemuxer, "flac.oga", CodecId::Flac, 1, 15, 0, 14336);
}
#[cfg(feature = "ogg")]
#[test]
fn chains_and_crc() {
    use huitzil_container::ogg::OggDemuxer;
    let opus = include_bytes!("../../../test-media/open/tone.opus").as_slice();
    let other = include_bytes!("../../../test-media/open/vorbis.ogg").as_slice();
    let mut damaged = opus.to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    for (d, n, rule) in [
        (opus.repeat(2), 34, None),
        ([opus, other].concat(), 17, Some("OGG-D04")),
        (damaged, 0, Some("OGG-D01")),
    ] {
        let mut m = OggDemuxer::open(Input(d, true, 0), HeapAllocator, Limits::default()).unwrap();
        let mut count = 0;
        while m.read_packet().unwrap().is_some() {
            count += 1
        }
        assert_eq!(count, n);
        assert_eq!(m.take_diagnostics().first().map(|d| d.rule), rule);
    }
}
#[cfg(feature = "wav")]
#[test]
fn wave() {
    use huitzil_container::wav::WavDemuxer;
    let pcm = |bits, float| CodecId::Pcm {
        bits,
        float,
        big_endian: false,
    };
    fixture!(WavDemuxer, "pcm.wav", pcm(16, false), 1, 4, 0, 12288);
    fixture!(WavDemuxer, "pcm24.wav", pcm(24, false), 1, 4, 0, 12288);
    fixture!(WavDemuxer, "float.wav", pcm(32, true), 1, 4, 0, 12288);
    fixture!(WavDemuxer, "surround.wav", pcm(16, false), 6, 4, 0, 12288);
    fixture!(WavDemuxer, "rf64.wav", pcm(16, false), 1, 4, 0, 12288);
    fixture!(WavDemuxer, "dts.wav", CodecId::Dts, 2, 30, 0, 14848);
}
#[cfg(feature = "wav")]
#[test]
fn dts_pcm_carriers() {
    use huitzil_container::wav::WavDemuxer;
    let mut src = include_bytes!("../../../test-media/open/dts.wav").to_vec();
    let start = src.windows(4).position(|w| w == b"data").unwrap() + 8;
    // RAW-D02. Signal one bass channel on the stereo core before packing it.
    for frame in src[start..].as_chunks_mut::<1024>().0 {
        frame[10] = (frame[10] & !6) | 4;
    }
    for packed in [false, true] {
        for swap in [false, true] {
            let mut wav = src[..start].to_vec();
            wav[20..22].copy_from_slice(&1u16.to_le_bytes());
            for f in src[start..].as_chunks::<1024>().0 {
                let width = if packed { 14 } else { 16 };
                for i in (0..8192).step_by(width) {
                    let mut x = 0u16;
                    for bit in i..i + width {
                        x = x << 1
                            | u16::from(f.get(bit / 8).copied().unwrap_or(0) >> (7 - bit % 8) & 1)
                    }
                    if packed && x & 0x2000 != 0 {
                        x |= 0xc000
                    }
                    wav.extend(if swap {
                        x.to_le_bytes()
                    } else {
                        x.to_be_bytes()
                    });
                }
            }
            let n = wav.len();
            wav[4..8].copy_from_slice(&((n - 8) as u32).to_le_bytes());
            wav[start - 4..start].copy_from_slice(&((n - start) as u32).to_le_bytes());
            let mut m =
                WavDemuxer::open(Input(wav, false, 0), HeapAllocator, Limits::default()).unwrap();
            assert_eq!(m.tracks()[0].codec.codec, CodecId::Dts);
            assert_eq!(m.tracks()[0].codec.audio.as_ref().unwrap().channels, 3);
            for f in src[start..].as_chunks::<1024>().0 {
                assert_eq!(m.read_packet().unwrap().unwrap().data.as_slice(), f)
            }
        }
    }
}

#[cfg(feature = "wav")]
#[test]
fn wave_seek_after_truncation() {
    use huitzil_container::wav::WavDemuxer;
    let bytes = include_bytes!("../../../test-media/open/surround.wav");
    let input = Input(bytes[..4096].to_vec(), true, 0);
    let mut m = WavDemuxer::open(input, HeapAllocator, Limits::default()).unwrap();
    let mut samples = 0;
    while let Some(p) = m.read_packet().unwrap() {
        samples += p.duration;
    }
    assert!(samples > 0);
    assert_eq!(m.take_diagnostics()[0].rule, "WAV-D03");
    let outcome = m.seek(1_000_000).unwrap();
    assert!(m.read_packet().unwrap().is_none());
    assert_eq!(
        outcome,
        SeekOutcome::Done {
            landed_us: samples * 1_000_000 / 48_000
        }
    );
}
