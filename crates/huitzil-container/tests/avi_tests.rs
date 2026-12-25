// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
#![cfg(feature = "avi")]
use huitzil_container::avi::{AviDemuxer, SeekOutcome, Timeline};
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
const VISUAL: &[u8] = include_bytes!("../../../test-media/open/visual.avi");
const BFRAMES: &[u8] = include_bytes!("../../../test-media/open/bframes.avi");
const ODML: &[u8] = include_bytes!("../../../test-media/open/odml.avi");
fn open(d: &[u8], seek: bool) -> AviDemuxer<Input, HeapAllocator> {
    AviDemuxer::open(Input(d.to_vec(), seek, 0), HeapAllocator, Limits::default()).unwrap()
}
fn locate(d: &[u8], tag: &[u8]) -> usize {
    d.windows(tag.len()).position(|x| x == tag).unwrap()
}
#[test]
fn ffprobe_packets() {
    // ffprobe -show_packets -show_streams, in each stream's native ticks.
    for (d, v, a, counts, last, keys, land) in [
        (
            VISUAL,
            CodecId::Mpeg4Visual,
            CodecId::Mp3,
            [20, 57],
            [20, 56],
            &[0, 6, 11, 16][..],
            600000,
        ),
        (
            BFRAMES,
            CodecId::H264,
            CodecId::Ac3,
            [20, 42],
            [19, 41],
            &[0, 5, 10, 15],
            1000000,
        ),
        (
            ODML,
            CodecId::Mjpeg,
            CodecId::Pcm {
                bits: 16,
                float: false,
                big_endian: false,
            },
            [20, 63],
            [19, 63488],
            &[],
            1000000,
        ),
    ] {
        for seek in [true, false] {
            let mut m = open(d, seek);
            let t = m.tracks();
            assert_eq!(t.len(), 2);
            assert_eq!(t[0].codec.codec, v);
            assert_eq!(t[1].codec.codec, a);
            let video = t[0].codec.video.as_ref().unwrap();
            assert_eq!((video.width, video.height), (96, 64));
            assert_eq!(video.frame_rate, Some(Rational::new(10, 1)));
            let audio = t[1].codec.audio.unwrap();
            assert_eq!((audio.channels, audio.sample_rate), (1, 32000));
            let mut n = [0; 2];
            let mut end = [0; 2];
            while let Some(p) = m.read_packet().unwrap() {
                let i = p.track_id as usize;
                let ts = p.dts.unwrap();
                if n[i] == 0 {
                    assert_eq!(ts, 0)
                }
                assert_eq!(
                    p.keyframe,
                    i == 1 || v == CodecId::Mjpeg || keys.contains(&ts) && (seek || ts == 0)
                );
                assert_eq!(p.pts, (i == 1 || v == CodecId::Mjpeg).then_some(ts));
                n[i] += 1;
                end[i] = ts
            }
            assert_eq!(n, counts);
            assert_eq!(end, last);
            assert!(m.take_diagnostics().is_empty());
            if seek {
                assert_eq!(
                    m.seek(1000000).unwrap(),
                    SeekOutcome::Done { landed_us: land }
                );
                let mut first = [None; 2];
                while first.contains(&None) {
                    let p = m.read_packet().unwrap().unwrap();
                    let i = p.track_id as usize;
                    if first[i].is_none() {
                        assert!(p.keyframe);
                        first[i] = p.dts
                    }
                }
                assert_eq!(first[0], Some(land / 100000));
                assert_eq!(
                    first[1],
                    Some(match a {
                        CodecId::Mp3 => 16,
                        CodecId::Ac3 => 20,
                        _ => 31744,
                    })
                );
            } else {
                assert_eq!(
                    m.seek(123).unwrap(),
                    SeekOutcome::NeedsReopen { time_us: 123 }
                )
            }
        }
    }
}
#[test]
fn absolute_offsets() {
    let mut d = VISUAL.to_vec();
    let base = locate(&d, b"movi") as u32;
    let start = locate(&d, b"idx1") + 8;
    for row in d[start..].as_chunks_mut::<16>().0 {
        let n = u32::from_le_bytes(row[8..12].try_into().unwrap());
        row[8..12].copy_from_slice(&(base + n).to_le_bytes())
    }
    let mut m = open(&d, true);
    assert!(m.take_diagnostics().is_empty());
    assert_eq!(
        m.seek(1200000).unwrap(),
        SeekOutcome::Done { landed_us: 1100000 }
    )
}
#[test]
fn damaged_indexes_and_truncation() {
    for (bytes, tag, offset, land) in [
        (VISUAL, b"idx1", 16, 0),
        (ODML, b"ix00", 32, 1000000),
        (ODML, b"indx", 32, 1000000),
    ] {
        let mut d = bytes.to_vec();
        let k = locate(&d, tag) + offset;
        d[k..k + 4].fill(255);
        let mut m = open(&d, true);
        assert!(!m.take_diagnostics().is_empty());
        assert_eq!(
            m.seek(1050000).unwrap(),
            SeekOutcome::Done { landed_us: land }
        );
    }
    for seek in [true, false] {
        let mut m = open(&VISUAL[..30000], seek);
        let mut n = 0;
        while m.read_packet().unwrap().is_some() {
            n += 1
        }
        assert!((1..77).contains(&n));
        assert!(!m.take_diagnostics().is_empty())
    }
}
#[test]
fn scan_and_resume() {
    let mut d = ODML.to_vec();
    for _ in 0..2 {
        let k = locate(&d, b"indx");
        d[k..k + 4].copy_from_slice(b"JUNK")
    }
    let mut m = open(&d, true);
    assert!(!m.take_diagnostics().is_empty());
    assert_eq!(
        m.seek(1250000).unwrap(),
        SeekOutcome::Done { landed_us: 1200000 }
    );
    m.resume(Input(d, true, 0), Timeline::StartsAt(2000000))
        .unwrap();
    assert_eq!(m.read_packet().unwrap().unwrap().dts, Some(20))
}

#[test]
fn standard_index_delta_bit() {
    let mut d = ODML.to_vec();
    let k = locate(&d, b"ix00") + 32 + 10 * 8 + 7;
    d[k] |= 128;
    let mut m = open(&d, true);
    assert_eq!(
        m.seek(1050000).unwrap(),
        SeekOutcome::Done { landed_us: 900000 }
    );
    assert!(m.take_diagnostics().is_empty());
}

fn chunk(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut d = tag.to_vec();
    d.extend((body.len() as u32).to_le_bytes());
    d.extend(body);
    if body.len() % 2 == 1 {
        d.push(0)
    }
    d
}
fn list(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    chunk(b"LIST", &[kind.as_slice(), body].concat())
}

#[test]
fn audio_only_rec_and_avix() {
    let mut h = [0u8; 56];
    h[..4].copy_from_slice(b"auds");
    for (k, n) in [(20, 1u32), (24, 8000), (28, 8), (32, 16), (44, 1)] {
        h[k..k + 4].copy_from_slice(&n.to_le_bytes())
    }
    let fmt = [1, 0, 1, 0, 64, 31, 0, 0, 64, 31, 0, 0, 1, 0, 8, 0];
    let strl = list(
        b"strl",
        &[
            chunk(b"strh", &h),
            chunk(b"strf", &fmt),
            chunk(b"strn", b"Mono\0"),
        ]
        .concat(),
    );
    let hdrl = list(b"hdrl", &[chunk(b"avih", &[0; 56]), strl].concat());
    let group = list(
        b"rec ",
        &[
            chunk(b"JUNK", b"x"),
            chunk(b"????", b"odd"),
            chunk(b"00wb", &[1; 8]),
        ]
        .concat(),
    );
    let mut d = chunk(
        b"RIFF",
        &[b"AVI ".to_vec(), hdrl, list(b"movi", &group)].concat(),
    );
    d.extend(chunk(
        b"RIFF",
        &[b"AVIX".to_vec(), list(b"movi", &chunk(b"00wb", &[2; 8]))].concat(),
    ));
    for seek in [false, true] {
        let mut m = open(&d, seek);
        assert_eq!(m.tracks()[0].name.as_deref(), Some("Mono"));
        assert_eq!(m.read_packet().unwrap().unwrap().dts, Some(8));
        assert_eq!(m.read_packet().unwrap().unwrap().dts, Some(16));
        assert!(m.read_packet().unwrap().is_none());
        assert!(!m.take_diagnostics().is_empty());
        if seek {
            assert_eq!(m.seek(2500).unwrap(), SeekOutcome::Done { landed_us: 2000 });
            assert_eq!(m.read_packet().unwrap().unwrap().dts, Some(16))
        }
    }
}
