// SPDX-License-Identifier: MPL-2.0
#![cfg(all(feature = "srt", feature = "webvtt"))]
use huitzil_container::{
    SeekOutcome,
    any::{AnyDemuxer, Error, OpenOptions},
    detect_format,
};
use huitzil_core::{
    ByteSource, CodecId, HeapAllocator, HintPriority, IoError, Limits, Packet, Rational, TrackKind,
    TransportHint,
};

struct Source<'a> {
    bytes: &'a [u8],
    next: usize,
    known: bool,
    hinted: bool,
}
impl<'a> Source<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            next: 0,
            known: true,
            hinted: false,
        }
    }
}
impl ByteSource for Source<'_> {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        assert_eq!(off, self.next as u64);
        assert_eq!(self.hinted, self.known);
        let n = buf.len().min(7).min(self.bytes.len() - self.next);
        buf[..n].copy_from_slice(&self.bytes[self.next..self.next + n]);
        self.next += n;
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        self.known.then_some(self.bytes.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn hint(&mut self, h: TransportHint) {
        assert_eq!(
            h,
            TransportHint::WillRead {
                offset: 0,
                len: self.bytes.len() as u64,
                priority: HintPriority::Now
            }
        );
        self.hinted = true;
    }
}
type Demux<'a> = AnyDemuxer<Source<'a>, HeapAllocator>;
fn open<'a>(format: &str, bytes: &'a [u8], page: Option<u32>) -> Result<Demux<'a>, Error> {
    let mut options = OpenOptions::default();
    options.text_code_page = page;
    AnyDemuxer::open_with(
        format,
        Source::new(bytes),
        HeapAllocator,
        Limits::default(),
        &options,
    )
}
fn packets(d: &mut Demux<'_>) -> Vec<Packet> {
    std::iter::from_fn(|| d.read_packet().unwrap()).collect()
}
const SRT: &[u8] = include_bytes!("fixtures/subtitles/cues.srt");
const VTT: &[u8] = include_bytes!("fixtures/subtitles/cues.vtt");
#[test]
fn tiny_detection() {
    assert_eq!(detect_format(SRT), Some("srt"));
    assert_eq!(detect_format(b"\r\n0:00:01.0-->0:00:02,12\nx"), Some("srt"));
    assert_eq!(detect_format(b"WEBVTT\tDemo"), Some("webvtt"));
    for bytes in [
        b"WEBVTTx".as_slice(),
        b"1\n00:00:60,000 --> 0:00:02,0",
        b"1\nhello",
        b"",
    ] {
        assert_eq!(detect_format(bytes), None)
    }
    #[cfg(feature = "rawaudio")]
    for (prefix, format) in [
        ("ID3", "rawaudio"),
        ("OggS", "ogg"),
        ("fLaC", "flac"),
        ("RIFF....WAVE", "wav"),
        ("RIFF....AVI ", "avi"),
        ("#EXTM3U", "hls"),
    ] {
        assert_eq!(
            detect_format(&[prefix.as_bytes(), SRT].concat()),
            Some(format)
        );
    }
}
#[test]
fn srt_packets() {
    let input = b"3\r12:00:00,1 --> 12:00:01.23 X1:2\r<i>A</i>\rB\r\
                  4\r 0:00:01.001  -->  0:00:02,2\rC\r\r\
                  0:00:01,001-->0:00:02,0\nD\n\n0:00:04,0-->0:00:05,0\n\n";
    let mut d = open("srt", input, None).unwrap();
    let t = &d.tracks()[0];
    assert_eq!(
        (t.kind, t.codec.codec, t.time_base, t.duration),
        (
            TrackKind::Subtitle,
            CodecId::SubRip,
            Rational::new(1, 1000),
            Some(43201230)
        )
    );
    assert!(t.codec.extradata.is_empty());
    let p = packets(&mut d);
    assert_eq!(
        p.iter().map(|p| p.data.as_slice()).collect::<Vec<_>>(),
        [b"C".as_slice(), b"D", b"<i>A</i>\nB"]
    );
    assert_eq!(
        (p[2].pts, p[2].duration, p[2].pos),
        (Some(43200100), 1130, 2)
    );
    assert!(
        p.iter()
            .all(|p| p.keyframe && p.dts == p.pts && p.track_id == 1)
    );
}
#[test]
fn recover_bad_cues() {
    let mut input = "bad\n".repeat(1100);
    input.push_str("1\n0:00:04,0-->0:00:02,0\nwrong\n\n2\n0:00:03,0-->0:00:05,0\nright");
    let mut d = open("srt", input.as_bytes(), None).unwrap();
    assert_eq!(packets(&mut d).len(), 1);
    let diag = d.take_diagnostics();
    assert_eq!(diag.len(), 1024);
    assert!(diag.iter().all(|e| e.rule == "SUB-D03"));
    assert!(d.take_diagnostics().is_empty());
    let mut d = open(
        "webvtt",
        b"WEBVTT\n\n00:00.1 --> 00:02.000\nwrong\n00:01.000-->00:02.000\nright",
        None,
    )
    .unwrap();
    assert_eq!(packets(&mut d)[0].data.as_slice(), b"right");
    assert_eq!(d.take_diagnostics()[0].rule, "SUB-D03");
}
#[test]
fn vtt_blocks() {
    let input = b"WEBVTT example\r\nheader\r\n\r\nNOTE skip\ntext\n\n\
                  STYLE\ncss\n\nREGION\nid:r\n\nid\n\
                  00:01.000 --> 00:02.100 align:end\n <b>A</b> \nB\n\
                  00:00:03.000-->00:04.000 line:1\nC\0\xff";
    let mut d = open("webvtt", input, None).unwrap();
    let t = &d.tracks()[0];
    assert_eq!(t.codec.codec, CodecId::WebVtt);
    assert_eq!(
        t.codec.extradata,
        b"WEBVTT example\nheader\n\nSTYLE\ncss\n\nREGION\nid:r"
    );
    let p = packets(&mut d);
    assert_eq!(p.len(), 2);
    assert_eq!(p[0].data.as_slice(), b" <b>A</b> \nB");
    assert_eq!(p[1].data.as_slice(), "C��".as_bytes());
    assert_eq!(p[0].side_data[0].data, b"align:end\nid\n");
    assert_eq!(p[1].side_data[0].data, b"line:1\n\n");
    assert!(d.take_diagnostics().is_empty());
}
#[test]
fn timestamp_map() {
    let mut d = open(
        "webvtt",
        b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:90000\n\n00:01.000 --> 00:02.000\nx",
        None,
    )
    .unwrap();
    assert_eq!(packets(&mut d)[0].pts, Some(1000));
    assert_eq!(d.take_diagnostics()[0].rule, "SUB-D05");
}
#[test]
fn legacy_pages() {
    for (page, bytes, expected, name) in [
        (None, b"\x80".as_slice(), "€", "windows-1252"),
        (Some(1252), b"\xe9", "é", "windows-1252"),
        (Some(1251), b"\xc0", "А", "windows-1251"),
        (Some(932), b"\x82\xa0", "あ", "Shift_JIS"),
        (Some(936), b"\xd6\xd0", "中", "GBK"),
        (Some(949), b"\xb0\xa1", "가", "EUC-KR"),
        (Some(950), b"\xa4\xa4", "中", "Big5"),
        (Some(65001), b"\xff", "�", "UTF-8"),
    ] {
        let data = [b"0:00:01,0-->0:00:02,0\n".as_slice(), bytes].concat();
        let mut d = open("srt", &data, page).unwrap();
        assert_eq!(packets(&mut d)[0].data.as_slice(), expected.as_bytes());
        assert!(d.take_diagnostics()[0].rule.ends_with(name));
    }
    assert!(matches!(
        open("srt", SRT, Some(42)),
        Err(Error::Unsupported(_))
    ));
}
#[test]
fn unicode_precedence() {
    for (format, body) in [
        ("srt", "1\r\n0:00:01,0-->0:00:02,0\r\n雪"),
        ("webvtt", "WEBVTT\r\n\r\n00:01.000-->00:02.000\r\n雪"),
    ] {
        for bytes in [
            body.as_bytes().to_vec(),
            format!("\u{feff}{body}").into_bytes(),
            format!("\u{feff}{body}")
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect(),
            format!("\u{feff}{body}")
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect(),
        ] {
            assert_eq!(detect_format(&bytes), Some(format));
            let mut d = open(format, &bytes, Some(1251)).unwrap();
            let p = packets(&mut d);
            assert_eq!(p[0].data.as_slice(), "雪".as_bytes());
            let prefix = if format == "srt" { 3 } else { 10 };
            let expected = match bytes[0] {
                0xff | 0xfe => 2 + 2 * prefix,
                0xef => 3 + prefix,
                _ => prefix,
            };
            assert_eq!(p[0].pos, expected);
            assert!(d.take_diagnostics().is_empty());
        }
    }
}
#[test]
fn seek_filter() {
    let mut d = open(
        "srt",
        b"0:00:01,0-->0:00:06,0\nA\n\n0:00:02,0-->0:00:03,0\nB\n\n0:00:08,0-->0:00:09,0\nC",
        None,
    )
    .unwrap();
    for (target, expected) in [
        (0, "ABC"),
        (1_000_000, "ABC"),
        (2_500_000, "ABC"),
        (2_999_999, "ABC"),
        (3_000_000, "AC"),
        (7_000_000, "C"),
        (9_000_001, ""),
        (-1, "ABC"),
    ] {
        assert_eq!(
            d.seek(target).unwrap(),
            SeekOutcome::Done { landed_us: target }
        );
        assert_eq!(
            packets(&mut d)
                .iter()
                .map(|p| p.data.as_slice()[0])
                .collect::<Vec<_>>(),
            expected.as_bytes()
        );
    }
}
#[test]
fn bounded_load() {
    for known in [true, false] {
        for (bytes, events, packet, ok) in [
            (SRT.len(), 2, 30, true),
            (SRT.len() - 1, 2, 30, false),
            (SRT.len(), 1, 30, false),
            (SRT.len(), 2, 29, false),
        ] {
            let limits = Limits {
                max_text_subtitle_bytes: bytes as u64,
                max_text_subtitle_events: events,
                max_packet_size: packet,
                ..Limits::default()
            };
            let result = AnyDemuxer::open(
                "srt",
                Source {
                    known,
                    ..Source::new(SRT)
                },
                HeapAllocator,
                limits,
            );
            if ok {
                assert_eq!(packets(&mut result.unwrap()).len(), 2)
            } else {
                assert!(matches!(result, Err(Error::Limit(_))))
            }
        }
    }
    assert_eq!(packets(&mut open("webvtt", VTT, None).unwrap()).len(), 2);
}

#[cfg(feature = "matroska")]
#[test]
fn matroska_equivalence() {
    struct Mkv(&'static [u8]);
    impl ByteSource for Mkv {
        fn size(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
        fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            let src = self.0.get(off as usize..).unwrap_or_default();
            let n = src.len().min(buf.len());
            buf[..n].copy_from_slice(&src[..n]);
            Ok(n)
        }
    }
    #[cfg(feature = "ass")]
    {
        let mut mkv = AnyDemuxer::open(
            "mkv",
            Mkv(include_bytes!("fixtures/subtitles/sample.mkv")),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap();
        let mut sidecar =
            open("ass", include_bytes!("fixtures/subtitles/sample.ass"), None).unwrap();
        assert_eq!(
            mkv.tracks()[0].codec.extradata,
            sidecar.tracks()[0].codec.extradata
        );
        assert_eq!(mkv.tracks()[0].time_base, sidecar.tracks()[0].time_base);
        for p in packets(&mut sidecar) {
            let q = mkv.read_packet().unwrap().unwrap();
            assert_eq!((p.data, p.pts, p.duration), (q.data, q.pts, q.duration));
        }
        assert!(mkv.read_packet().unwrap().is_none());
    }
    let mut mkv = AnyDemuxer::open(
        "mkv",
        Mkv(include_bytes!("fixtures/subtitles/cues.mkv")),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let mut sidecar = open("srt", SRT, None).unwrap();
    assert_eq!(mkv.tracks()[0].time_base, sidecar.tracks()[0].time_base);
    assert_eq!(mkv.tracks()[0].codec.codec, CodecId::SubRip);
    for p in packets(&mut sidecar) {
        let q = mkv.read_packet().unwrap().unwrap();
        assert_eq!((p.data, p.pts, p.duration), (q.data, q.pts, q.duration));
    }
    assert!(mkv.read_packet().unwrap().is_none());
}

#[cfg(feature = "ass")]
mod ass {
    use super::*;
    use huitzil_container::ass::{event_font_names, header_font_names};

    #[test]
    fn ass_detection() {
        let input = b"\xef\xbb\xbf\n ; comment\r\n[script INFO]\n";
        assert_eq!(detect_format(input), Some("ass"));
        assert_eq!(detect_format(b"[Script Info] extra"), None);
        let mut d = open(
            "ass",
            b"[Script Info]\n[Events]\nDialogue: 1,0:00:01.00,0:00:03.00,D,,0,0,0,,\xc0",
            Some(1251),
        )
        .unwrap();
        assert!(packets(&mut d)[0].data.as_slice().ends_with("А".as_bytes()));
    }
    #[test]
    fn ssa_layout() {
        let mut d=open("ass",b"[Script Info]\n[V4 Styles]\n[Events]\nDialogue: Marked=1,0:00:01.0,0:00:03.00,D,,0,0,0,,one\nFormat: Start,End,Name,Style,Marked,Text\nComment: ignored\nDialogue: 0:00:02.0,0:00:03.0,A,D,1,a,b",None).unwrap();
        assert_eq!(d.tracks()[0].codec.codec, CodecId::Ass);
        let p = packets(&mut d);
        assert_eq!(p[0].data.as_slice(), b"0,0,D,,0,0,0,,one");
        assert_eq!(p[1].data.as_slice(), b"1,0,D,A,,,,,a,b");
    }
    #[test]
    fn ass_timing() {
        let mut d=open("ass",b"[Script Info]\n[Events]\nFormat: Start,End,Text\nDialogue: 100:00:00.1,100:00:01.12,last\nDialogue: 0:00:01.0,0:00:00.0,bad\nDialogue: broken\nDialogue: 0:00:01.123,0:00:02.0,\nDialogue: 0:00:01.123,0:00:03.0,next",None).unwrap();
        assert_eq!(d.take_diagnostics().len(), 2);
        let p = packets(&mut d);
        assert_eq!(p[0].data.as_slice(), b"3,0,,,,,,,");
        assert_eq!((p[0].pts, p[0].duration), (Some(1123), 877));
        assert_eq!(p[2].pts, Some(360000100));
        d.seek(2_000_000).unwrap();
        assert_eq!(packets(&mut d), p[1..]);
    }
    #[test]
    fn ass_header() {
        let d=open("ass",b"[Script Info]\r\n[Events]\nFormat: Start,End,Text\nComment: x\n[Graphics]\nsecret\n[V4+ Styles]\nStyle: D,F",None).unwrap();
        assert_eq!(
            d.tracks()[0].codec.extradata,
            b"[Script Info]\n[V4+ Styles]\nStyle: D,F\n[Events]\nFormat: Start,End,Text\n"
        );
    }
    #[test]
    fn ass_fonts() {
        let input=b"[Script Info]\n[Fonts]\nfontname: bad\n~\nfontname: a.TTF\n[AB]\nfontname: b.otf\n!!\nfontname: short\n!\nfontname: c.ttc\n!!!\n[Events]\n";
        let mut d = open("ass", input, None).unwrap();
        assert_eq!(d.take_diagnostics().len(), 2);
        assert_eq!(d.attachments().len(), 3);
        assert_eq!(d.attachments()[0].media_type, "font/ttf");
        assert_eq!(d.tracks()[0].codec.extradata, b"[Script Info]\n[Events]\n");
        for (i, bytes) in [b"\xea\x08\x7c".as_slice(), &[0], &[0, 0]]
            .iter()
            .enumerate()
        {
            assert_eq!(d.attachments()[i].length, bytes.len() as u64);
            assert_eq!(d.read_attachment(i).unwrap().as_slice(), *bytes);
        }
        let mut d = AnyDemuxer::open(
            "ass",
            Source::new(input),
            HeapAllocator,
            Limits {
                max_mkv_attachment_size: 2,
                ..Limits::default()
            },
        )
        .unwrap();
        assert!(matches!(d.read_attachment(0), Err(Error::Limit(_))));
    }
    #[test]
    fn ass_names() {
        assert_eq!(header_font_names(b"[V4 Styles]\nFormat: Fontname, Name\nStyle: @ Demo,A\n[V4+ Styles]\nStyle: A,demo\nStyle: B,Second"),["Demo","Second"]);
        assert_eq!(
            event_font_names(br"0,0,D,,0,0,0,,\fnoutside{\fn @Demo\b1}a,{\fnDEMO\fn\fn New Name }"),
            ["Demo", "New Name"]
        );
    }
}
/// SUB-D27. In a file they count from the start of the film, in a packet from the start of the cue.
#[test]
fn word_times() {
    let mut d = open(
        "webvtt",
        b"WEBVTT\n\n01:00:01.000 --> 01:00:09.000\nA <01:00:02.500>b <c>\n<59:00.000>c</c> <2:00:01.000>d <x 01:00:03.000> <61:00.000> 1 < 01:00:04.000\n",
        None,
    )
    .unwrap();
    assert_eq!(
        str::from_utf8(packets(&mut d)[0].data.as_slice()).unwrap(),
        "A <00:01.500>b <c>\n<00:00.000>c</c> <01:00:00.000>d <x 01:00:03.000> <61:00.000> 1 < 01:00:04.000"
    );
}
