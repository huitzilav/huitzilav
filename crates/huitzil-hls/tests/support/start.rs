// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_hls::{MediaPlaylist, OpenOptions};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Default, Clone)]
struct Fetch {
    hdr: Option<(Vec<u8>, Vec<u8>)>,
    total: Rc<std::cell::Cell<usize>>,
    events: Rc<RefCell<Vec<String>>>,
    shift: u64,
    replacement: Option<Vec<u8>>,
    failure: Option<(String, bool)>,
    growth: Option<Vec<u8>>,
}

struct Source {
    total: Rc<std::cell::Cell<usize>>,
    bytes: Vec<u8>,
    fail: Option<(usize, bool)>,
}

fn failure(interrupt: bool) -> IoError {
    if interrupt {
        IoError::Interrupted
    } else {
        IoError::Other("failed".into())
    }
}

impl ByteSource for Source {
    fn size(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if let Some((at, interrupt)) = self.fail
            && offset >= at as u64
        {
            return Err(failure(interrupt));
        }
        let rest = self.bytes.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.total.set(self.total.get() + n);
        Ok(n)
    }
}

impl SegmentFetcher for Fetch {
    type Source = Source;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Source, IoError> {
        let id = match req.kind {
            RequestKind::Init => "init".to_string(),
            RequestKind::Media { sequence } => sequence.to_string(),
        };
        self.events.borrow_mut().push(id.clone());
        let mut bytes = match &self.hdr {
            Some((init, media)) => {
                if id == "init" {
                    init.clone()
                } else {
                    media.clone()
                }
            }
            None => fs::read(req.uri)?,
        };
        if self.shift != 0 {
            bytes = shift_ts_pes_timestamps(&bytes, self.shift);
        }
        if id == "1"
            && let Some(data) = &self.replacement
        {
            bytes = data.clone();
        }
        let mut fail = None;
        if let Some((stage, interrupt)) = &self.failure {
            if *stage == id {
                return Err(failure(*interrupt));
            }
            if *stage == format!("read {id}") {
                fail = Some((0, *interrupt));
            }
            if stage == "scan" && id == "1" {
                fail = Some((bytes.len() / 2, *interrupt));
            }
        }
        Ok(Source {
            bytes,
            fail,
            total: self.total.clone(),
        })
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        if let RequestKind::Media { sequence } = req.kind {
            self.events.borrow_mut().push(format!("next {sequence}"));
        }
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        self.events.borrow_mut().push("reload".into());
        Ok(self.growth.take())
    }
}

fn playlist(name: &str) -> MediaPlaylist {
    let path = fixtures_dir().join(name).join("index.m3u8");
    let Playlist::Media(pl) = parse(&fs::read(&path).unwrap(), &address(&path)).unwrap() else {
        unreachable!()
    };
    pl
}
type Demux = HlsDemuxer<Fetch, HeapAllocator>;
fn open(fetch: &Fetch, pl: &MediaPlaylist, hint: Option<i64>) -> Result<Demux, Error> {
    open_tolerant(fetch, pl, hint, 0)
}
fn open_tolerant(
    fetch: &Fetch,
    pl: &MediaPlaylist,
    hint: Option<i64>,
    tolerance: u64,
) -> Result<Demux, Error> {
    let mut options = OpenOptions::default();
    options.start_time_us = hint;
    options.seek_tolerance_us = tolerance;
    HlsDemuxer::open_with(
        fetch.clone(),
        HeapAllocator,
        Limits::default(),
        pl.clone(),
        options,
    )
}

#[test]
fn direct_resume() {
    for name in ["ts_vod", "fmp4_vod"] {
        let pl = playlist(name);
        for hint in [
            2_000_000, 2_000_001, 3_999_999, 4_000_000, 4_000_001, 5_999_999,
        ] {
            let fetch = Fetch::default();
            let mut ordinary = open(&Fetch::default(), &pl, None).unwrap();
            let target = ordinary.start_us() + hint;
            let expected = ordinary.seek(target).unwrap();
            let mut d = open(&fetch, &pl, Some(hint)).unwrap();
            let before = fetch.events.borrow().clone();
            assert!(!before.iter().any(|s| s == "0"), "{name} {hint} {before:?}");
            let k = (hint / 2_000_000).to_string();
            assert_eq!(before.iter().filter(|s| **s == k).count(), 1);
            if name == "fmp4_vod" {
                assert_eq!(&before[..3], ["init".to_string(), format!("next {k}"), k]);
            }
            assert_eq!(d.start_us(), ordinary.start_us(), "{name} {hint}");
            assert_eq!(d.seek(target).unwrap(), expected);
            assert_eq!(*fetch.events.borrow(), before);
            assert!(
                read_all_packets(&mut d) == read_all_packets(&mut ordinary),
                "{name} {hint}"
            );
        }
    }
}

#[test]
fn clock_and_inexact_durations() {
    let mut pl = playlist("ts_vod");
    let base = open(&Fetch::default(), &pl, None).unwrap().start_us();
    let fetch = Fetch {
        shift: ((10_000_000 - base) * 90_000 / 1_000_000) as u64,
        ..Default::default()
    };
    let mut d = open(&fetch, &pl, Some(3_000_000)).unwrap();
    assert_eq!(d.start_us(), 10_000_000);
    assert_eq!(
        d.seek(13_000_000).unwrap(),
        SeekOutcome::Done {
            landed_us: 12_000_000
        }
    );
    pl.segments[0].duration_secs = 1.98;
    let mut d = open(&fetch, &pl, Some(3_000_000)).unwrap();
    for t in [3, 5, 0, 3] {
        assert_eq!(d.start_us(), 10_020_000);
        assert_eq!(
            d.seek(d.start_us() + t * 1_000_000).unwrap(),
            SeekOutcome::Done {
                landed_us: 10_000_000 + t / 2 * 2_000_000
            }
        );
        assert!(d.read_packet().unwrap().unwrap().keyframe);
    }
}

fn fallback(pl: &MediaPlaylist, hint: i64, data: Option<Vec<u8>>) {
    let normal = Fetch {
        replacement: data.clone(),
        ..Default::default()
    };
    let hinted = Fetch {
        replacement: data.clone(),
        ..Default::default()
    };
    let mut a = open(&normal, pl, None).unwrap();
    let mut b = open(&hinted, pl, Some(hint)).unwrap();
    let mut expected = normal.events.borrow().clone();
    if data.is_some() {
        expected.insert(0, "1".into());
    }
    assert_eq!(*hinted.events.borrow(), expected);
    assert_eq!(a.start_us(), b.start_us());
    assert_eq!(a.take_diagnostics(), b.take_diagnostics());
    assert!(a.read_packet().unwrap() == b.read_packet().unwrap());
}

#[test]
fn ordinary_open_when_ineligible() {
    let mut pl = playlist("fmp4_vod");
    for t in [-1, 6_000_000, i64::MAX] {
        fallback(&pl, t, None);
    }
    pl.segments[0].gap = true;
    fallback(&pl, 1_999_999, None);
    pl.segments[0].gap = false;
    pl.segments[1].discontinuity = true;
    fallback(&pl, 5_000_000, None);
    pl.segments[1].discontinuity = false;
    pl.segments[1].map = None;
    fallback(&pl, 5_000_000, None);
}

#[test]
fn failed_probe_is_discarded() {
    let pl = playlist("ts_vod");
    let bytes = fs::read(&pl.segments[1].uri).unwrap();
    for data in [
        vec![],
        vec![0; 564],
        bytes[..188].to_vec(),
        strip_ts_pes_timestamps(&bytes, Some(0x100)),
        strip_ts_pes_timestamps(&bytes, None),
    ] {
        fallback(&pl, 2_500_000, Some(data));
    }
}

#[test]
fn gap_and_start_precedence() {
    let mut pl = playlist("fmp4_vod");
    pl.start = Some(huitzil_hls::StartOffset {
        time_offset: 2.5,
        precise: false,
    });
    fallback(&pl, 0, None);
    fallback(&pl, 6_000_000, None);
    pl.segments[2].gap = true;
    let f = Fetch::default();
    let mut d = open(&f, &pl, Some(4_500_000)).unwrap();
    assert_eq!(*f.events.borrow(), ["init", "next 1", "1"]);
    let mut plain = open(&Fetch::default(), &pl, None).unwrap();
    plain.seek(plain.start_us() + 4_500_000).unwrap();
    assert!(read_all_packets(&mut d) == read_all_packets(&mut plain));
}

#[test]
fn growing_hint_uses_snapshot() {
    for name in ["ts_vod", "fmp4_vod"] {
        let mut pl = playlist(name);
        let growth = Some(fs::read(&pl.uri).unwrap());
        pl.segments.pop();
        pl.end_list = false;
        pl.playlist_type = Some(huitzil_hls::PlaylistType::Event);
        fallback(&pl, 4_000_000, None);
        for (hint, tol) in [
            (3_999_999, 0),
            (3_999_999, u64::MAX),
            (5_000_000, 0),
            (5_000_000, u64::MAX),
        ] {
            let f = Fetch {
                growth: growth.clone(),
                ..Default::default()
            };
            let mut d = open_tolerant(&f, &pl, Some(hint), tol).unwrap();
            assert_eq!(f.events.borrow().iter().any(|v| v == "0"), hint > 4_000_000);
            assert!(!f.events.borrow().iter().any(|v| v == "reload"));
            d.seek(d.start_us() + 5_000_000).unwrap();
            assert_eq!(d.segment_count(), 3);
            assert!(d.is_ended());
        }
    }
}

#[test]
fn reuse_until_read_or_other_seek() {
    let pl = playlist("fmp4_vod");
    let f = Fetch::default();
    let mut d = open(&f, &pl, Some(3_000_000)).unwrap();
    assert_eq!(*f.events.borrow(), ["init", "next 1", "1", "next 2"]);
    let target = d.start_us() + 3_000_000;
    for t in [target, target - 1_000_000, target] {
        assert_eq!(
            d.seek(t).unwrap(),
            SeekOutcome::Done {
                landed_us: target - 1_000_000
            }
        );
        assert_eq!(f.events.borrow().len(), 4);
    }
    let first = d.read_packet().unwrap();
    d.seek(target).unwrap();
    assert_eq!(f.events.borrow().len(), 6);
    assert!(d.read_packet().unwrap() == first);
    for other in [0, 5_000_000, 7_000_000] {
        let mut event = pl.clone();
        event.end_list = false;
        let mut d = open(&f, &event, Some(3_000_000)).unwrap();
        assert_eq!(d.seek(d.start_us() + other).is_err(), other == 7_000_000);
        let n = f.events.borrow().len();
        d.seek(target).unwrap();
        assert!(f.events.borrow().len() > n);
    }
}

#[test]
fn discontinuity_after_resume() {
    let mut pl = playlist("ts_vod");
    pl.segments[2].discontinuity = true;
    pl.segments[2].uri = pl.segments[0].uri.clone();
    let mut hinted = open(&Fetch::default(), &pl, Some(2_500_000)).unwrap();
    let mut plain = open(&Fetch::default(), &pl, None).unwrap();
    plain.seek(plain.start_us() + 2_500_000).unwrap();
    let id = hinted.tracks()[0].id;
    let packets = read_all_packets(&mut hinted);
    assert!(packets == read_all_packets(&mut plain));
    let pts: Vec<_> = packets
        .iter()
        .filter(|p| p.track_id == id)
        .map(|p| p.pts.unwrap())
        .collect();
    assert!(pts.len() > 40 && pts.windows(2).all(|w| w[1] > w[0]));
}

#[test]
fn fetch_errors_are_final() {
    for stage in ["init", "read init", "1", "read 1", "scan", "0", "read 0"] {
        for interrupt in [false, true] {
            let pl = playlist("fmp4_vod");
            let f = Fetch {
                failure: Some((stage.into(), interrupt)),
                ..Default::default()
            };
            let first = stage.ends_with('0');
            let hint = if first { 500_000 } else { 3_999_999 };
            let err = open(&f, &pl, Some(hint)).err();
            assert!(matches!(err, Some(Error::Io(_))), "{stage} {err:?}");
            assert_eq!(
                matches!(err, Some(Error::Io(IoError::Interrupted))),
                interrupt
            );
            assert_eq!(
                f.events.borrow().iter().filter(|s| *s == "0").count(),
                usize::from(first)
            );
            open(&Fetch::default(), &pl, Some(hint)).unwrap();
        }
    }
}

#[test]
fn resource_errors_are_final() {
    struct Fail;
    impl huitzil_core::Allocator for Fail {
        fn alloc(
            &mut self,
            requested: usize,
        ) -> Result<huitzil_core::PacketBuf, huitzil_core::AllocError> {
            Err(huitzil_core::AllocError::OutOfMemory { requested })
        }
    }
    let options = || {
        let mut o = OpenOptions::default();
        o.start_time_us = Some(3_000_000);
        o
    };
    let f = Fetch::default();
    let pl = playlist("fmp4_vod");
    let err =
        HlsDemuxer::open_with(f.clone(), Fail, Limits::default(), pl.clone(), options()).err();
    assert!(matches!(err, Some(Error::Alloc(_))), "{err:?}");
    let limits = Limits {
        max_box_size: 1,
        ..Default::default()
    };
    let err = HlsDemuxer::open_with(f.clone(), HeapAllocator, limits, pl, options()).err();
    assert!(matches!(err, Some(Error::LimitExceeded { .. })), "{err:?}");
    assert!(!f.events.borrow().iter().any(|s| s == "0"));
}

#[test]
fn malformed_fragment_falls_back() {
    let pl = playlist("fmp4_vod");
    let normal = Fetch::default();
    let mut a = open(&normal, &pl, None).unwrap();
    for bytes in [vec![], vec![0, 0, 0, 4, b'm', b'o', b'o', b'f']] {
        let f = Fetch {
            replacement: Some(bytes),
            ..Default::default()
        };
        let mut b = open(&f, &pl, Some(3_000_000)).unwrap();
        let mut expected = vec!["init".to_string(), "next 1".into(), "1".into()];
        expected.extend(normal.events.borrow().clone());
        assert_eq!(*f.events.borrow(), expected);
        assert_eq!(b.start_us(), a.start_us());
        assert_eq!(b.take_diagnostics(), a.take_diagnostics());
    }
}

#[test]
fn ts_probe_announces_successor_after_landing() {
    let pl = playlist("ts_vod");
    // Without an audio timestamp discovery runs to the segment boundary.
    let bytes = strip_ts_pes_timestamps(&fs::read(&pl.segments[1].uri).unwrap(), Some(0x101));
    let f = Fetch {
        replacement: Some(bytes),
        ..Default::default()
    };
    let mut d = open(&f, &pl, Some(2_000_000)).unwrap();
    d.seek(d.start_us() + 2_000_000).unwrap();
    assert_eq!(*f.events.borrow(), ["1", "next 2"]);
}

#[test]
fn interrupted_seek_invalidates_landing() {
    let f = Fetch {
        failure: Some(("0".into(), true)),
        ..Default::default()
    };
    let mut d = open(&f, &playlist("fmp4_vod"), Some(3_000_000)).unwrap();
    assert!(matches!(
        d.seek(d.start_us()),
        Err(Error::Io(IoError::Interrupted))
    ));
    d.set_seek_tolerance_us(u64::MAX);
    d.seek(d.start_us() + 3_000_000).unwrap();
    assert_eq!(f.events.borrow().iter().filter(|s| *s == "1").count(), 2);
}

fn video_only_segment(uri: &str) -> Vec<u8> {
    fs::read(uri)
        .unwrap()
        .as_chunks::<188>()
        .0
        .iter()
        .filter(|p| (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) != 0x101)
        .flatten()
        .copied()
        .collect()
}

#[test]
fn resume_segment_without_audio_keeps_track_details() {
    let pl = playlist("ts_vod");
    let bytes = video_only_segment(&pl.segments[1].uri);
    let f = Fetch {
        replacement: Some(bytes),
        ..Default::default()
    };
    let plain = open(&f, &pl, None).unwrap();
    let hinted = open(&f, &pl, Some(3_000_000)).unwrap();
    assert_eq!(
        format!("{:#?}", hinted.tracks()),
        format!("{:#?}", plain.tracks())
    );
}

// HLS-D29. Put the two final keyframes in one listed segment.
fn joined_segments(name: &str) -> (Fetch, MediaPlaylist) {
    let mut pl = playlist(name);
    let mut bytes = fs::read(&pl.segments[1].uri).unwrap();
    if name == "ts_vod" {
        // Push the second keyframe past the TS read buffer with null packets.
        let mut null = [0xff; 188];
        null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        bytes.extend(null.repeat(1000));
    }
    bytes.extend(fs::read(pl.segments.pop().unwrap().uri).unwrap());
    pl.segments[1].duration_secs = 4.;
    let fetch = Fetch {
        replacement: Some(bytes),
        ..Default::default()
    };
    (fetch, pl)
}

fn from_second_keyframe(mut plain: Demux) -> Vec<Packet> {
    let mut sequential = read_all_packets(&mut plain);
    let video = plain.tracks()[0].id;
    let index = sequential
        .iter()
        .enumerate()
        .filter(|(_, p)| p.track_id == video && p.keyframe)
        .nth(1)
        .unwrap()
        .0;
    sequential.drain(..index);
    sequential.retain(|p| {
        let tb = plain
            .tracks()
            .iter()
            .find(|t| t.id == p.track_id)
            .unwrap()
            .time_base;
        p.track_id == video
            || p.pts.unwrap() * i64::from(tb.num) * 1_000_000 / i64::from(tb.den)
                >= plain.start_us() + 2_000_000
    });
    sequential
}

#[test]
fn tolerant_landing() {
    for name in ["ts_vod", "fmp4_vod"] {
        let (fetch, mut pl) = joined_segments(name);
        let hint = 5_500_000;
        pl.start = Some(huitzil_hls::StartOffset {
            time_offset: 5.5,
            precise: false,
        });
        let mut from_tag = open_tolerant(&fetch, &pl, None, u64::MAX).unwrap();
        pl.start = None;
        let sequential = from_second_keyframe(open(&fetch, &pl, None).unwrap());
        assert_same_output(read_all_packets(&mut from_tag), &sequential);
        for start in [None, Some(hint)] {
            let mut full = 0;
            for (tol, k) in [
                (0, 4_000_000),
                (1_500_000, 4_000_000),
                (3_499_999, 4_000_000),
                (3_500_000, 2_000_000),
                (u64::MAX, 2_000_000),
            ] {
                let mut reference = open(&fetch, &pl, None).unwrap();
                let base = reference.start_us();
                let expected = SeekOutcome::Done {
                    landed_us: base + k,
                };
                assert_eq!(reference.seek(base + k).unwrap(), expected);
                let packets = read_all_packets(&mut reference);
                if k == 2_000_000 {
                    assert_same_output(packets.clone(), &sequential);
                }
                fetch.total.set(0);
                let mut d = open_tolerant(&fetch, &pl, start, tol).unwrap();
                let before = fetch.events.borrow().len();
                assert_eq!(
                    d.seek(base + hint).unwrap(),
                    expected,
                    "{name} {start:?} {tol}"
                );
                if start.is_some() {
                    for offset in [k, (k + hint) / 2, hint] {
                        assert_eq!(d.seek(base + offset).unwrap(), expected);
                    }
                    assert_eq!(before, fetch.events.borrow().len());
                }
                if tol == 0 {
                    full = fetch.total.get();
                }
                if name == "ts_vod" && tol >= 3_500_000 {
                    assert!(fetch.total.get() < full);
                }
                assert!(
                    read_all_packets(&mut d) == packets,
                    "{name} {start:?} {tol}"
                );
                assert_eq!(d.seek(base + hint).unwrap(), expected);
                assert_eq!(d.seek(base + hint).unwrap(), expected);
            }
        }
    }
}

#[test]
fn tolerance_keeps_segment_selection() {
    for (name, offset) in [
        ("gap", 3_000_000),
        ("discontinuity", 3_000_000),
        ("ts_vod", 1_900_000),
    ] {
        let mut pl = playlist(name);
        if name == "ts_vod" {
            pl.segments[0].duration_secs = 1.8;
        }
        let mut plain = open(&Fetch::default(), &pl, None).unwrap();
        let target = plain.start_us() + offset;
        let mut d = open_tolerant(&Fetch::default(), &pl, None, u64::MAX).unwrap();
        assert_eq!(d.seek(target).unwrap(), plain.seek(target).unwrap());
        assert!(read_all_packets(&mut d) == read_all_packets(&mut plain));
    }
}

fn assert_same_output(mut actual: Vec<Packet>, sequential: &[Packet]) {
    assert_eq!(actual.len(), sequential.len());
    for (a, b) in actual.iter_mut().zip(sequential) {
        // The virtual byte stream starts at a different segment after a seek.
        a.pos = b.pos;
        assert!(a == b);
    }
}

#[test]
fn first_segment_resume() {
    for name in ["ts_vod", "fmp4_vod"] {
        let pl = playlist(name);
        for tol in [0, u64::MAX] {
            for hint in [0, 1, 500_000, 1_999_999] {
                let f = Fetch::default();
                let mut plain = open_tolerant(&Fetch::default(), &pl, None, tol).unwrap();
                let mut d = open_tolerant(&f, &pl, Some(hint), tol).unwrap();
                assert_eq!(d.start_us(), plain.start_us());
                let target = d.start_us() + hint;
                let before = f.events.borrow().clone();
                assert_eq!(d.seek(target).unwrap(), plain.seek(target).unwrap());
                assert_eq!(*f.events.borrow(), before, "{name} {hint} {tol}");
                assert_eq!(
                    before
                        .iter()
                        .filter(|s| s.starts_with("next ") && *s != "next 0")
                        .count(),
                    1
                );
                for event in ["0", "init"] {
                    let expected = usize::from(event != "init" || name == "fmp4_vod");
                    assert_eq!(before.iter().filter(|s| *s == event).count(), expected);
                }
                assert!(
                    read_all_packets(&mut d) == read_all_packets(&mut plain),
                    "{name} {hint} {tol}"
                );
            }
        }
    }
}

#[test]
fn zero_without_seek() {
    for name in ["ts_vod", "fmp4_vod"] {
        let pl = playlist(name);
        let mut plain = open(&Fetch::default(), &pl, None).unwrap();
        let mut d = open(&Fetch::default(), &pl, Some(0)).unwrap();
        assert!(
            read_all_packets(&mut d) == read_all_packets(&mut plain),
            "{name}"
        );
    }
}

/// HLS-D15. The open is at the start already, so a tag that names it changes nothing.
#[test]
fn tag_at_the_start_asks_for_nothing() {
    for name in ["ts_vod", "fmp4_vod"] {
        let plain = playlist(name);
        for time_offset in [0., -0., -600.] {
            let mut pl = playlist(name);
            pl.start = Some(huitzil_hls::StartOffset {
                time_offset,
                precise: true,
            });
            for hint in [None, Some(0), Some(-1)] {
                let (f, expected) = (Fetch::default(), Fetch::default());
                let mut d = open(&f, &pl, hint).unwrap();
                let mut r = open(&expected, &plain, hint).unwrap();
                if hint == Some(0) {
                    d.seek(d.start_us()).unwrap();
                    r.seek(r.start_us()).unwrap();
                }
                assert!(read_all_packets(&mut d) == read_all_packets(&mut r));
                assert_eq!(f.events, expected.events, "{name} {time_offset} {hint:?}");
                let first = f.events.borrow().iter().filter(|e| *e == "0").count();
                assert_eq!(first, 1);
            }
        }
    }
}

/// HLS-D28. The list counts from its first segment, whether or not that can be played. What the open
/// read serves a seek to the start, as a seek from somewhere else would.
#[test]
fn a_seek_to_the_start_asks_for_nothing() {
    for name in ["ts_vod", "fmp4_vod"] {
        let whole = playlist(name);
        let base = open(&Fetch::default(), &whole, None).unwrap().start_us();
        for first in ["plain", "of no length", "gap", "empty"] {
            let mut pl = whole.clone();
            let mut f = Fetch::default();
            let (start, landing) = match first {
                "of no length" => {
                    pl.segments[0].duration_secs = 0.;
                    (0, 0)
                }
                "gap" => {
                    pl.segments[0].gap = true;
                    (0, 2_000_000)
                }
                "empty" => {
                    pl.segments.remove(0);
                    pl.media_sequence = 1;
                    f.replacement = Some(vec![]);
                    (2_000_000, 4_000_000)
                }
                _ => (0, 0),
            };
            let fetch = || Fetch {
                events: Rc::default(),
                ..f.clone()
            };
            let mut cold = open(&fetch(), &pl, None).unwrap();
            while cold.read_packet().unwrap().is_some() {}
            let landed = cold.seek(cold.start_us()).unwrap();
            assert_eq!(
                landed,
                SeekOutcome::Done {
                    landed_us: base + landing
                }
            );
            let rest = read_all_packets(&mut cold);
            for hint in [None, Some(0)] {
                let what = format!("{name} {first} {hint:?}");
                let f = fetch();
                let mut d = open(&f, &pl, hint).unwrap();
                assert_eq!(d.start_us(), base + start, "{what}");
                let before = f.events.borrow().clone();
                assert_eq!(d.seek(d.start_us()).unwrap(), landed, "{what}");
                assert_eq!(*f.events.borrow(), before, "{what}");
                assert!(read_all_packets(&mut d) == rest, "{what}");
            }
        }
    }
}

/// The packets of one segment, one PID at a time from the last to the first, or without the times of its pictures.
fn rebuilt(uri: &str, how: &str) -> Vec<u8> {
    let pid = |p: &[u8; 188]| u16::from(p[1] & 0x1f) << 8 | u16::from(p[2]);
    let mut packets = fs::read(uri).unwrap().as_chunks::<188>().0.to_vec();
    match how {
        "sound first" => packets.sort_by_key(|p| pid(p) == 0x100),
        "sound only" => packets.retain(|p| pid(p) != 0x100),
        _ => {
            for p in packets.iter_mut().filter(|p| pid(p) == 0x100) {
                let pes = 4 + if p[3] & 0x20 != 0 {
                    1 + usize::from(p[4])
                } else {
                    0
                };
                if p[1] & 0x40 != 0 {
                    p[pes + 7] &= 0x3f;
                }
            }
        }
    }
    packets.into_flattened()
}

/// HLS-D28. A seek to the start right after the open does what it does later.
#[test]
fn a_seek_to_the_start_loses_no_sound() {
    let whole = playlist("ts_vod");
    let base = open(&Fetch::default(), &whole, None).unwrap().start_us();
    let mut pl = whole.clone();
    pl.segments.remove(0);
    pl.media_sequence = 1;
    for how in ["sound first", "sound only", "no times"] {
        let fetch = || Fetch {
            replacement: Some(rebuilt(&pl.segments[0].uri, how)),
            ..Default::default()
        };
        let mut cold = open(&fetch(), &pl, None).unwrap();
        assert_eq!(cold.start_us(), base + 2_000_000, "{how}");
        while cold.read_packet().unwrap().is_some() {}
        let landed = cold.seek(cold.start_us()).unwrap();
        let SeekOutcome::Done { landed_us } = landed else {
            panic!()
        };
        // The sound of this segment begins 20 ms after it.
        assert!(landed_us < cold.start_us() + 50_000, "{how}: {landed_us}");
        let rest = read_all_packets(&mut cold);
        for hint in [None, Some(0)] {
            let mut warm = open(&fetch(), &pl, hint).unwrap();
            assert_eq!(warm.seek(warm.start_us()).unwrap(), landed, "{how}");
            let packets = read_all_packets(&mut warm);
            assert_eq!(packets.len(), rest.len(), "{how} {hint:?}");
            assert!(packets == rest, "{how} {hint:?}");
        }
    }
}

#[test]
fn first_playable_after_gap() {
    for name in ["ts_vod", "fmp4_vod"] {
        let mut pl = playlist(name);
        let base = open(&Fetch::default(), &pl, None).unwrap().start_us();
        pl.segments[0].gap = true;
        fallback(&pl, 500_000, None);
        let f = Fetch::default();
        let mut d = open(&f, &pl, Some(3_000_000)).unwrap();
        assert_eq!(d.start_us(), base);
        let before = f.events.borrow().clone();
        assert_eq!(
            d.seek(base + 3_000_000).unwrap(),
            SeekOutcome::Done {
                landed_us: base + 2_000_000
            }
        );
        assert_eq!(*f.events.borrow(), before);
        assert_eq!(before.iter().filter(|s| *s == "1").count(), 1);
        assert!(!before.iter().any(|s| s == "0"));
    }
}

#[test]
fn one_listed_segment() {
    for name in ["ts_vod", "fmp4_vod"] {
        let mut pl = playlist(name);
        let growth = fs::read(&pl.uri).unwrap();
        pl.segments.truncate(1);
        for ended in [true, false] {
            pl.end_list = ended;
            if !ended {
                pl.playlist_type = Some(huitzil_hls::PlaylistType::Event);
            }
            let f = Fetch {
                growth: Some(growth.clone()),
                ..Default::default()
            };
            let mut d = open(&f, &pl, Some(500_000)).unwrap();
            let base = d.start_us();
            assert_eq!(
                d.seek(base + 500_000).unwrap(),
                SeekOutcome::Done { landed_us: base }
            );
            assert!(!f.events.borrow().iter().any(|s| s == "reload"));
            assert_eq!(f.events.borrow().iter().filter(|s| *s == "0").count(), 1);
            if ended {
                assert!(!read_all_packets(&mut d).is_empty());
            } else {
                d.seek(base + 3_000_000).unwrap();
                assert_eq!(d.segment_count(), 3);
            }
        }
    }
}

#[test]
fn first_segment_without_initial_keyframe() {
    let mut pl = playlist("fmp4_vod");
    pl.segments.remove(0);
    pl.media_sequence = 1;
    let mut bytes = fs::read(&pl.segments[0].uri).unwrap();
    // Mark the first video sample non-sync in the fixture's first trun.
    let flags = bytes.windows(4).position(|w| w == b"trun").unwrap() + 16;
    assert_eq!(&bytes[flags..flags + 4], &[2, 0, 0, 0]);
    bytes[flags..flags + 4].copy_from_slice(&[1, 1, 0, 0]);
    let fetch = || Fetch {
        replacement: Some(bytes.clone()),
        ..Default::default()
    };
    let mut plain = open(&fetch(), &pl, None).unwrap();
    let f = fetch();
    let mut zero = open(&f, &pl, Some(0)).unwrap();
    assert_eq!(f.events.borrow().iter().filter(|s| *s == "1").count(), 1);
    assert_eq!(plain.take_diagnostics(), zero.take_diagnostics());
    let packets = read_all_packets(&mut plain);
    assert!(!packets[0].keyframe);
    assert!(packets == read_all_packets(&mut zero));
    let f = fetch();
    let mut positive = open(&f, &pl, Some(500_000)).unwrap();
    plain.seek(plain.start_us() + 500_000).unwrap();
    assert_eq!(f.events.borrow().iter().filter(|s| *s == "1").count(), 1);
    assert!(read_all_packets(&mut positive) == read_all_packets(&mut plain));
}

#[test]
fn first_segment_missing_audio_falls_back() {
    let mut pl = playlist("ts_vod");
    pl.segments.remove(0);
    pl.media_sequence = 1;
    let video_only = video_only_segment(&pl.segments[0].uri);
    let fetch = || Fetch {
        replacement: Some(video_only.clone()),
        ..Default::default()
    };
    let mut plain = open(&fetch(), &pl, None).unwrap();
    let f = fetch();
    let mut hinted = open(&f, &pl, Some(500_000)).unwrap();
    assert_eq!(f.events.borrow().iter().filter(|s| *s == "1").count(), 2);
    assert_eq!(plain.start_us(), hinted.start_us());
    assert!(read_all_packets(&mut plain) == read_all_packets(&mut hinted));
    assert_eq!(plain.take_diagnostics(), hinted.take_diagnostics());
}

#[test]
fn discontinuity_after_first_segment() {
    for name in ["ts_vod", "fmp4_vod"] {
        let mut pl = playlist(name);
        pl.segments[1].discontinuity = true;
        let mut plain = open(&Fetch::default(), &pl, None).unwrap();
        let f = Fetch::default();
        let mut hinted = open(&f, &pl, Some(500_000)).unwrap();
        let target = plain.start_us() + 500_000;
        assert_eq!(plain.seek(target).unwrap(), hinted.seek(target).unwrap());
        assert_eq!(f.events.borrow().iter().filter(|s| *s == "0").count(), 1);
        assert!(read_all_packets(&mut hinted) == read_all_packets(&mut plain));
    }
}

#[test]
fn change_hint_tolerance() {
    for name in ["ts_vod", "fmp4_vod"] {
        let (fetch, pl) = joined_segments(name);
        let hint = 5_500_000;
        for (initial, next, k, reuse) in [
            (u64::MAX, 0, 4_000_000, false),
            (u64::MAX, 3_500_000, 2_000_000, false),
            (0, u64::MAX, 4_000_000, true),
            (1, 0, 4_000_000, true),
            (1_500_000, 0, 4_000_000, true),
            (3_500_000, 3_500_000, 2_000_000, true),
            (3_500_000, u64::MAX, 2_000_000, true),
        ] {
            let mut reference = open(&fetch, &pl, None).unwrap();
            let base = reference.start_us();
            let expected = reference.seek(base + k).unwrap();
            let packets = read_all_packets(&mut reference);
            let mut d = open_tolerant(&fetch, &pl, Some(hint), initial).unwrap();
            let before = fetch.events.borrow().len();
            d.set_seek_tolerance_us(next);
            assert_eq!(before, fetch.events.borrow().len());
            assert_eq!(
                d.seek(base + hint).unwrap(),
                expected,
                "{name} {initial} {next}"
            );
            assert_eq!(before == fetch.events.borrow().len(), reuse);
            assert!(read_all_packets(&mut d) == packets);
        }
    }
}

#[test]
fn change_tolerance_between_seeks() {
    for name in ["ts_vod", "fmp4_vod"] {
        let (fetch, pl) = joined_segments(name);
        let mut d = open(&fetch, &pl, None).unwrap();
        let base = d.start_us();
        for (tol, k) in [(0, 4_000_000), (u64::MAX, 2_000_000), (0, 4_000_000)] {
            d.set_seek_tolerance_us(tol);
            assert_eq!(
                d.seek(base + 5_500_000).unwrap(),
                SeekOutcome::Done {
                    landed_us: base + k
                }
            );
        }
        let mut hinted = open_tolerant(&fetch, &pl, Some(5_500_000), u64::MAX).unwrap();
        hinted.set_seek_tolerance_us(0);
        assert_same_output(
            read_all_packets(&mut hinted),
            &from_second_keyframe(open(&fetch, &pl, None).unwrap()),
        );
    }
}

#[test]
fn hdr_at_open() {
    // Three generated HEVC frames. Hide the prefix SEI array in the second
    // case, leaving exactly the same SEI in the first sync sample.
    let data = include_bytes!("hdr.mp4");
    let offset = |tag: &[u8]| data.windows(4).position(|w| w == tag).unwrap();
    let split = offset(b"moof") - 4;
    let manifest=b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MAP:URI=\"init\"\n#EXTINF:0.12,\nseg\n#EXT-X-ENDLIST\n";
    let Playlist::Media(pl) = parse(manifest, "index.m3u8").unwrap() else {
        panic!()
    };
    for hint in [None, Some(0)] {
        for in_config in [true, false] {
            let mut init = data[..split].to_vec();
            if !in_config {
                init[offset(b"hvcC") + 4 + 22] = 3;
            }
            let fetch = Fetch {
                hdr: Some((init, data[split..].to_vec())),
                ..Default::default()
            };
            let mut d = open(&fetch, &pl, hint).unwrap();
            assert_eq!(*fetch.events.borrow(), ["init", "next 1", "1"]);
            let v = d.tracks()[0].codec.video.as_ref().unwrap();
            assert_eq!(v.mastering_display.unwrap().max_luminance, 10_000_000);
            assert_eq!(v.content_light.unwrap().max_fall, 400);
            let packet = d.read_packet().unwrap().unwrap();
            assert!(packet.keyframe);
            assert!(data[offset(b"mdat") + 4..].starts_with(packet.data.as_slice()));
        }
    }
}

#[test]
fn audio_before_landing_keyframe() {
    let pl = playlist("ts_vod");
    let mut segment = fs::read(fixtures_dir().join("ts_vod/seg1.ts")).unwrap();
    // Move the first audio PES (units 41..50) ahead of the first video PES.
    segment[3 * 188..50 * 188].rotate_right(9 * 188);
    let fetch = Fetch {
        replacement: Some(segment),
        ..Fetch::default()
    };
    let mut ordinary = open(&fetch, &pl, None).unwrap();
    let audio = ordinary.tracks()[1].id;
    let sequential = read_all_packets(&mut ordinary);
    let hint = 3_000_000;
    let SeekOutcome::Done { landed_us } = ordinary.seek(ordinary.start_us() + hint).unwrap() else {
        panic!()
    };
    let expected = sequential
        .iter()
        .filter(|p| p.track_id == audio && p.pts.unwrap() * 1_000_000 / 90_000 >= landed_us)
        .map(|p| p.pts)
        .collect::<Vec<_>>();
    assert!(!expected.is_empty());
    for mut d in [ordinary, open(&fetch, &pl, Some(hint)).unwrap()] {
        let actual = read_all_packets(&mut d)
            .into_iter()
            .filter(|p| p.track_id == audio)
            .map(|p| p.pts)
            .collect::<Vec<_>>();
        assert_eq!(actual.first(), expected.first());
        assert_eq!(actual, expected);
    }
}
