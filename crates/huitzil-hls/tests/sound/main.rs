// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet, TrackKind};
use huitzil_hls::*;
use std::{cell::RefCell, rc::Rc};

const FORMATS: [&str; 2] = ["fmp4", "mpegts"];
type Reader = HlsDemuxer<Server, HeapAllocator>;

#[derive(Default)]
struct State {
    requests: Vec<RequestKind>,
    guesses: Vec<(bool, RequestKind)>,
    fail: Option<(usize, IoError)>,
    /// Ticks by which fMP4 fragments start later than in the file.
    later: u64,
    next: Option<Vec<u8>>,
    /// Sent in full with every reload once `next` is gone, as by a server.
    current: Option<Vec<u8>>,
    reloads: usize,
}
#[derive(Default, Clone)]
struct Server(Rc<RefCell<State>>);
struct Bytes(Vec<u8>);
impl ByteSource for Bytes {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn read_at(&mut self, off: u64, b: &mut [u8]) -> Result<usize, IoError> {
        let rest = self.0.get(off as usize..).unwrap_or_default();
        let n = rest.len().min(b.len());
        b[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}
impl SegmentFetcher for Server {
    type Source = Bytes;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
        let mut s = self.0.borrow_mut();
        s.requests.push(req.kind);
        if s.fail.as_ref().is_some_and(|(n, _)| *n == s.requests.len()) {
            return Err(s.fail.take().unwrap().1);
        }
        let data = std::fs::read(req.uri)?;
        let (off, n) = req.byte_range.unwrap();
        let mut bytes = data[off as usize..(off + n) as usize].to_vec();
        if s.later > 0
            && let Some(i) = bytes.windows(4).position(|w| w == b"tfdt")
        {
            let time = bytes[i + 8..].first_chunk_mut::<8>().unwrap();
            *time = (u64::from_be_bytes(*time) + s.later).to_be_bytes();
        }
        Ok(Bytes(bytes))
    }
    fn upcoming_run(&mut self, init: Option<&SegmentRequest<'_>>, media: &SegmentRequest<'_>) {
        self.0
            .borrow_mut()
            .guesses
            .push((init.is_some(), media.kind));
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        let mut s = self.0.borrow_mut();
        s.reloads += 1;
        Ok(s.next.take().or_else(|| s.current.clone()))
    }
}
fn list(fmt: &str, part: &str) -> MediaPlaylist {
    let path = format!("tests/sound/{fmt}-{part}.m3u8");
    let Playlist::Media(list) = parse(&std::fs::read(&path).unwrap(), &path).unwrap() else {
        panic!()
    };
    list
}
fn sound(playlist: MediaPlaylist) -> SoundPlaylist {
    let Playlist::Multivariant(mut m)=parse(b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"main\",LANGUAGE=\"es\",URI=\"sound\"","master").unwrap() else {panic!()};
    SoundPlaylist {
        playlist,
        rendition: m.media.remove(0),
    }
}
fn open(
    v: &Server,
    a: &Server,
    video: MediaPlaylist,
    audio: MediaPlaylist,
    hint: Option<i64>,
) -> Result<Reader, Error> {
    let mut options = OpenOptions::default();
    options.start_time_us = hint;
    HlsDemuxer::open_with_sound(
        v.clone(),
        HeapAllocator,
        Limits::default(),
        video,
        options,
        a.clone(),
        sound(audio),
    )
}
fn pair(fmt: &str, hint: Option<i64>) -> Reader {
    open(
        &Server::default(),
        &Server::default(),
        list(fmt, "video"),
        list(fmt, "audio"),
        hint,
    )
    .unwrap()
}
fn reference(fmt: &str, hint: Option<i64>) -> Reader {
    let mut options = OpenOptions::default();
    options.start_time_us = hint;
    HlsDemuxer::open_with(
        Server::default(),
        HeapAllocator,
        Limits::default(),
        list(fmt, "both"),
        options,
    )
    .unwrap()
}
fn time(d: &Reader, p: &Packet) -> i64 {
    let tb = d
        .tracks()
        .iter()
        .find(|t| t.id == p.track_id)
        .unwrap()
        .time_base;
    p.dts.or(p.pts).unwrap() * i64::from(tb.num) * 1_000_000 / i64::from(tb.den)
}
#[derive(Default)]
struct Packets {
    data: [Vec<Packet>; 2],
    last: Option<i64>,
    backward: i64,
}
impl Packets {
    fn push(&mut self, d: &Reader, mut p: Packet) {
        let t = time(d, &p);
        if let Some(last) = self.last.replace(t) {
            self.backward = self.backward.max(last - t)
        }
        let i = d.tracks().iter().position(|t| t.id == p.track_id).unwrap();
        p.pos = 0;
        p.track_id = i as u32;
        self.data[i].push(p);
    }
    fn read(d: &mut Reader) -> Self {
        let mut out = Self::default();
        while let Some(p) = d.read_packet().unwrap() {
            out.push(d, p)
        }
        out
    }
    fn compare(&self, reference: &Self) {
        for (i, (a, b)) in self.data.iter().zip(&reference.data).enumerate() {
            for (j, (p, q)) in a.iter().zip(b).enumerate() {
                assert!(
                    p == q,
                    "track {i}, packet {j}: {:?} vs {:?}",
                    (p.pts, p.dts, p.duration, p.data.len()),
                    (q.pts, q.dts, q.duration, q.data.len())
                );
            }
            assert_eq!(a.len(), b.len(), "track {i}");
        }
        assert!(self.backward <= reference.backward);
    }
}
#[test]
fn sound_complete() {
    for fmt in FORMATS {
        for hint in [None, Some(0), Some(7_300_000), Some(35_000_000)] {
            let mut d = pair(fmt, hint);
            let mut r = reference(fmt, hint);
            assert_eq!(d.tracks().len(), 2);
            assert_eq!(d.tracks()[1].kind, TrackKind::Audio);
            assert_ne!(d.tracks()[0].id, d.tracks()[1].id);
            assert_eq!(d.start_us(), r.start_us());
            Packets::read(&mut d).compare(&Packets::read(&mut r));
        }
    }
}
#[test]
fn sound_seek() {
    for fmt in FORMATS {
        let mut d = pair(fmt, None);
        let mut r = reference(fmt, None);
        for offset in [
            0, 1_000_000, 8_320_000, 39_000_000, 2_999_999, 28_001_000, 4_000_000,
        ] {
            let target = r.start_us() + offset;
            if fmt == "mpegts" {
                // The multiplexed TS probe can fall back to an audio timestamp (D13).
                // Compare against the full decode from the expected video keyframe.
                let landing = r.start_us() + offset / 1_000_000 * 1_000_000;
                assert_eq!(
                    d.seek(target).unwrap(),
                    SeekOutcome::Done { landed_us: landing }
                );
                let mut expected = Packets::read(&mut reference(fmt, None));
                for track in &mut expected.data {
                    track.retain(|p| p.pts.unwrap() * 100 / 9 >= landing);
                }
                Packets::read(&mut d).compare(&expected);
                continue;
            }
            assert_eq!(
                d.seek(target).unwrap(),
                r.seek(target).unwrap(),
                "{fmt} {offset}"
            );
            Packets::read(&mut d).compare(&Packets::read(&mut r));
        }
    }
}
#[test]
fn sound_replaces_embedded_track() {
    for fmt in FORMATS {
        let mut d = open(
            &Server::default(),
            &Server::default(),
            list(fmt, "both"),
            list(fmt, "audio"),
            None,
        )
        .unwrap();
        assert_eq!(d.tracks().len(), 2);
        Packets::read(&mut d).compare(&Packets::read(&mut reference(fmt, None)));
    }
}

fn repeated(mut list: MediaPlaylist, count: usize) -> MediaPlaylist {
    let mut segments = vec![];
    for n in 0..11 {
        for (i, s) in list.segments[..count].iter().enumerate() {
            let mut s = s.clone();
            s.sequence = segments.len() as u64;
            s.discontinuity_sequence = n;
            s.discontinuity = n != 0 && i == 0;
            segments.push(s);
        }
    }
    list.segments = segments;
    list
}

#[test]
fn sound_breaks() {
    for fmt in FORMATS {
        for (nv, na) in [(3, 2), (6, 4), (4, 2), (2, 2)] {
            let mut d = open(
                &Server::default(),
                &Server::default(),
                repeated(list(fmt, "video"), nv),
                repeated(list(fmt, "audio"), na),
                None,
            )
            .unwrap();
            let all = Packets::read(&mut d);
            for (i, track) in all.data.iter().enumerate() {
                assert_eq!(track.len() % 11, 0);
                let step = d.tracks()[i].time_base.den as i64 * nv as i64;
                let first = track[0].pts.unwrap();
                for (n, run) in track.chunks(track.len() / 11).enumerate() {
                    assert_eq!(
                        run[0].pts.unwrap(),
                        first + n as i64 * step,
                        "{fmt} {nv} {i} {n}"
                    );
                }
            }
            if nv == 3 {
                for offset in [13, 2, 21, 6, 0] {
                    let target = d.start_us() + offset * 1_000_000;
                    assert_eq!(
                        d.seek(target).unwrap(),
                        SeekOutcome::Done { landed_us: target }
                    );
                    let got = Packets::read(&mut d);
                    let tb = d.tracks()[1].time_base.den as i64;
                    let want = all.data[1]
                        .iter()
                        .find(|p| p.pts.unwrap() * 1_000_000 / tb >= target)
                        .unwrap();
                    assert_eq!(got.data[1][0].pts, want.pts, "{fmt} {offset}");
                }
            }
        }
    }
}
#[test]
fn sound_lengths() {
    for fmt in FORMATS {
        for (nv, na) in [(20, 27), (40, 10)] {
            let mut v = list(fmt, "video");
            let mut a = list(fmt, "audio");
            v.segments.truncate(nv);
            a.segments.truncate(na);
            let mut d = open(&Server::default(), &Server::default(), v, a, None).unwrap();
            let got = Packets::read(&mut d);
            assert_eq!(got.data[0].len(), nv * 4);
            assert_eq!(got.data[1].len(), if na == 27 { 626 } else { 235 });
        }
    }
}
mod errors;
mod landing;
mod live;

#[test]
fn sound_hints() {
    for fmt in FORMATS {
        let a = Server::default();
        let mut d = open(
            &Server::default(),
            &a,
            list(fmt, "video"),
            list(fmt, "audio"),
            Some(7_000_000),
        )
        .unwrap();
        let n = a.0.borrow().requests.len();
        assert_eq!(
            a.0.borrow().guesses,
            [(fmt == "fmp4", RequestKind::Media { sequence: 4 })]
        );
        d.seek(d.start_us() + 7_000_000).unwrap();
        assert_eq!(n, a.0.borrow().requests.len());
        d.seek(d.start_us() + 18_500_000).unwrap();
        assert_eq!(a.0.borrow().guesses.len(), 2);
    }
}
