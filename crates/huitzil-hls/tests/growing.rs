// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits};
use huitzil_hls::{
    Error, HlsDemuxer, Playlist, RequestKind, SegmentFetcher, SegmentRequest, parse,
};
use std::{cell::RefCell, fs, rc::Rc};

struct Bytes(Vec<u8>);
impl ByteSource for Bytes {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let mut src = self.0.get(offset as usize..).unwrap_or_default();
        Ok(std::io::Read::read(&mut src, buf)?)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct State {
    next: Option<Result<Vec<u8>, IoError>>,
    opens: Vec<u64>,
    reloads: usize,
    redirected: Vec<String>,
    truncate: Option<(u64, usize)>,
    failure: Option<IoError>,
    change_pps_from: Option<u64>,
}
#[derive(Clone, Default)]
struct Fetch(Rc<RefCell<State>>, Option<&'static str>);
impl SegmentFetcher for Fetch {
    type Source = Bytes;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
        if let RequestKind::Media { sequence } = req.kind {
            let mut state = self.0.borrow_mut();
            state.opens.push(sequence);
            if let Some((first, n)) = state.truncate
                && sequence >= first
            {
                if let Some(e) = state.failure.take() {
                    return Err(e);
                }
                let mut bytes = fs::read(req.uri)?;
                bytes.truncate(n);
                return Ok(Bytes(bytes));
            }
            if state.change_pps_from.is_some_and(|first| sequence >= first) {
                let mut bytes = fs::read(req.uri)?;
                let pps = bytes.windows(4).position(|w| w == [0, 0, 1, 0x68]);
                bytes[pps.unwrap() + 5] ^= 1;
                return Ok(Bytes(bytes));
            }
        }
        if let Some(path) = req.uri.strip_suffix(".changed") {
            let mut init = fs::read(path)?;
            let pos = init.windows(4).position(|w| w == b"avcC").unwrap();
            init[pos + 7] ^= 1;
            return Ok(Bytes(init));
        }
        if let Some(name) = req.uri.strip_prefix("https://new.example/") {
            self.0.borrow_mut().redirected.push(name.to_owned());
            return Ok(Bytes(fs::read(format!("tests/fixtures/fmp4_vod/{name}"))?));
        }
        Ok(Bytes(fs::read(req.uri)?))
    }
    fn reload_uri(&self) -> Option<&str> {
        self.1
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        let mut state = self.0.borrow_mut();
        state.reloads += 1;
        state.next.take().transpose()
    }
}

fn fixture(name: &str) -> huitzil_hls::MediaPlaylist {
    let path = format!("tests/fixtures/{name}/index.m3u8");
    let Playlist::Media(pl) = parse(&fs::read(&path).unwrap(), &path).unwrap() else {
        panic!()
    };
    pl
}

fn compare_after_growth(name: &str, target: i64, redirect: bool) {
    let mut pl = fixture(name);
    let complete = fs::read(&pl.uri).unwrap();
    let mut reference = HlsDemuxer::open(
        Fetch::default(),
        HeapAllocator,
        Limits::default(),
        pl.clone(),
    )
    .unwrap();
    pl.end_list = false;
    pl.segments.truncate(2);
    let mut fetch = Fetch::default();
    if redirect {
        fetch.1 = Some("https://new.example/list");
    }
    let mut event = HlsDemuxer::open(fetch.clone(), HeapAllocator, Limits::default(), pl).unwrap();
    assert_eq!(event.seek(target).unwrap(), reference.seek(target).unwrap());
    assert_eq!(fetch.0.borrow().reloads, 1);
    let mut held = 0;
    loop {
        match event.read_packet() {
            Ok(Some(p)) => {
                assert!(Some(p) == reference.read_packet().unwrap());
                held += 1;
            }
            Err(Error::NotReady) => break,
            _ => panic!("expected held packets then NotReady"),
        }
    }
    assert!(held > 0);
    assert!(matches!(event.read_packet(), Err(Error::NotReady)));
    fetch.0.borrow_mut().next = Some(Ok(complete));
    while let Some(p) = reference.read_packet().unwrap() {
        assert!(Some(p) == event.read_packet().unwrap());
    }
    assert!(event.read_packet().unwrap().is_none());
    if redirect {
        assert_eq!(fetch.0.borrow().redirected, ["seg2.m4s"]);
    }
}

#[test]
fn growing_ts_keeps_open_pes() {
    compare_after_growth("ts_vod", 1_423_222 + 3_990_000, false)
}
#[test]
fn growing_fmp4_keeps_scan_packets() {
    compare_after_growth("fmp4_vod", 23_242 + 3_990_000, false)
}

fn growing_pair() -> (Fetch, HlsDemuxer<Fetch, HeapAllocator>) {
    let mut pl = fixture("fmp4_vod");
    pl.end_list = false;
    pl.segments.truncate(2);
    let fetch = Fetch::default();
    let demuxer = HlsDemuxer::open(fetch.clone(), HeapAllocator, Limits::default(), pl).unwrap();
    fetch.0.borrow_mut().opens.clear();
    (fetch, demuxer)
}

#[test]
fn reload_before_segment_selection() {
    let (fetch, mut d) = growing_pair();
    d.seek(2_100_000).unwrap();
    assert_eq!(fetch.0.borrow().reloads, 0);
    let mut bytes = fs::read_to_string(fixture("fmp4_vod").uri)
        .unwrap()
        .replace("#EXT-X-ENDLIST", "");
    bytes.push_str(&"#EXT-X-DISCONTINUITY\n#EXTINF:2,\nseg0.m4s\n".repeat(6));
    fetch.0.borrow_mut().opens.clear();
    fetch.0.borrow_mut().next = Some(Ok(bytes.into_bytes()));
    d.seek(16_100_000).unwrap();
    assert_eq!(fetch.0.borrow().reloads, 1);
    assert_eq!(fetch.0.borrow().opens, [8]);
}

#[test]
fn unavailable_seek_preserves_next_packet() {
    let (fetch, mut d) = growing_pair();
    let (_, mut reference) = growing_pair();
    let partial = fs::read_to_string(fixture("fmp4_vod").uri)
        .unwrap()
        .replace("#EXT-X-ENDLIST", "");
    for (i, next) in [
        None,
        Some(Err(IoError::Interrupted)),
        Some(Err(IoError::UnexpectedEof)),
        Some(Ok(partial.into_bytes())),
    ]
    .into_iter()
    .enumerate()
    {
        fetch.0.borrow_mut().next = next;
        let err = d
            .seek(if i == 0 { 4_023_242 } else { 10_000_000 })
            .unwrap_err();
        assert!(matches!(
            (i, err),
            (0 | 3, Error::NotReady)
                | (1, Error::Io(IoError::Interrupted))
                | (2, Error::Io(IoError::UnexpectedEof))
        ));
        assert_eq!(fetch.0.borrow().reloads, i + 1);
        assert!(fetch.0.borrow().opens.is_empty());
        assert!(d.read_packet().unwrap() == reference.read_packet().unwrap());
    }
    fetch.0.borrow_mut().next = Some(Ok(fs::read(fixture("fmp4_vod").uri).unwrap()));
    d.seek(10_000_000).unwrap();
    assert_eq!(fetch.0.borrow().opens, [2]);
}

#[test]
fn empty_event_can_be_retried() {
    let mut pl = fixture("ts_vod");
    pl.segments.clear();
    let open = |pl| HlsDemuxer::open(Fetch::default(), HeapAllocator, Limits::default(), pl);
    assert!(matches!(open(pl.clone()), Err(Error::InvalidPlaylist(_))));
    pl.end_list = false;
    assert!(matches!(open(pl), Err(Error::NotReady)));
}

#[test]
fn listed_info_tracks_growth_after_start_offset() {
    let mut pl = fixture("ts_vod");
    let bytes = fs::read(&pl.uri).unwrap();
    pl.segments.truncate(2);
    pl.end_list = false;
    pl.target_duration = u64::MAX;
    pl.start = Some(huitzil_hls::StartOffset {
        time_offset: 2.1,
        precise: false,
    });
    let fetch = Fetch::default();
    let mut d = HlsDemuxer::open(fetch.clone(), HeapAllocator, Limits::default(), pl).unwrap();
    let info = |d: &HlsDemuxer<Fetch, HeapAllocator>| {
        (
            d.start_us(),
            d.listed_duration_us(),
            d.segment_count(),
            d.is_ended(),
        )
    };
    let before = (fetch.0.borrow().opens.len(), fetch.0.borrow().reloads);
    assert_eq!(d.target_duration_us(), u64::MAX);
    assert_eq!(info(&d), (1_423_222, 4_000_000, 2, false));
    assert_eq!(
        before,
        (fetch.0.borrow().opens.len(), fetch.0.borrow().reloads)
    );
    fetch.0.borrow_mut().next = Some(Ok(bytes));
    d.seek(6_000_000).unwrap();
    assert_eq!(d.target_duration_us(), 2_000_000);
    assert_eq!(info(&d), (1_423_222, 6_000_000, 3, true));
}

/// A run that stalls while it is being opened must not lose its first segment on retry.
fn compare_new_run_after_stall(name: &str, stall: Option<Result<Vec<u8>, IoError>>) {
    let mut pl = fixture(name);
    let complete = fs::read_to_string(&pl.uri).unwrap().replacen(
        "#EXTINF:2.000000,\nseg1",
        "#EXT-X-DISCONTINUITY\n#EXTINF:2.000000,\nseg1",
        1,
    );
    assert!(complete.contains("DISCONTINUITY"));
    let Playlist::Media(full) = parse(complete.as_bytes(), &pl.uri).unwrap() else {
        panic!()
    };
    let open = |pl, fetch| HlsDemuxer::open(fetch, HeapAllocator, Limits::default(), pl).unwrap();
    let mut reference = open(full.clone(), Fetch::default());
    pl = full;
    pl.end_list = false;
    pl.segments.truncate(2);
    let fetch = Fetch::default();
    fetch.0.borrow_mut().next = stall;
    let mut event = open(pl, fetch.clone());
    let mut stalls = 0;
    loop {
        match event.read_packet() {
            Ok(p) => {
                assert!(p == reference.read_packet().unwrap());
                if p.is_none() {
                    break;
                }
            }
            Err(Error::NotReady | Error::Io(_)) => {
                stalls += 1;
                assert!(stalls < 4);
                if stalls == 2 {
                    fetch.0.borrow_mut().next = Some(Ok(complete.clone().into_bytes()));
                }
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert!(stalls > 0);
}

#[test]
fn new_run_stalled_at_the_list_end_keeps_its_packets() {
    compare_new_run_after_stall("ts_vod", None);
}
#[test]
fn new_run_failed_reload_keeps_its_packets() {
    compare_new_run_after_stall("ts_vod", Some(Err(IoError::UnexpectedEof)));
}

/// The first open of the new run fails. The finished reader of the old run must not consume it.
#[test]
fn new_run_opens_again_after_a_fetch_error() {
    struct FailOnce(Fetch, Option<u64>);
    impl SegmentFetcher for FailOnce {
        type Source = Bytes;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
            let RequestKind::Media { sequence } = req.kind else {
                return self.0.open(req);
            };
            if self.1 == Some(sequence) {
                self.1 = None;
                return Err(IoError::UnexpectedEof);
            }
            self.0.open(req)
        }
    }
    for name in ["ts_vod", "fmp4_vod"] {
        let mut pl = fixture(name);
        pl.segments[1].discontinuity = true;
        let open = |fail| {
            let fetch = FailOnce(Fetch::default(), fail);
            HlsDemuxer::open(fetch, HeapAllocator, Limits::default(), pl.clone()).unwrap()
        };
        let (mut event, mut reference) = (open(Some(1)), open(None));
        let mut errors = 0;
        loop {
            match event.read_packet() {
                Ok(p) => {
                    assert!(p == reference.read_packet().unwrap(), "{name}");
                    if p.is_none() {
                        break;
                    }
                }
                Err(Error::Io(_)) if errors == 0 => errors += 1,
                Err(e) => panic!("{name}: {e}"),
            }
        }
        assert_eq!(errors, 1);
    }
}

/// The open needs only the first segment. The next one must not compete with it (`HLS-D09`).
#[test]
fn open_announces_the_next_segment_last() {
    #[derive(Clone, Default)]
    struct Log(Rc<RefCell<Vec<String>>>);
    struct Logged(Bytes, Log, String);
    impl ByteSource for Logged {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.1.0.borrow_mut().push(format!("read {}", self.2));
            self.0.read_at(offset, buf)
        }
        fn size(&self) -> Option<u64> {
            None
        }
        fn seekable(&self) -> bool {
            false
        }
    }
    impl SegmentFetcher for Log {
        type Source = Logged;
        fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Logged, IoError> {
            let name = req.uri.rsplit('/').next().unwrap().to_owned();
            Ok(Logged(Bytes(fs::read(req.uri)?), self.clone(), name))
        }
        fn upcoming(&mut self, req: &SegmentRequest<'_>) {
            let name = req.uri.rsplit('/').next().unwrap();
            self.0.borrow_mut().push(format!("next {name}"));
        }
    }
    // The open reads both short TS segments. The init announces the first media segment.
    for (name, start, expected) in [
        ("ts_vod", None, vec!["next seg2.ts"]),
        ("fmp4_vod", None, vec!["next seg0.m4s", "next seg1.m4s"]),
        (
            "fmp4_vod",
            Some(2.1),
            vec!["next seg0.m4s", "next seg2.m4s"],
        ),
    ] {
        let mut pl = fixture(name);
        pl.start = start.map(|time_offset| huitzil_hls::StartOffset {
            time_offset,
            precise: false,
        });
        let log = Log::default();
        HlsDemuxer::open(log.clone(), HeapAllocator, Limits::default(), pl).unwrap();
        let log = log.0.borrow();
        let announced: Vec<_> = log.iter().filter(|l| l.starts_with("next")).collect();
        assert_eq!(announced, expected, "{name}: {log:?}");
        assert!(log.last().unwrap().starts_with("next"), "{name}: {log:?}");
    }
}

fn shortened(first: u64, n: usize) -> Fetch {
    let f = Fetch::default();
    f.0.borrow_mut().truncate = Some((first, n));
    f
}

#[test]
fn empty_tail_seek_hint_and_return() {
    for (name, n) in [("ts_vod", 0), ("ts_vod", 564), ("fmp4_vod", 0)] {
        for ended in [true, false] {
            let mut pl = fixture(name);
            pl.end_list = ended;
            let open = |hint| {
                let mut opts = huitzil_hls::OpenOptions::default();
                opts.start_time_us = hint;
                HlsDemuxer::open_with(
                    shortened(2, n),
                    HeapAllocator,
                    Limits::default(),
                    pl.clone(),
                    opts,
                )
                .unwrap()
            };
            let mut d = open(Some(4_500_000));
            let mut fresh = open(None);
            let base = d.start_us();
            let result = d.seek(base + 4_500_000);
            if ended {
                assert_eq!(
                    result.unwrap(),
                    huitzil_hls::SeekOutcome::Done {
                        landed_us: base + 4_000_000
                    }
                );
                assert!(d.read_packet().unwrap().is_none());
            } else {
                assert!(matches!(result, Err(Error::NotReady)));
                if name == "ts_vod" && n == 0 {
                    assert!(d.read_packet().unwrap() == fresh.read_packet().unwrap());
                }
            }
            assert_eq!(d.seek(base).unwrap(), fresh.seek(base).unwrap());
            loop {
                match fresh.read_packet() {
                    Ok(Some(p)) => assert!(Some(p) == d.read_packet().unwrap()),
                    Ok(None) if ended => {
                        assert!(d.read_packet().unwrap().is_none());
                        break;
                    }
                    Err(Error::NotReady) if !ended => {
                        assert!(matches!(d.read_packet(), Err(Error::NotReady)));
                        break;
                    }
                    _ => panic!(),
                }
            }
        }
    }
}

#[test]
fn empty_growing_tail_retries_after_endlist() {
    let mut pl = fixture("ts_vod");
    let complete = fs::read(&pl.uri).unwrap();
    pl.end_list = false;
    pl.segments[2].discontinuity = true;
    let f = shortened(2, 0);
    let mut d = HlsDemuxer::open(f.clone(), HeapAllocator, Limits::default(), pl.clone()).unwrap();
    let tables = shortened(2, 564);
    let mut reference =
        HlsDemuxer::open(tables.clone(), HeapAllocator, Limits::default(), pl).unwrap();
    let target = d.start_us() + 4_500_000;
    assert!(matches!(d.seek(target), Err(Error::NotReady)));
    while let Ok(Some(p)) = reference.read_packet() {
        assert!(d.read_packet().unwrap() == Some(p))
    }
    assert!(matches!(d.read_packet(), Err(Error::NotReady)));
    f.0.borrow_mut().next = Some(Ok(complete.clone()));
    tables.0.borrow_mut().next = Some(Ok(complete));
    assert!(d.read_packet().unwrap().is_none());
    assert!(reference.read_packet().unwrap().is_none());
    // HLS-D13 uses observed starts after playback, including TS read-ahead.
    assert_eq!(d.seek(target).unwrap(), reference.seek(target).unwrap());
    assert!(d.read_packet().unwrap().is_none());
}

#[test]
fn empty_runs_and_short_data() {
    let mut pl = fixture("ts_vod");
    pl.segments[1].discontinuity = true;
    pl.segments[2].discontinuity = true;
    let open = |f| HlsDemuxer::open(f, HeapAllocator, Limits::default(), pl.clone());
    let mut d = open(shortened(1, 0)).unwrap();
    while d.read_packet().unwrap().is_some() {}
    // Keep media on both sides of an empty discontinuity run.
    let mut middle = pl.clone();
    middle.segments[1].sequence = 10;
    let mut d =
        HlsDemuxer::open(shortened(10, 0), HeapAllocator, Limits::default(), middle).unwrap();
    let mut count = 0;
    while d.read_packet().unwrap().is_some() {
        count += 1
    }
    let mut first = open(shortened(1, 0)).unwrap();
    while first.read_packet().unwrap().is_some() {
        count -= 1
    }
    assert!(count > 0);
    for n in [1, 187] {
        assert!(matches!(open(shortened(0, n)), Err(Error::Unsupported(_))))
    }
    for e in [IoError::Interrupted, IoError::Other("failed".into())] {
        let f = shortened(1, 0);
        let mut d = open(f.clone()).unwrap();
        let interrupted = matches!(e, IoError::Interrupted);
        f.0.borrow_mut().failure = Some(e);
        let error = d.seek(d.start_us() + 2_100_000).unwrap_err();
        if interrupted {
            assert!(matches!(error, Error::Io(IoError::Interrupted)))
        } else {
            assert!(matches!(error,Error::Io(IoError::Other(message)) if message=="failed"))
        }
        d.seek(d.start_us()).unwrap();
    }
}

#[test]
fn empty_open_and_later_media() {
    for (name, n) in [("ts_vod", 0), ("ts_vod", 564), ("fmp4_vod", 0)] {
        for ended in [false, true] {
            let mut pl = fixture(name);
            pl.end_list = ended;
            let result = HlsDemuxer::open(shortened(0, n), HeapAllocator, Limits::default(), pl);
            if !ended {
                assert!(matches!(result, Err(Error::NotReady)))
            } else if name == "ts_vod" && n == 0 {
                assert!(matches!(result, Err(Error::NoMedia)))
            } else {
                assert!(result.unwrap().read_packet().unwrap().is_none())
            }
        }
    }
    let mut pl = fixture("ts_vod");
    pl.segments[0].sequence = 10;
    pl.segments[1].discontinuity = true;
    let mut d = HlsDemuxer::open(shortened(10, 0), HeapAllocator, Limits::default(), pl).unwrap();
    assert!(d.read_packet().unwrap().is_some());
}

#[test]
fn decoder_configuration_at_delivery() {
    let mut pl = fixture("fmp4_vod");
    pl.segments[1].discontinuity = true;
    for seg in &mut pl.segments[1..] {
        std::sync::Arc::make_mut(seg.map.as_mut().unwrap())
            .uri
            .push_str(".changed");
    }
    let mut d = HlsDemuxer::open(Fetch::default(), HeapAllocator, Limits::default(), pl).unwrap();
    let track = d.tracks()[0].clone();
    let original = &track.codec.extradata;
    let mut changed = original.clone();
    changed[3] ^= 1;
    let mut changes = vec![];
    while let Some(p) = d.read_packet().unwrap() {
        for side in p.side_data {
            assert_eq!((p.track_id, side.id, side.mapping_type), (track.id, 0, 0));
            changes.push(side.data);
        }
    }
    assert_eq!(changes, [changed.clone()]);
    for (target, expected) in [(0, original), (4_200_000, &changed), (0, original)] {
        d.seek(d.start_us() + target).unwrap();
        let p = loop {
            let p = d.read_packet().unwrap().unwrap();
            if p.track_id == track.id {
                break p;
            }
        };
        assert_eq!(p.side_data.len(), 1);
        assert_eq!(
            p.side_data[0].kind,
            huitzil_core::SideDataKind::NewExtradata
        );
        assert_eq!(&p.side_data[0].data, expected);
        assert_eq!(d.tracks()[0], track);
    }
}

#[test]
fn in_band_parameter_sets_are_not_announced() {
    let mut pl = fixture("ts_vod");
    pl.segments[1].discontinuity = true;
    let f = Fetch::default();
    f.0.borrow_mut().change_pps_from = Some(1);
    let mut d = HlsDemuxer::open(f, HeapAllocator, Limits::default(), pl).unwrap();
    for target in [0, 2_500_000, 0] {
        d.seek(d.start_us() + target).unwrap();
        while let Some(p) = d.read_packet().unwrap() {
            assert!(p.side_data.is_empty());
        }
    }
}

#[test]
fn redirected_reload_keeps_packets_across_map_change() {
    compare_after_growth("fmp4_vod", 23_242 + 3_990_000, true)
}
