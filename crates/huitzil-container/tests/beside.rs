// SPDX-License-Identifier: MPL-2.0
//! MP4-D64: the sound of a fragment may come from elsewhere before the source gets there.
#![cfg(feature = "isobmff")]
use huitzil_container::isobmff::Mp4Demuxer;
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};
use std::{cell::Cell, ops::Range, rc::Rc};
#[path = "../../huitzil-hls/tests/support/far_sound.rs"]
mod far_sound;
use far_sound::far_sound;

const GAP: usize = 300_000;

struct Source {
    data: Rc<Vec<u8>>,
    seekable: bool,
    /// How far it was read.
    read: Rc<Cell<u64>>,
    /// The read that reaches this place fails once.
    fails: Rc<Cell<u64>>,
}
impl ByteSource for Source {
    fn size(&self) -> Option<u64> {
        self.seekable.then_some(self.data.len() as u64)
    }
    fn seekable(&self) -> bool {
        self.seekable
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let rest = self.data.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len()).min(8_192);
        if offset + n as u64 >= self.fails.get() {
            self.fails.set(u64::MAX);
            return Err(IoError::Interrupted);
        }
        buf[..n].copy_from_slice(&rest[..n]);
        self.read.set(self.read.get().max(offset + n as u64));
        Ok(n)
    }
}

struct Film {
    data: Rc<Vec<u8>>,
    sound: Vec<Range<usize>>,
    damaged: bool,
}
/// Two segments behind their setup.
fn film(gap: usize) -> Film {
    let file = |name| std::fs::read(format!("../huitzil-hls/tests/fixtures/fmp4_vod/{name}"));
    let (mut data, mut sound) = (file("init.mp4").unwrap(), Vec::new());
    for name in ["seg0.m4s", "seg1.m4s"] {
        let (bytes, at) = far_sound(&file(name).unwrap(), gap);
        sound.push(at.start + data.len()..at.end + data.len());
        data.extend(bytes);
    }
    let data = Rc::new(data);
    Film {
        data,
        sound,
        damaged: false,
    }
}
type Demuxer = Mp4Demuxer<Source, HeapAllocator>;
impl Film {
    fn open(&self, seekable: bool) -> (Demuxer, Rc<Cell<u64>>, Rc<Cell<u64>>) {
        let (read, fails) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(u64::MAX)));
        let source = Source {
            data: self.data.clone(),
            seekable,
            read: read.clone(),
            fails: fails.clone(),
        };
        let d = Mp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();
        (d, read, fails)
    }
    fn plain(&self) -> [Vec<Packet>; 2] {
        let (mut d, ..) = self.open(false);
        by_track(std::iter::from_fn(|| d.read_packet().unwrap()))
    }
}
fn by_track(packets: impl Iterator<Item = Packet>) -> [Vec<Packet>; 2] {
    let mut all = [Vec::new(), Vec::new()];
    packets.for_each(|p| all[p.track_id as usize - 1].push(p));
    all
}

/// Hands over `step` bytes before each packet, up to `most` of each fragment.
fn beside(film: &Film, step: usize, most: usize, fail: Option<u64>) -> Vec<Packet> {
    let (mut d, _, fails) = film.open(false);
    fails.set(fail.unwrap_or(u64::MAX));
    let (mut packets, mut next) = (Vec::new(), None);
    loop {
        if let Some(r) = d.sound_behind() {
            assert!(film.sound.contains(&(r.start as usize..r.end as usize)));
            next =
                Some(r.start as usize..(r.start as usize).saturating_add(most).min(r.end as usize));
        }
        if let Some(r) = &mut next {
            let end = r.start.saturating_add(step).min(r.end);
            if !d
                .add_beside(r.start as u64, &film.data[r.start..end])
                .unwrap()
                || end == r.end
            {
                next = None;
            } else {
                r.start = end;
            }
        }
        match d.read_packet() {
            Ok(Some(p)) => packets.push(p),
            Ok(None) => break,
            Err(_) => assert!(fail.is_some()),
        }
    }
    assert!(film.damaged || d.take_diagnostics().is_empty());
    packets
}

#[test]
fn the_same_packets_in_the_order_of_time() {
    let film = film(GAP);
    let plain = film.plain();
    assert!(plain.iter().all(|t| t.len() > 50));
    let packets = beside(&film, usize::MAX, usize::MAX, None);
    // Ticks of 1/15360 and 1/44100 s. Until now all pictures of a segment came first.
    let time = |p: &Packet| {
        let rate = if p.track_id == 1 { 15_360.0 } else { 44_100.0 };
        p.dts.unwrap() as f64 / rate
    };
    let mut latest = [0.0; 2];
    for p in &packets {
        latest[p.track_id as usize - 1] = time(p);
        assert!(
            (latest[0] - latest[1]).abs() < 0.2,
            "{latest:?} at {}",
            p.pos
        );
    }
    assert_eq!(by_track(packets.into_iter()), plain);
}
#[test]
fn however_much_comes_in_time() {
    let film = film(GAP);
    let plain = film.plain();
    for step in [1, 100, 1_000, 8_000] {
        for most in [0, 1, 500, 3_000, usize::MAX] {
            let packets = beside(&film, step, most, None);
            assert_eq!(by_track(packets.into_iter()), plain, "{step} {most}");
        }
    }
}

#[test]
fn a_read_that_fails_goes_on() {
    let film = film(GAP);
    let plain = film.plain();
    for r in &film.sound {
        for fail in [
            r.start - GAP - 1_000,
            r.start - 1_000,
            r.start,
            r.end - 100,
            r.end,
        ] {
            for most in [3_000, usize::MAX] {
                let packets = beside(&film, usize::MAX, most, Some(fail as u64));
                assert_eq!(by_track(packets.into_iter()), plain, "{fail} {most}");
            }
        }
    }
}

/// The next fragment begins behind the last sample then, also if that came from elsewhere.
#[test]
fn a_fragment_that_claims_too_much_costs_no_other() {
    for too_much in [8, 1_000, 2_000_000] {
        let mut film = film(GAP);
        let data = Rc::get_mut(&mut film.data).unwrap();
        let at = data.windows(4).position(|w| w == b"mdat").unwrap() - 4;
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
        data[at..at + 4].copy_from_slice(&(size + too_much).to_be_bytes());
        let plain = film.plain();
        assert!(plain[0].len() > 50);
        film.damaged = true;
        let packets = beside(&film, usize::MAX, usize::MAX, None);
        assert!(by_track(packets.into_iter()) == plain, "{too_much}");
    }
}

#[test]
fn sound_is_there_before_the_source_is() {
    let film = film(GAP);
    let (mut d, read, _) = film.open(false);
    assert_eq!(d.read_packet().unwrap().unwrap().track_id, 1);
    let r = d.sound_behind().unwrap();
    assert_eq!(d.sound_behind(), None, "says so once");
    let bytes = &film.data[r.start as usize..r.end as usize];
    assert!(d.add_beside(r.start, bytes).unwrap());
    assert!(!d.add_beside(r.start, bytes).unwrap(), "not in order");
    while d.read_packet().unwrap().unwrap().track_id == 1 {}
    assert!(read.get() < r.start, "{} {r:?}", read.get());
    // Too late for the next fragment.
    assert!(!d.add_beside(r.end, bytes).unwrap());
}

#[test]
fn only_if_all_of_it_lies_behind() {
    let far = film(GAP);
    let (mut d, ..) = far.open(true);
    d.read_packet().unwrap().unwrap();
    assert_eq!(d.sound_behind(), None, "this source can seek by itself");
    // Each track has fragments of its own here.
    let data = std::fs::read("tests/fixtures/separate_moofs.mp4").unwrap();
    let apart = Film {
        data: Rc::new(data),
        sound: Vec::new(),
        damaged: false,
    };
    let (mut d, ..) = apart.open(false);
    while d.read_packet().unwrap().is_some() {
        assert_eq!(d.sound_behind(), None);
    }
}
