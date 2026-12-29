// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};
use huitzil_hls::*;
use std::{cell::RefCell, fmt::Write, rc::Rc};

const FORMATS: [&str; 2] = ["mpegts", "fmp4"];
type Reader = HlsDemuxer<Server, HeapAllocator>;

struct Film {
    all: MediaPlaylist,
    bytes: &'static [u8],
    now: usize,
    width: usize,
    grace: usize,
    ended: bool,
    tags: String,
    requests: Vec<RequestKind>,
    reloads: usize,
    disc: Option<usize>,
}

impl Film {
    fn first(&self) -> usize {
        self.now.saturating_sub(self.width)
    }
    fn list(&self) -> Vec<u8> {
        let first = self.first();
        let mut s = format!(
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{}\n#EXT-X-TARGETDURATION:1\n{}\n",
            100 + first,
            self.tags
        );
        if self.disc.is_some_and(|i| i < first) {
            s.push_str("#EXT-X-DISCONTINUITY-SEQUENCE:1\n");
        }
        if let Some(map) = &self.all.segments[0].map {
            let (off, len) = map.byte_range.unwrap();
            writeln!(
                s,
                "#EXT-X-MAP:URI=\"init?{}\",BYTERANGE=\"{len}@{off}\"",
                self.reloads
            )
            .unwrap();
        }
        for i in first..self.now {
            if self.disc == Some(i) {
                s.push_str("#EXT-X-DISCONTINUITY\n");
            }
            let (off, len) = self.all.segments[i].byte_range.unwrap();
            writeln!(
                s,
                "#EXTINF:1,\n#EXT-X-BYTERANGE:{len}@{off}\nmedia?{}",
                self.reloads
            )
            .unwrap();
        }
        if self.ended {
            s.push_str("#EXT-X-ENDLIST\n");
        }
        s.into_bytes()
    }
}
#[derive(Clone)]
struct Server(Rc<RefCell<Film>>);
impl Server {
    fn new(format: &str) -> Self {
        let (list, bytes): (&[u8], &[u8]) = match format {
            "mpegts" => (include_bytes!("mpegts.m3u8"), include_bytes!("mpegts.ts")),
            _ => (include_bytes!("fmp4.m3u8"), include_bytes!("fmp4.m4s")),
        };
        let Playlist::Media(all) = parse(list, "list").unwrap() else {
            panic!()
        };
        Self(Rc::new(RefCell::new(Film {
            all,
            bytes,
            now: 5,
            width: 5,
            grace: 2,
            ended: false,
            tags: String::new(),
            requests: vec![],
            reloads: 0,
            disc: None,
        })))
    }
    fn open_reader(&self, hint: Option<i64>) -> Reader {
        let Playlist::Media(p) = parse(&self.0.borrow().list(), "list").unwrap() else {
            panic!()
        };
        let mut opts = OpenOptions::default();
        opts.start_time_us = hint;
        HlsDemuxer::open_with(self.clone(), HeapAllocator, Limits::default(), p, opts).unwrap()
    }
    fn reference(&self) -> Reader {
        let mut p = self.0.borrow().all.clone();
        if let Some(i) = self.0.borrow().disc {
            p.segments[i].discontinuity = true;
        }
        HlsDemuxer::open(self.clone(), HeapAllocator, Limits::default(), p).unwrap()
    }
}
struct Bytes(&'static [u8]);
impl ByteSource for Bytes {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let bytes = self.0.get(off as usize..).unwrap_or_default();
        let n = buf.len().min(bytes.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
}
impl SegmentFetcher for Server {
    type Source = Bytes;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
        let mut f = self.0.borrow_mut();
        f.requests.push(req.kind);
        if let RequestKind::Media { sequence } = req.kind
            && sequence >= 100
            && sequence + (f.grace as u64) < 100 + f.first() as u64
        {
            return Err(IoError::UnexpectedEof);
        }
        let (off, len) = req.byte_range.unwrap();
        Ok(Bytes(&f.bytes[off as usize..(off + len) as usize]))
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        let mut f = self.0.borrow_mut();
        f.reloads += 1;
        Ok(Some(f.list()))
    }
}

fn compare(p: Packet, r: &mut Reader) {
    let expected = r.read_packet().unwrap().unwrap();
    assert!(
        p == expected,
        "got {:?}, expected {:?}",
        (p.track_id, p.pts, p.pos),
        (expected.track_id, expected.pts, expected.pos)
    );
}

#[test]
fn live_playback() {
    for format in FORMATS {
        let s = Server::new(format);
        let mut d = s.open_reader(Some(0));
        let mut r = s.reference();
        let mut waits = 0;
        loop {
            match d.read_packet() {
                Ok(Some(p)) => compare(p, &mut r),
                Ok(None) => break,
                Err(Error::NotReady) => {
                    let mut f = s.0.borrow_mut();
                    waits += 1;
                    assert!(f.now < 40);
                    f.now += 1;
                    f.ended = f.now == 40;
                }
                Err(e) => panic!("{format} {e}"),
            }
        }
        assert_eq!(waits, 35);
        assert!(r.read_packet().unwrap().is_none());
    }
}

fn drain(d: &mut Reader) -> Error {
    loop {
        match d.read_packet() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("unexpected end"),
            Err(e) => return e,
        }
    }
}

#[test]
fn live_reload_errors() {
    for format in FORMATS {
        let s = Server::new(format);
        let mut d = s.open_reader(Some(0));
        s.0.borrow_mut().tags = "#EXT-X-KEY:METHOD=AES-128,URI=\"key\"".into();
        assert!(matches!(
            drain(&mut d),
            Error::Unsupported("encrypted HLS stream")
        ));
        s.0.borrow_mut().tags.clear();
        for now in [4, 5, 4, 4] {
            s.0.borrow_mut().now = now;
            assert!(matches!(drain(&mut d), Error::NotReady));
        }
        assert!(matches!(drain(&mut d), Error::Restarted));
    }
}

#[test]
fn live_gap_is_sticky() {
    for format in FORMATS {
        let s = Server::new(format);
        let mut d = s.open_reader(Some(0));
        s.0.borrow_mut().now = 21;
        let mut r = s.reference();
        loop {
            match d.read_packet() {
                Ok(Some(p)) => compare(p, &mut r),
                Err(Error::BehindWindow) => break,
                _ => panic!("{format}: expected BehindWindow"),
            }
        }
        let counts = || {
            let f = s.0.borrow();
            (f.requests.len(), f.reloads)
        };
        let before = counts();
        for _ in 0..2 {
            assert!(matches!(d.read_packet(), Err(Error::BehindWindow)));
        }
        assert_eq!(counts(), before);
    }
}
