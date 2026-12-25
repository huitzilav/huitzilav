// SPDX-License-Identifier: MPL-2.0
//! Damaged MPEG-TS lists: reading on after a failure must not start the same run over (`HLS-D27`).
#![forbid(unsafe_code)]
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};
use huitzil_hls::{
    Error, HlsDemuxer, MediaPlaylist, Playlist, RequestKind, SegmentFetcher, SegmentRequest, parse,
};
use std::{cell::RefCell, rc::Rc};

/// Segments without a single video packet between the first one and the last.
const EMPTY_SEGMENTS: usize = 20;

#[derive(Default)]
struct Log {
    opens: usize,
    bytes: usize,
    failures: usize,
    aborted: bool,
    abort_at_open: Option<usize>,
}
type Shared = Rc<RefCell<Log>>;
struct Fetch {
    segments: Vec<Rc<[u8]>>,
    log: Shared,
}
struct Source {
    data: Rc<[u8]>,
    log: Shared,
}

impl SegmentFetcher for Fetch {
    type Source = Source;
    fn open(&mut self, request: &SegmentRequest<'_>) -> Result<Source, IoError> {
        let RequestKind::Media { sequence } = request.kind else {
            unreachable!("no init segment")
        };
        let mut log = self.log.borrow_mut();
        if log.aborted {
            return Err(IoError::Aborted);
        }
        if sequence as usize == self.segments.len() - 1 && log.failures > 0 {
            log.failures -= 1;
            return Err(IoError::Other("HTTP 404".into()));
        }
        log.opens += 1;
        log.aborted = log.abort_at_open == Some(log.opens);
        Ok(Source {
            data: Rc::clone(&self.segments[sequence as usize]),
            log: Rc::clone(&self.log),
        })
    }
}
impl ByteSource for Source {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let bytes = self.data.get(offset as usize..).unwrap_or_default();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        self.log.borrow_mut().bytes += n;
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn aborted(&self) -> bool {
        self.log.borrow().aborted
    }
}

fn without_pid(ts: &[u8], pid: u16) -> Vec<u8> {
    ts.as_chunks::<188>()
        .0
        .iter()
        .filter(|p| u16::from_be_bytes([p[1] & 0x1f, p[2]]) != pid)
        .flatten()
        .copied()
        .collect()
}

fn damaged_list() -> (MediaPlaylist, Vec<Rc<[u8]>>) {
    let root = "tests/fixtures/ts_vod";
    let index = std::fs::read(format!("{root}/index.m3u8")).unwrap();
    let Ok(Playlist::Media(mut list)) = parse(&index, "index.m3u8") else {
        panic!("media playlist")
    };
    let [first, second, last] =
        [0, 1, 2].map(|i| std::fs::read(format!("{root}/seg{i}.ts")).unwrap());
    // 0x100 is the video PID of this fixture.
    let empty: Rc<[u8]> = without_pid(&second, 0x100).into();
    assert!(empty.len() < second.len());
    let mut segments = vec![Rc::from(first)];
    segments.extend(std::iter::repeat_n(empty, EMPTY_SEGMENTS));
    segments.push(last.into());
    let entry = list.segments[1].clone();
    list.segments = (0..segments.len())
        .map(|i| {
            let mut segment = entry.clone();
            segment.sequence = i as u64;
            segment.discontinuity = i == 1;
            segment
        })
        .collect();
    (list, segments)
}

fn open(log: &Shared) -> HlsDemuxer<Fetch, HeapAllocator> {
    let (list, segments) = damaged_list();
    // The opening of the run succeeds within its first segments. The search for video goes on.
    let limits = Limits {
        max_ts_open_probe_bytes: 2_000,
        ..Limits::default()
    };
    let fetch = Fetch {
        segments,
        log: Rc::clone(log),
    };
    HlsDemuxer::open(fetch, HeapAllocator, limits, list).unwrap()
}

fn play(log: &Shared) -> Vec<Packet> {
    let mut demuxer = open(log);
    let mut packets = Vec::new();
    loop {
        match demuxer.read_packet() {
            Ok(Some(packet)) => packets.push(packet),
            Ok(None) => return packets,
            Err(Error::Io(_)) => {}
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn retries_after_a_missing_segment_do_not_read_the_run_again() {
    let (reference, retried) = (Shared::default(), Shared::default());
    retried.borrow_mut().failures = 8;
    let expected = play(&reference);
    assert!(play(&retried) == expected);
    let (reference, retried) = (reference.borrow(), retried.borrow());
    assert_eq!(retried.failures, 0);
    assert_eq!(
        (retried.opens, retried.bytes),
        (reference.opens, reference.bytes)
    );
}

/// The run found so far belongs to the old position.
#[test]
fn a_seek_drops_a_run_that_is_still_opening() {
    let landing = |failures| {
        let log = Shared::default();
        let mut demuxer = open(&log);
        log.borrow_mut().failures = failures;
        if failures > 0 {
            while demuxer.read_packet().is_ok() {}
        }
        log.borrow_mut().failures = 0;
        let landed = demuxer.seek(0).unwrap();
        let mut packets = Vec::new();
        while let Some(packet) = demuxer.read_packet().unwrap() {
            packets.push(packet);
        }
        (landed, packets)
    };
    assert!(landing(1) == landing(0));
}

#[test]
fn abort_ends_the_search_through_many_segments() {
    let log = Shared::default();
    let mut demuxer = open(&log);
    log.borrow_mut().abort_at_open = Some(5);
    let end = loop {
        match demuxer.read_packet() {
            Ok(Some(_)) => {}
            other => break other,
        }
    };
    assert!(matches!(end, Err(Error::Io(IoError::Aborted))));
    assert_eq!(log.borrow().opens, 5);
}
