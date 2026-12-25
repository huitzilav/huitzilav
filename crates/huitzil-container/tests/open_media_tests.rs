// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
#![cfg(all(feature = "matroska", feature = "isobmff", feature = "mpegts"))]
use huitzil_container::{isobmff::Mp4Demuxer, matroska::MkvDemuxer, mpegts::TsDemuxer};
use huitzil_core::{
    ByteSource,
    CodecId::{self, *},
    HeapAllocator, IoError, Limits, Rational, Track,
    TrackKind::{self, *},
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};
struct Source(File);
impl ByteSource for Source {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.0.seek(SeekFrom::Start(offset))?;
        Ok(self.0.read(buf)?)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.metadata().unwrap().len())
    }
    fn seekable(&self) -> bool {
        true
    }
}

type Packets = Vec<i64>;

fn read(name: &str) -> (Vec<Track>, BTreeMap<u32, Packets>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-media/open")
        .join(name);
    let src = Source(File::open(&path).unwrap());
    macro_rules! drain {
        ($d:ident) => {{
            let tracks = $d.tracks().to_vec();
            let mut stats = BTreeMap::new();
            while let Some(p) = $d.read_packet().unwrap() {
                if !stats.contains_key(&p.track_id) {
                    let t = tracks.iter().find(|t| t.id == p.track_id).unwrap();
                    let expected = match t.codec.codec {
                        TrueHd => Some(huitzil_core::AudioProfile::TrueHd),
                        Eac3 => Some(huitzil_core::AudioProfile::Eac3),
                        _ => None,
                    };
                    if expected.is_some() {
                        assert_eq!(
                            huitzil_container::audio_profile(t.codec.codec, &p.data),
                            expected
                        );
                        let hint = if name.ends_with(".mkv") {
                            None
                        } else {
                            expected
                        };
                        assert_eq!(t.codec.audio.and_then(|a| a.profile), hint, "{name}");
                    }
                }
                if stats.is_empty() && matches!(name, "dts.mkv" | "dts.ts") {
                    assert_eq!(
                        huitzil_container::dts_profile(&p.data),
                        Some(huitzil_core::AudioProfile::DtsCore)
                    );
                }
                stats
                    .entry(p.track_id)
                    .or_insert_with(Packets::new)
                    .push(p.pts.expect("packet PTS"));
            }
            assert_eq!($d.take_diagnostics(), [], "{name}");
            (tracks, stats)
        }};
    }
    match path.extension().unwrap().to_str().unwrap() {
        "mkv" => {
            let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
            if name == "styled.mkv" {
                let [font] = d.attachments() else {
                    panic!("expected one font")
                };
                assert_eq!(font.name, "LiberationMono-Regular.ttf");
                assert_eq!(font.media_type, "font/ttf");
                assert_eq!(font.length, 319508);
            } else {
                assert!(d.attachments().is_empty());
            }
            drain!(d)
        }
        "mp4" => {
            let mut d = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
            drain!(d)
        }
        "ts" => {
            let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
            drain!(d)
        }
        _ => unreachable!(),
    }
}

const FILM: Rational = Rational::new(24000, 1001);
const PAL: Rational = Rational::new(25, 1);
// ffprobe -show_streams -show_packets, in stream order. PTS are native ticks.
// Kind, codec, channels, ticks per second, packet count, first and last PTS.
type Expected = (TrackKind, CodecId, u16, u32, usize, i64, i64);
fn check(name: &str, expected: &[Expected]) {
    let (tracks, mut stats) = read(name);
    assert_eq!(tracks.len(), expected.len());
    for (t, &(kind, codec, channels, scale, count, first, last)) in tracks.iter().zip(expected) {
        assert_eq!((t.kind, t.codec.codec), (kind, codec));
        assert_eq!(t.time_base, Rational::new(1, scale));
        let p = stats.remove(&t.id).unwrap();
        assert_eq!((p.len(), p[0], p[p.len() - 1]), (count, first, last));
        if kind == Video {
            use huitzil_core::FieldOrder::*;
            let expected = if name.contains("tff") {
                Some(TopFirst)
            } else {
                Some(Progressive)
            };
            assert_eq!(
                t.codec.video.as_ref().unwrap().field_order,
                expected,
                "{name}"
            );
            let rate = if name.contains("tff") { PAL } else { FILM };
            // Round each frame independently to the container time base.
            for (index, pts) in p.iter().enumerate() {
                let ticks = index as i64 * i64::from(scale) * i64::from(rate.den);
                let divisor = i64::from(rate.num);
                assert_eq!(
                    *pts - first,
                    (ticks + divisor / 2) / divisor,
                    "frame {index}"
                );
            }
        }
        if kind == Audio {
            let a = t.codec.audio.unwrap();
            assert_eq!((a.channels, a.sample_rate), (channels, 48000));
        }
        if kind == Video && name.ends_with(".mkv") {
            assert_eq!(
                t.codec.video.as_ref().unwrap().frame_rate,
                Some(if name.contains("tff") { PAL } else { FILM })
            );
        }
        // MP4's "und" denotes an unspecified language.
        let flags = match (name, codec) {
            ("languages.mkv", Aac) => (Some("eng"), true, false),
            ("languages.mkv", Ac3) => (Some("fra"), false, true),
            ("languages.mkv", Opus) => (Some("spa"), false, false),
            _ => (None, name.ends_with(".mp4"), false),
        };
        assert_eq!((t.language.as_deref(), t.default, t.forced), flags);
    }
    assert!(stats.is_empty());
}
const AVC: Expected = (Video, H264, 0, 1000, 53, 0, 2169);
const AAC: Expected = (Audio, Aac, 1, 1000, 105, -21, 2197);
#[test]
fn avc_mkv() {
    check("avc.mkv", &[AVC, AAC])
}
#[test]
fn avc_mp4() {
    check(
        "avc.mp4",
        &[
            (Video, H264, 0, 24000, 53, 0, 52052),
            (Audio, Aac, 1, 48000, 105, -1024, 105472),
        ],
    )
}
#[test]
fn avc_ts() {
    check(
        "avc.ts",
        &[
            (Video, H264, 0, 90000, 53, 127920, 323115),
            (Audio, Aac, 1, 90000, 105, 126000, 325680),
        ],
    )
}
#[test]
fn hevc_mkv() {
    check(
        "hevc.mkv",
        &[
            (Video, Hevc, 0, 1000, 53, 0, 2169),
            (Audio, Eac3, 1, 1000, 69, -5, 2171),
        ],
    )
}
#[test]
fn hevc_mp4() {
    check(
        "hevc.mp4",
        &[
            (Video, Hevc, 0, 24000, 53, 0, 52052),
            (Audio, Eac3, 1, 48000, 69, -256, 104192),
        ],
    )
}
#[test]
fn truehd_mkv() {
    check("truehd.mkv", &[(Audio, TrueHd, 6, 1000, 2640, 0, 2199)])
}
#[test]
fn truehd_ts() {
    check(
        "truehd.ts",
        &[(Audio, TrueHd, 6, 90000, 2640, 126000, 323925)],
    )
}
#[test]
fn dts_mkv() {
    check("dts.mkv", &[(Audio, Dts, 2, 1000, 207, 0, 2197)])
}
#[test]
fn dts_ts() {
    check("dts.ts", &[(Audio, Dts, 2, 90000, 207, 126000, 323760)])
}
#[test]
fn avc_tff_mkv() {
    check("avc-tff.mkv", &[(Video, H264, 0, 1000, 55, 0, 2160)])
}
#[test]
fn avc_tff_ts() {
    check("avc-tff.ts", &[(Video, H264, 0, 90000, 55, 126000, 320400)])
}
#[test]
fn mpeg2_tff_mkv() {
    check(
        "mpeg2-tff.mkv",
        &[(Video, Mpeg2Video, 0, 1000, 55, 0, 2160)],
    )
}
#[test]
fn mpeg2_tff_ts() {
    check(
        "mpeg2-tff.ts",
        &[(Video, Mpeg2Video, 0, 90000, 55, 129600, 324000)],
    )
}
#[test]
fn styled() {
    check("styled.mkv", &[AVC, (Subtitle, Ass, 0, 1000, 2, 100, 1000)])
}
#[test]
fn lines() {
    check(
        "lines.mkv",
        &[AVC, (Subtitle, SubRip, 0, 1000, 2, 100, 1000)],
    )
}
#[test]
fn languages() {
    check(
        "languages.mkv",
        &[
            AAC,
            (Audio, Ac3, 1, 1000, 69, -5, 2171),
            (Audio, Opus, 1, 1000, 111, -7, 2194),
        ],
    )
}

fn rate(name: &str, expected: Rational) {
    let (tracks, _) = read(name);
    assert_eq!(
        tracks[0].codec.video.as_ref().and_then(|v| v.frame_rate),
        Some(expected)
    );
}
#[test]
fn avc_mp4_rate() {
    rate("avc.mp4", FILM)
}
#[test]
fn hevc_mp4_rate() {
    rate("hevc.mp4", FILM)
}
#[test]
fn avc_ts_rate() {
    rate("avc.ts", FILM)
}
#[test]
fn avc_tff_ts_rate() {
    rate("avc-tff.ts", PAL)
}
#[test]
fn mpeg2_tff_ts_rate() {
    rate("mpeg2-tff.ts", PAL)
}

// Three generated black frames, 64x64 HEVC, 25 fps, repeated headers.
#[test]
fn hdr_at_open() {
    use std::{cell::Cell, rc::Rc};
    struct Count(Source, Rc<Cell<usize>>);
    impl ByteSource for Count {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.1.set(self.1.get() + 1);
            self.0.read_at(offset, buf)
        }
        fn seekable(&self) -> bool {
            true
        }
        fn size(&self) -> Option<u64> {
            self.0.size()
        }
    }
    let source = |ext| Source(File::open(format!("tests/fixtures/hdr.{ext}")).unwrap());
    let reads = Rc::new(Cell::new(0));
    let mp4 = Mp4Demuxer::open(
        Count(source("mp4"), reads.clone()),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    assert_eq!(reads.get(), 1);
    let mkv = MkvDemuxer::open(source("mkv"), HeapAllocator, Limits::default()).unwrap();
    let ts = TsDemuxer::open(source("ts"), HeapAllocator, Limits::default()).unwrap();
    for tracks in [mp4.tracks(), mkv.tracks(), ts.tracks()] {
        let v = tracks[0].codec.video.as_ref().unwrap();
        assert_eq!(v.frame_rate, Some(Rational::new(25, 1)));
        assert_eq!(v.sample_aspect_ratio, Some(Rational::new(1, 1)));
        assert_eq!(v.color.unwrap().transfer, 16);
        assert_eq!(
            v.mastering_display.unwrap().primaries_xy,
            [(13250, 34500), (7500, 3000), (34000, 16000)]
        );
        assert_eq!(v.content_light.unwrap().max_cll, 1000);
    }
}
