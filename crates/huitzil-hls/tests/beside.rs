// SPDX-License-Identifier: MPL-2.0
//! HLS-D52: the sound of a segment that keeps it far behind the pictures is fetched beside the segment.
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};
use huitzil_hls::*;
use std::{cell::RefCell, collections::HashMap, rc::Rc};
#[path = "support/far_sound.rs"]
mod far_sound;
use far_sound::far_sound;

const FAR: usize = 600 << 10;
type Files = Rc<HashMap<String, Vec<u8>>>;

struct Bytes(Vec<u8>);
impl ByteSource for Bytes {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let rest = self.0.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

/// A host that gets `step` bytes of such a part between two packets, and loses it after `most`.
struct Host {
    files: Files,
    step: usize,
    most: usize,
    /// Part and place of what it still has to hand over.
    part: Option<(Vec<u8>, usize)>,
    log: Rc<RefCell<Vec<String>>>,
}
impl Host {
    fn bytes(&self, req: &SegmentRequest<'_>) -> Vec<u8> {
        let all = &self.files[req.uri];
        match req.byte_range {
            Some((at, len)) => all[at as usize..(at + len) as usize].to_vec(),
            None => all.clone(),
        }
    }
}
impl SegmentFetcher for Host {
    type Source = Bytes;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
        self.log.borrow_mut().push(req.uri.into());
        Ok(Bytes(self.bytes(req)))
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        self.log.borrow_mut().push(format!("next {}", req.uri));
    }
    fn beside(&mut self, req: Option<&SegmentRequest<'_>>) -> bool {
        let what = match req {
            Some(r) => format!("sound {} {:?}", r.uri, r.byte_range.unwrap()),
            None => "enough".into(),
        };
        self.log.borrow_mut().push(what);
        self.part = req.map(|r| (self.bytes(r), 0));
        self.part.is_some() && self.most > 0
    }
    fn take_beside(&mut self, out: &mut Vec<u8>) -> bool {
        let (part, at) = self.part.as_mut().unwrap();
        let end = (*at + self.step).min(part.len()).min(self.most);
        out.extend_from_slice(&part[*at..end]);
        *at = end;
        end < part.len().min(self.most)
    }
}

struct Film {
    files: Files,
    list: MediaPlaylist,
    /// `sound seg0.m4s (from, length)`
    sound: Vec<String>,
}
fn film(name: &str, gap: usize) -> Film {
    let dir = format!("tests/fixtures/{name}");
    let mut files = HashMap::new();
    let mut sound = vec![String::new(); 3];
    for f in std::fs::read_dir(dir).unwrap() {
        let f = f.unwrap();
        let (name, mut bytes) = (f.file_name(), std::fs::read(f.path()).unwrap());
        let name = name.to_str().unwrap();
        if gap > 0 && name.ends_with(".m4s") {
            let at;
            (bytes, at) = far_sound(&bytes, gap);
            let n: usize = name[3..4].parse().unwrap();
            sound[n] = format!("sound {name} {:?}", (at.start, at.len()));
        }
        files.insert(name.into(), bytes);
    }
    let Ok(Playlist::Media(list)) = parse(&files["index.m3u8"], "index.m3u8") else {
        panic!()
    };
    Film {
        files: Rc::new(files),
        list,
        sound,
    }
}
type Demuxer = HlsDemuxer<Host, HeapAllocator>;
impl Film {
    fn open(&self, step: usize, most: usize) -> (Demuxer, Rc<RefCell<Vec<String>>>) {
        let log = Rc::new(RefCell::new(Vec::new()));
        let host = Host {
            files: self.files.clone(),
            step,
            most,
            part: None,
            log: log.clone(),
        };
        let d = HlsDemuxer::open(host, HeapAllocator, Limits::default(), self.list.clone());
        (d.unwrap(), log)
    }
}
fn rest(d: &mut Demuxer) -> [Vec<Packet>; 2] {
    let mut all = [Vec::new(), Vec::new()];
    while let Some(p) = d.read_packet().unwrap() {
        all[usize::from(p.track_id != 1)].push(p);
    }
    assert!(d.take_diagnostics().is_empty());
    all
}

#[test]
fn the_same_film_with_or_without() {
    let film = film("fmp4_vod", FAR);
    for target in [
        None,
        Some(0),
        Some(2_500_000),
        Some(3_900_000),
        Some(5_900_000),
    ] {
        let play = |step, most| {
            let (mut d, log) = film.open(step, most);
            let landed = target.map(|t| format!("{:?}", d.seek(t).unwrap()));
            (landed, rest(&mut d), log.take())
        };
        let plain = play(0, 0);
        assert!(plain.1.iter().all(|t| t.len() > 5));
        for step in [1, 300, usize::MAX / 2] {
            for most in [1, 2_000, usize::MAX] {
                let (landed, packets, log) = play(step, most);
                assert!(
                    (&landed, &packets) == (&plain.0, &plain.1),
                    "{target:?} {step} {most}"
                );
                assert!(log.iter().any(|l| l.starts_with("sound")), "{log:?}");
            }
        }
    }
}

#[test]
fn asks_for_it_once_and_first() {
    let film = film("fmp4_vod", FAR);
    let (mut d, log) = film.open(usize::MAX / 2, usize::MAX);
    let first = [
        d.read_packet().unwrap().unwrap(),
        d.read_packet().unwrap().unwrap(),
    ];
    assert_ne!(first[0].track_id, first[1].track_id);
    let seen = log.take();
    assert_eq!(
        seen,
        [
            "init.mp4",
            "next seg0.m4s",
            "seg0.m4s",
            &film.sound[0],
            "enough",
            "next seg1.m4s"
        ]
    );
    // By the second segment there is enough film.
    rest(&mut d);
    assert!(!log.take().iter().any(|l| l.starts_with("sound")));
    // The place is near the end of the second segment, so the third one's sound is needed soon as well.
    d.seek(3_990_000).unwrap();
    rest(&mut d);
    let seen: Vec<_> = log
        .take()
        .into_iter()
        .filter(|l| l.starts_with("sound"))
        .collect();
    assert!(seen.starts_with(&[film.sound[1].clone()]), "{seen:?}");
    assert!(seen.len() <= 2, "{seen:?}");
}

/// A seek leaves it, and what it still has to say is for nobody.
#[test]
fn a_seek_ends_it() {
    let film = film("fmp4_vod", FAR);
    let (mut d, log) = film.open(100, usize::MAX);
    for _ in 0..3 {
        d.read_packet().unwrap().unwrap();
    }
    assert!(!log.borrow().contains(&"enough".into()));
    log.take();
    d.seek(4_500_000).unwrap();
    let seen = log.take();
    assert_eq!(seen[0], "enough", "{seen:?}");
    let here = rest(&mut d);
    let (mut d, _) = film.open(0, 0);
    d.seek(4_500_000).unwrap();
    assert!(here == rest(&mut d));
}

#[test]
fn only_where_it_helps() {
    for (name, gap) in [
        ("fmp4_vod", 0),
        ("fmp4_vod", 400 << 10),
        ("ts_vod", 0),
        ("byterange", 0),
    ] {
        let (mut d, log) = film(name, gap).open(0, 0);
        rest(&mut d);
        assert!(
            !log.borrow().iter().any(|l| l.starts_with("sound")),
            "{name} {gap}"
        );
    }
}

/// Segments that are parts of a file count from where they begin in it.
#[test]
fn inside_a_larger_file() {
    let mut film = film("fmp4_vod", FAR);
    let mut all = vec![0; 1_000];
    for s in &mut film.list.segments {
        let bytes = &film.files[&s.uri];
        s.byte_range = Some((all.len() as u64, bytes.len() as u64));
        s.uri = "all.mp4".into();
        all.extend(bytes);
    }
    Rc::get_mut(&mut film.files)
        .unwrap()
        .insert("all.mp4".into(), all);
    let (mut with, log) = film.open(usize::MAX / 2, usize::MAX);
    let (mut without, _) = film.open(0, 0);
    assert!(rest(&mut with) == rest(&mut without));
    assert!(log.borrow().iter().any(|l| l.starts_with("sound all.mp4")));
}
