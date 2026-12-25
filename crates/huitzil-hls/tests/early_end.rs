// SPDX-License-Identifier: MPL-2.0
//! HLS-D33. A box of size zero reaches to the end of its file. Only that segment ends with it.
#![forbid(unsafe_code)]

use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};
use huitzil_hls::{
    Error, HlsDemuxer, Playlist, RequestKind, SegmentFetcher, SegmentRequest, parse,
};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const LIST: &[u8] = include_bytes!("fixtures/fmp4_vod/index.m3u8");
const REST: &[u8] = b"\0\0\0\0free and more of it";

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

#[derive(Clone, Default)]
struct Fetch {
    /// Where the box is: behind a segment, or behind the init section.
    behind: Option<RequestKind>,
    grown: Option<Vec<u8>>,
    opened: Arc<Mutex<Vec<u64>>>,
}

impl SegmentFetcher for Fetch {
    type Source = Bytes;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
        if let RequestKind::Media { sequence } = req.kind {
            self.opened.lock().unwrap().push(sequence);
        }
        let mut data = std::fs::read(format!("tests/fixtures/fmp4_vod/{}", req.uri))?;
        if self.behind == Some(req.kind) {
            data.extend(REST);
        }
        Ok(Bytes(data))
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        Ok(self.grown.take())
    }
}

/// Everything but the position in the stream, which starts again behind the box.
type Content = (u32, Option<i64>, Option<i64>, bool, Vec<u8>);

fn content(p: Packet) -> Content {
    (
        p.track_id,
        p.pts,
        p.dts,
        p.keyframe,
        p.data.as_slice().to_vec(),
    )
}

/// Plays the film on another thread, up to 10 s and far more packets than there are.
fn play(fetch: Fetch, listed: usize) -> (Vec<Content>, Vec<u64>, usize) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok(Playlist::Media(mut list)) = parse(LIST, "index.m3u8") else {
            panic!("not a media playlist")
        };
        if listed < list.segments.len() {
            list.segments.truncate(listed);
            list.end_list = false;
        }
        let opened = fetch.opened.clone();
        let mut d = HlsDemuxer::open(fetch, HeapAllocator, Limits::default(), list).unwrap();
        let mut packets = vec![];
        while packets.len() < 2_000 {
            match d.read_packet() {
                Ok(Some(p)) => packets.push(content(p)),
                Ok(None) => break,
                Err(Error::NotReady) => panic!("asked for more after the last segment"),
                Err(e) => panic!("{e}"),
            }
        }
        let early = d
            .take_diagnostics()
            .iter()
            .filter(|d| d.rule == "HLS-D33")
            .count();
        let opened = opened.lock().unwrap().clone();
        tx.send((packets, opened, early)).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("hang or panic")
}

#[test]
fn the_film_goes_on_behind_a_segment_that_ends_early() {
    let (whole, _, none) = play(Fetch::default(), 3);
    assert!(whole.len() > 100 && whole.len() < 2_000 && none == 0);
    for sequence in 0..3 {
        let fetch = Fetch {
            behind: Some(RequestKind::Media { sequence }),
            ..Default::default()
        };
        let (packets, opened, early) = play(fetch, 3);
        assert_eq!(opened, [0, 1, 2], "box behind segment {sequence}");
        assert!(packets == whole, "box behind segment {sequence}");
        assert_eq!(early, 1);
    }
}

#[test]
fn a_growing_list_goes_on_behind_a_segment_that_ends_early() {
    let (whole, ..) = play(Fetch::default(), 3);
    let fetch = Fetch {
        behind: Some(RequestKind::Media { sequence: 1 }),
        grown: Some(LIST.to_vec()),
        ..Default::default()
    };
    let (packets, opened, _) = play(fetch, 2);
    assert_eq!(opened, [0, 1, 2]);
    assert!(packets == whole);
}

#[test]
fn an_init_section_that_ends_early_ends_the_film() {
    let fetch = Fetch {
        behind: Some(RequestKind::Init),
        ..Default::default()
    };
    let (packets, opened, early) = play(fetch, 3);
    assert!(packets.is_empty());
    assert!(opened.len() <= 3, "{opened:?}");
    assert_eq!(early, 3);
}
