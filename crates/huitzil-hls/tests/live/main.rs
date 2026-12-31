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
    interrupt_list: bool,
    interrupt_open: bool,
    fail_read: Option<IoError>,
    /// Segments that appear with every reload.
    step: usize,
    /// Media from this sequence number on is gone, as on a server that started again.
    lost_from: u64,
    /// Whether this reload hands over the list parsed (HLS-D50). Every other one does by default.
    parsed: fn(usize) -> bool,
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
            interrupt_list: false,
            interrupt_open: false,
            fail_read: None,
            step: 0,
            lost_from: u64::MAX,
            parsed: |reloads| reloads % 2 == 0,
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
struct Bytes(&'static [u8], Server, bool);
impl ByteSource for Bytes {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if self.2
            && off > 0
            && off < self.0.len() as u64
            && let Some(e) = self.1.0.borrow_mut().fail_read.take()
        {
            return Err(e);
        }
        let bytes = self.0.get(off as usize..).unwrap_or_default();
        let n = buf.len().min(bytes.len()).min(188);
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
        if std::mem::take(&mut f.interrupt_open) {
            return Err(IoError::Interrupted);
        }
        if let RequestKind::Media { sequence } = req.kind
            && sequence >= 100
            && (sequence >= f.lost_from || sequence + (f.grace as u64) < 100 + f.first() as u64)
        {
            return Err(IoError::UnexpectedEof);
        }
        let (off, len) = req.byte_range.unwrap();
        Ok(Bytes(
            &f.bytes[off as usize..(off + len) as usize],
            self.clone(),
            matches!(req.kind,RequestKind::Media{sequence} if sequence>=100),
        ))
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        let mut f = self.0.borrow_mut();
        f.reloads += 1;
        f.now += f.step;
        if std::mem::take(&mut f.interrupt_list) {
            return Err(IoError::Interrupted);
        }
        Ok(Some(f.list()))
    }
    fn reload(&mut self) -> Result<Option<Reloaded>, IoError> {
        let bytes = self.reload_playlist()?.unwrap();
        let f = self.0.borrow();
        if !(f.parsed)(f.reloads) {
            return Ok(Some(Reloaded::Bytes(bytes)));
        }
        let Playlist::Media(list) = parse(&bytes, "list").unwrap() else {
            panic!()
        };
        Ok(Some(Reloaded::List(Box::new(list))))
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

/// HLS-D50.
#[test]
fn a_parsed_list_counts_like_its_bytes() {
    for format in FORMATS {
        let run = |parsed| {
            let s = Server::new(format);
            // Something to complain about in every list.
            (s.0.borrow_mut().tags, s.0.borrow_mut().parsed) =
                ("#EXT-X-VERSION:x".to_owned(), parsed);
            let mut d = s.open_reader(None);
            let mut seen = vec![];
            loop {
                match d.read_packet() {
                    Ok(Some(p)) => seen.push((p.track_id, p.pts, p.pos, p.data.to_vec())),
                    Ok(None) => break,
                    Err(Error::NotReady) => {
                        let mut f = s.0.borrow_mut();
                        f.now = (f.now + 2).min(16);
                        f.ended = f.now == 16;
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
            let f = s.0.borrow();
            assert!(f.reloads > 4);
            (seen, d.take_diagnostics(), f.requests.clone(), f.reloads)
        };
        let (bytes, parsed) = (run(|_| false), run(|_| true));
        assert!(bytes.1.len() > 4);
        assert!(bytes == parsed);
    }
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
                    assert!(d.retained_segment_count() <= 2 * d.segment_count());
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
        s.0.borrow_mut().tags = "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key\"".into();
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
        s.0.borrow_mut().now = 20;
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

fn compare_seek(d: &mut Reader, r: &mut Reader, target: i64) {
    assert_eq!(d.seek(target).unwrap(), r.seek(target).unwrap());
    for _ in 0..8 {
        compare(d.read_packet().unwrap().unwrap(), r);
    }
}

#[test]
fn live_join() {
    for format in FORMATS {
        for (now, tag, hint, expected) in [
            (5, "", None, 2),
            (5, "-2", None, 3),
            (5, "1", None, 1),
            (5, "-2", Some(0), 0),
            (5, "1", Some(3_000_000), 3),
            (2, "", None, 0),
        ] {
            let s = Server::new(format);
            s.0.borrow_mut().now = now;
            if !tag.is_empty() {
                s.0.borrow_mut().tags = format!("#EXT-X-START:TIME-OFFSET={tag}");
            }
            let mut d = s.open_reader(hint);
            let opens = s.0.borrow().requests.clone();
            assert_eq!(
                opens
                    .iter()
                    .find(|k| matches!(k, RequestKind::Media { .. })),
                Some(&RequestKind::Media {
                    sequence: 100 + expected
                }),
                "{format} {tag} {hint:?}"
            );
            let mut r = s.reference();
            if expected > 0 {
                r.seek(r.start_us() + expected as i64 * 1_000_000).unwrap();
            }
            for _ in 0..8 {
                compare(d.read_packet().unwrap().unwrap(), &mut r);
            }
        }
    }
}

/// HLS-D28. The open reads on for the sound, and the first segment leaves the list meanwhile.
#[test]
fn live_start_slides_out_of_the_list() {
    for silent in 1..4 {
        let s = Server::new("mpegts");
        let start = s.reference().start_us();
        let mut f = s.0.borrow_mut();
        let (_, end) = f.all.segments[silent - 1]
            .byte_range
            .map(|(at, n)| (at, at + n))
            .unwrap();
        let mut bytes = f.bytes.to_vec();
        for p in bytes[..end as usize].as_chunks_mut::<188>().0 {
            if (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) == 0x101 {
                p[1] |= 0x1f;
                p[2] = 0xff;
            }
        }
        f.bytes = bytes.leak();
        (f.now, f.width, f.step, f.grace) = (1, 1, 1, 9);
        drop(f);
        let d = s.open_reader(Some(0));
        assert_eq!(d.start_us(), start, "{silent}");
        let w = d.window();
        let first = s.0.borrow().first() as i64;
        assert_eq!(w.oldest_us, start + first * 1_000_000, "{silent}");
    }
}

#[test]
fn live_pause_and_seek() {
    for format in FORMATS {
        for disc in [None, Some(2), Some(9), Some(15), Some(17)] {
            let s = Server::new(format);
            s.0.borrow_mut().disc = disc;
            let mut d = s.open_reader(Some(0));
            let mut r = s.reference();
            let base = d.start_us();
            s.0.borrow_mut().now = 7;
            assert!(d.refresh().unwrap());
            assert!(!d.refresh().unwrap());
            for _ in 0..15 {
                compare(d.read_packet().unwrap().unwrap(), &mut r);
            }
            s.0.borrow_mut().now = 20;
            assert!(d.refresh().unwrap());
            assert!(matches!(drain(&mut d), Error::BehindWindow));
            let w = d.window();
            let mut r = s.reference();
            assert_eq!(w.oldest_us, base + 15_000_000, "{format} {disc:?}");
            assert_eq!(w.newest_us, base + 20_000_000);
            assert_eq!(w.live_us, base + 17_000_000);
            assert!(w.rolling && !w.ended);
            assert_eq!(
                (d.segment_count(), d.listed_duration_us(), d.start_us()),
                (5, 5_000_000, base)
            );
            for t in [w.oldest_us, w.live_us, w.oldest_us + 1_750_000] {
                let mut reference = s.reference();
                compare_seek(&mut d, &mut reference, t);
            }
            assert!(matches!(
                d.seek(w.newest_us + 1_000_000),
                Err(Error::NotReady)
            ));
            assert_eq!(d.seek(i64::MIN).unwrap(), r.seek(w.oldest_us).unwrap());
            compare(d.read_packet().unwrap().unwrap(), &mut r);
            s.0.borrow_mut().ended = true;
            assert!(d.refresh().unwrap());
            let n = s.0.borrow().reloads;
            assert!(!d.refresh().unwrap());
            assert_eq!(n, s.0.borrow().reloads);
            assert!(!d.window().rolling && d.window().ended);
        }
    }
}
#[test]
fn live_retries() {
    for format in FORMATS {
        let s = Server::new(format);
        let mut d = s.open_reader(Some(0));
        let mut r = s.reference();
        s.0.borrow_mut().interrupt_list = true;
        assert!(matches!(
            d.seek(d.start_us()),
            Err(Error::Io(IoError::Interrupted))
        ));
        for failure in [IoError::Interrupted, IoError::UnexpectedEof] {
            let interrupted = matches!(failure, IoError::Interrupted);
            s.0.borrow_mut().fail_read = Some(failure);
            let count = s.0.borrow().reloads;
            loop {
                match d.read_packet() {
                    Ok(Some(p)) => compare(p, &mut r),
                    Err(Error::Io(e)) => {
                        assert_eq!(matches!(e, IoError::Interrupted), interrupted);
                        break;
                    }
                    _ => panic!("missing read error"),
                }
            }
            assert_eq!(s.0.borrow().reloads, count + usize::from(!interrupted));
        }
        s.0.borrow_mut().interrupt_open = true;
        assert!(matches!(
            d.read_packet(),
            Err(Error::Io(IoError::Interrupted))
        ));
        for _ in 0..10 {
            compare(d.read_packet().unwrap().unwrap(), &mut r);
        }
        s.0.borrow_mut().fail_read = Some(IoError::UnexpectedEof);
        s.0.borrow_mut().now = 18;
        assert!(matches!(drain(&mut d), Error::BehindWindow));
    }
}

#[test]
fn live_master_start_after_break() {
    for format in FORMATS {
        let s = Server::new(format);
        s.0.borrow_mut().disc = Some(2);
        let loaded = load_media_playlist("master", &Limits::default(), |uri| {
            Ok(FetchedPlaylist {
                bytes: if uri == "master" {
                    b"#EXTM3U\n#EXT-X-START:TIME-OFFSET=-2\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlist\n"
                        .to_vec()
                } else {
                    s.0.borrow().list()
                },
                effective_uri: None,
            })
        })
        .unwrap();
        let mut d =
            HlsDemuxer::open(s.clone(), HeapAllocator, Limits::default(), loaded.playlist).unwrap();
        assert_eq!(d.window().live_us, d.start_us() + 3_000_000);
        assert!(
            !s.0.borrow()
                .requests
                .contains(&RequestKind::Media { sequence: 100 })
        );
        let mut r = s.reference();
        let t = d.start_us() + 1_000_000;
        compare_seek(&mut d, &mut r, t);
    }
}

#[test]
fn live_restart_with_lost_segments() {
    for format in FORMATS {
        let s = Server::new(format);
        s.0.borrow_mut().now = 20;
        let mut d = s.open_reader(Some(0));
        {
            let mut f = s.0.borrow_mut();
            f.now = 5;
            f.lost_from = 105;
        }
        let answers: Vec<_> = (0..4).map(|_| drain(&mut d)).collect();
        assert!(
            matches!(answers[2..], [Error::Restarted, Error::Restarted]),
            "{format} {answers:?}"
        );
    }
}

#[test]
fn live_windows_of_two_servers() {
    for format in FORMATS {
        let s = Server::new(format);
        s.0.borrow_mut().now = 6;
        let mut d = s.open_reader(Some(0));
        let oldest = d.window().oldest_us;
        // The other server keeps two segments more at the front.
        for now in 7..12 {
            {
                let mut f = s.0.borrow_mut();
                f.now = now;
                f.width = if now % 2 == 1 { 7 } else { 5 };
            }
            assert!(d.refresh().unwrap(), "{format} {now}");
            assert_eq!(d.window().newest_us, oldest + (now as i64 - 1) * 1_000_000);
        }
        let mut r = s.reference();
        r.seek(r.start_us() + 5_000_000).unwrap();
        d.seek(oldest + 4_000_000).unwrap();
        for _ in 0..8 {
            compare(d.read_packet().unwrap().unwrap(), &mut r);
        }
    }
}

#[test]
fn live_empty_list_in_between() {
    for format in FORMATS {
        let s = Server::new(format);
        s.0.borrow_mut().disc = Some(4);
        let mut d = s.open_reader(Some(4_000_000));
        let mut r = s.reference();
        r.seek(r.start_us() + 4_000_000).unwrap();
        assert!(matches!(drain(&mut d), Error::NotReady));
        let before = d.window();
        s.0.borrow_mut().width = 0;
        assert!(!d.refresh().unwrap());
        assert_eq!(d.window(), before);
        {
            let mut f = s.0.borrow_mut();
            f.now = 8;
            f.width = 5;
        }
        // Back to the run before the break, then over it.
        let target = d.start_us() + 3_000_000;
        let mut r = s.reference();
        assert_eq!(d.seek(target).unwrap(), r.seek(target).unwrap());
        for _ in 0..12 {
            compare(d.read_packet().unwrap().unwrap(), &mut r);
        }
    }
}

#[test]
fn live_start_beyond_the_list() {
    for format in FORMATS {
        // The app seeks after opening and learns there that the place isn't listed yet.
        let s = Server::new(format);
        let mut d = s.open_reader(Some(50_000_000));
        let mut r = s.reference();
        compare(d.read_packet().unwrap().unwrap(), &mut r);
        // RFC 8216 4.3.5.2: more than the list has means its end.
        let s = Server::new(format);
        s.0.borrow_mut().tags = "#EXT-X-START:TIME-OFFSET=50".into();
        let mut d = s.open_reader(None);
        let mut r = s.reference();
        r.seek(r.start_us() + 2_000_000).unwrap();
        compare(d.read_packet().unwrap().unwrap(), &mut r);
    }
}

#[test]
fn seek_to_the_start_of_a_later_run() {
    for format in FORMATS {
        for extra in 0..12 {
            let s = Server::new(format);
            let mut p = s.0.borrow().all.clone();
            p.segments[5].discontinuity = true;
            p.segments[0].duration_secs += f64::from(extra) * 1e-6;
            let mut d = HlsDemuxer::open(s, HeapAllocator, Limits::default(), p).unwrap();
            let target = d.start_us() + 5_000_000 + i64::from(extra);
            let SeekOutcome::Done { landed_us } = d.seek(target).unwrap() else {
                panic!()
            };
            assert!(
                landed_us.abs_diff(target) < 100_000,
                "{format} {extra}: {landed_us} for {target}"
            );
        }
    }
}
mod tiny;
mod wrap;
