// SPDX-License-Identifier: MPL-2.0
//! Subtitles that began before the landing of a skip and are still on the screen there (MKV-D54).
use super::*;

const TEXT: u8 = 2;
const PGS: u8 = 3;
const DVB: u8 = 4;
const PICTURES: u64 = 200;
/// The picture that the skips here land at, in milliseconds.
const LANDING: u64 = 80_000;

#[derive(Clone)]
struct Line {
    track: u8,
    time: u64,
    data: Vec<u8>,
    lasts: Option<u64>,
    /// Whether the cue tells how long it lasts.
    told: bool,
}

fn text(time: u64, lasts: u64, data: &str) -> Line {
    Line {
        track: TEXT,
        time,
        data: data.into(),
        lasts: Some(lasts),
        told: true,
    }
}

fn picture(track: u8, time: u64, data: Vec<u8>) -> Line {
    Line {
        track,
        time,
        data,
        lasts: None,
        told: false,
    }
}

/// A display set of PGS with this state and this many objects.
fn pgs(time: u64, state: u8, objects: u8) -> Line {
    let mut data = vec![0x16, 0, 11, 7, 128, 4, 56, 16, 0, 1, state, 0, 0, objects];
    data.resize(20_000, time as u8);
    picture(PGS, time, data)
}

/// A page of DVB with this state and one region.
fn dvb(time: u64, state: u8) -> Line {
    let mut data = vec![15, 0x14, 0, 1, 0, 1, 0];
    data.extend([15, 0x10, 0, 1, 0, 8, 5, state << 2, 0, 0, 0, 0, 0, 0]);
    data.extend(time.to_be_bytes());
    picture(DVB, time, data)
}

/// A film of 100 seconds with a keyframe every half second, all in memory. A cluster begins with
/// its keyframe unless `late` is set. The places in the cues are wrong by `off`.
#[derive(Default)]
struct Script {
    lines: Vec<Line>,
    late: bool,
    off: u64,
    /// Lines of another track that only fill the cues.
    others: u64,
}

impl Script {
    fn film(&self) -> Arc<Film> {
        let mut clusters = Vec::new();
        let mut cues = Vec::new();
        for i in 0..PICTURES {
            let start = i * STEP;
            let mut body = uint(0xe7, start);
            let mut key = vec![0x81, 0, 0, 0x80];
            key.resize(30_000, i as u8);
            let key = element(0xa3, &key);
            let here = |l: &&Line| (start..start + STEP).contains(&l.time);
            let mut blocks: Vec<_> = self.lines.iter().filter(here).map(block(start)).collect();
            blocks.insert(
                if self.late { blocks.len() } else { 0 },
                (start, 1, key, None),
            );
            for (time, track, bytes, lasts) in blocks {
                cues.push((time, track, clusters.len() as u64, body.len() as u64, lasts));
                body.extend(bytes);
            }
            for _ in 0..self.others / PICTURES {
                cues.push((start, 9, clusters.len() as u64, 0, None));
            }
            // Nothing tells how long the header of a cluster is.
            clusters.extend(0x1f43_b675_u32.to_be_bytes());
            let size = (body.len() as u64).to_be_bytes();
            let bytes = 3 + i as usize % 6;
            clusters.push(1 << (8 - bytes) | size[8 - bytes]);
            clusters.extend(&size[9 - bytes..]);
            clusters.extend(body);
        }
        let seconds = element(0x4489, &((PICTURES * STEP) as f64).to_be_bytes());
        let info = element(0x1549_a966, &[uint(0x2ad7b1, 1_000_000), seconds].concat());
        let tracks = [
            track(1, 1, "V_VP9"),
            track(TEXT.into(), 17, "S_TEXT/UTF8"),
            track(PGS.into(), 17, "S_HDMV/PGS"),
            track(DVB.into(), 17, "S_DVBSUB"),
        ];
        let tracks = element(0x1654_ae6b, &tracks.concat());
        let list = |at: usize| seek_head(&[(CUES, at as u64)]);
        let first = list(0).len() + info.len() + tracks.len();
        let point = |&(time, track, cluster, place, lasts): &(u64, u8, u64, u64, Option<u64>)| {
            let mut at = uint(0xf7, track.into());
            at.extend(uint(0xf1, first as u64 + cluster));
            let off = if track == 1 { 0 } else { self.off };
            at.extend(uint(0xf0, place + off));
            at.extend(lasts.map(|n| uint(0xb2, n)).unwrap_or_default());
            element(0xbb, &[uint(0xb3, time), element(0xb7, &at)].concat())
        };
        let points: Vec<_> = cues.iter().map(point).collect();
        let list = list(first + clusters.len());
        let last = element(CUES, &points.concat());
        let segment = [list, info, tracks, clusters, last].concat();
        let mut front = element(0x1a45_dfa3, &element(0x4282, b"matroska"));
        front.extend(element(0x1853_8067, &segment));
        Arc::new(Film {
            cues: (front.len() - points.concat().len()) as u64..front.len() as u64,
            front,
            clusters: 0,
            end: Vec::new(),
        })
    }
}

type Block = (u64, u8, Vec<u8>, Option<u64>);

fn block(start: u64) -> impl Fn(&Line) -> Block {
    move |l| {
        let mut body = vec![0x80 | l.track];
        body.extend(((l.time - start) as i16).to_be_bytes());
        body.push(0);
        body.extend(&l.data);
        let bytes = match l.lasts {
            Some(n) => element(0xa0, &[element(0xa1, &body), uint(0x9b, n)].concat()),
            None => element(0xa3, &body),
        };
        (l.time, l.track, bytes, l.lasts.filter(|_| l.told))
    }
}

/// Track, time and length of a packet, and how its data ends.
type Seen = (u8, u64, u64, Vec<u8>);

fn seen(d: &mut Demuxer) -> Option<Seen> {
    let p = d.read_packet().unwrap()?;
    let data = p.data.as_slice();
    let end = data[data.len().saturating_sub(8)..].to_vec();
    Some((p.track_id as u8, p.pts? as u64, p.duration as u64, end))
}

fn all(d: &mut Demuxer) -> Vec<Seen> {
    std::iter::from_fn(|| seen(d)).collect()
}

fn shown(l: &Line) -> Seen {
    let end = l.data[l.data.len().saturating_sub(8)..].to_vec();
    (l.track, l.time, l.lasts.unwrap_or(0), end)
}

fn at_hand(film: &Arc<Film>) -> Distant {
    Distant::new(film.clone(), SPEED, (film.size(), 0))
}

/// Skips to the landing with and without the earlier subtitles. Returns what comes only with them,
/// which all has to follow the first picture.
fn earlier(script: &Script) -> Vec<Seen> {
    let film = script.film();
    let mut found = Vec::new();
    for by_index in [false, true] {
        let run = |ids: Vec<u32>| {
            let mut d = open(&at_hand(&film), None);
            d.deliver_earlier_subtitles(ids);
            let time = LANDING as i64 * 1000 + 123_456;
            let outcome = if by_index {
                d.seek_by_index(time)
            } else {
                d.seek(time)
            };
            let landed_us = LANDING as i64 * 1000;
            assert_eq!(outcome.unwrap(), SeekOutcome::Done { landed_us });
            all(&mut d)
        };
        let without = run(vec![]);
        let mut with = run(vec![TEXT.into(), PGS.into(), DVB.into()]);
        assert_eq!(with[0], without[0]);
        found = with.drain(1..=with.len() - without.len()).collect();
        assert_eq!(with, without);
    }
    found
}

#[test]
fn lines_that_are_still_on_the_screen() {
    let long = text(20_300, 70_000, "a sign");
    let first = text(78_700, 3000, "- Who is it?");
    let second = text(78_700, 4000, "- It's me.");
    let gone = text(77_000, 3000, "over");
    let next = text(80_100, 1000, "next");
    let script = |late, lines: &[&Line]| Script {
        lines: lines.iter().map(|&l| l.clone()).collect(),
        late,
        ..Default::default()
    };
    for late in [false, true] {
        let script = script(late, &[&long, &gone, &first, &second, &next]);
        assert_eq!(earlier(&script), [&long, &first, &second].map(shown));
    }
    // It begins with the picture, and its block comes before it or after it.
    let same = text(LANDING, 1000, "now");
    assert_eq!(earlier(&script(false, &[&same])), []);
    assert_eq!(earlier(&script(true, &[&same])), [shown(&same)]);
}

#[test]
fn cues_without_durations() {
    let untold = |time, lasts, data| Line {
        told: false,
        ..text(time, lasts, data)
    };
    let script = |lines: &[Line]| Script {
        lines: lines.to_vec(),
        ..Default::default()
    };
    // The last one can still be there, the one before it is taken to be gone.
    let lines = [untold(70_000, 20_000, "old"), untold(78_000, 5000, "here")];
    assert_eq!(earlier(&script(&lines)), [shown(&lines[1])]);
    // The block says that it has ended.
    assert_eq!(earlier(&script(&[untold(78_000, 2000, "gone")])), []);
    assert_eq!(earlier(&script(&[untold(19_000, 70_000, "too old")])), []);
}

#[test]
fn pictures_that_change_what_others_show() {
    let script = |lines: &[Line]| Script {
        lines: lines.to_vec(),
        ..Default::default()
    };
    let before = pgs(70_000, 0x80, 1);
    let whole = pgs(77_000, 0x80, 2);
    let change = pgs(78_000, 0, 1);
    let clear = pgs(79_000, 0, 0);
    let last = |lines: &[&Line]| lines.iter().map(|&l| shown(l)).collect::<Vec<_>>();
    let lines = [before.clone(), whole.clone()];
    assert_eq!(earlier(&script(&lines)), last(&[&whole]));
    let lines = [before.clone(), whole.clone(), change.clone()];
    assert_eq!(earlier(&script(&lines)), last(&[&whole, &change]));
    let lines = [before, whole, change, clear.clone()];
    assert_eq!(earlier(&script(&lines)), last(&[&clear]));

    let pages: Vec<_> = (0..30)
        .map(|i| dvb(65_000 + i * 400, u8::from(i % 12 == 1)))
        .collect();
    let expected: Vec<_> = pages[25..].iter().map(shown).collect();
    assert_eq!(earlier(&script(&pages)), expected);
}

#[test]
fn only_the_last_of_very_many() {
    let lines: Vec<_> = (0..100)
        .map(|i| text(70_000 + i, 20_000, &format!("{i:3}")))
        .collect();
    let expected: Vec<_> = lines[68..].iter().map(shown).collect();
    assert_eq!(
        earlier(&Script {
            lines,
            ..Default::default()
        }),
        expected
    );
}

/// Only a part of long cues is read for the first skip.
#[test]
fn a_part_of_long_cues() {
    let line = text(78_700, 3000, "still here");
    let film = Script {
        lines: vec![line.clone()],
        others: 1000,
        ..Default::default()
    };
    let film = film.film();
    let source = Distant::new(film.clone(), SPEED, (64 * KIB, 0));
    let mut d = open(&source, None);
    d.deliver_earlier_subtitles(vec![TEXT.into()]);
    d.seek(LANDING as i64 * 1000).unwrap();
    let reads = source.line.lock().unwrap().reads.clone();
    let of_cues = reads.iter().filter(|r| film.cues.contains(&r.start));
    let read: u64 = of_cues.map(|r| r.end - r.start).sum();
    assert!(0 < read && read <= 32 * KIB, "{reads:?}");
    assert!(all(&mut d).contains(&shown(&line)));
}

/// The film must neither come later because of them nor be loaded twice.
#[test]
fn the_picture_does_not_wait() {
    let line = text(70_200, 13_000, "still here");
    let next = text(80_700, 1000, "next");
    let film = Script {
        lines: vec![line.clone(), next.clone()],
        ..Default::default()
    }
    .film();
    let run = |ids: Vec<u32>| {
        let source = Distant::new(film.clone(), SPEED / 8, (128 * KIB, 0));
        let mut d = open(&source, None);
        d.deliver_earlier_subtitles(ids);
        d.seek_by_index(LANDING as i64 * 1000).unwrap();
        let reads = source.line.lock().unwrap().reads.len();
        let packets: Vec<_> = (0..12)
            .map(|_| (seen(&mut d).unwrap(), source.now()))
            .collect();
        let line = source.line.lock().unwrap();
        let mut film: Vec<_> = line.reads[reads..].to_vec();
        film.sort_by_key(|r| r.start);
        assert!(film.windows(2).all(|r| r[0].end <= r[1].start), "{film:?}");
        packets
    };
    let without = run(vec![]);
    let with = run(vec![TEXT.into()]);
    let pictures = |all: &[(Seen, f64)]| {
        all.iter()
            .filter(|p| p.0.0 == 1)
            .map(|p| p.1)
            .collect::<Vec<_>>()
    };
    let (a, b) = (pictures(&without), pictures(&with));
    assert_eq!(a[0], b[0]);
    assert!(
        a.iter().zip(&b).all(|(a, b)| b - a < 0.2),
        "{a:.2?} {b:.2?}"
    );
    let at = |l: &Line| with.iter().position(|p| p.0 == shown(l)).unwrap();
    assert!(0 < at(&line) && at(&line) < at(&next), "{with:?}");
}

/// Nothing says when they have arrived. The film waits after a second at the latest.
#[test]
fn a_source_that_never_says_it_is_there() {
    struct Silent(Distant);
    impl huitzil_core::ByteSource for Silent {
        fn read_at(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.0.read_at(at, buf)
        }
        fn size(&self) -> Option<u64> {
            self.0.size()
        }
        fn seekable(&self) -> bool {
            true
        }
        fn resident(&self, _: u64, _: u64) -> bool {
            false
        }
    }
    let line = text(78_700, 30_000, "still here");
    let film = Script {
        lines: vec![line.clone()],
        ..Default::default()
    }
    .film();
    let source = Silent(at_hand(&film));
    let mut d = AnyDemuxer::open("mkv", source, HeapAllocator, Limits::default()).unwrap();
    d.deliver_earlier_subtitles(vec![TEXT.into()]);
    d.seek(LANDING as i64 * 1000).unwrap();
    let packets = std::iter::from_fn(|| d.read_packet().unwrap());
    let tracks: Vec<_> = packets.take(5).map(|p| p.track_id).collect();
    assert_eq!(tracks, [1, 1, 2, 1, 1]);
}

#[test]
fn cues_with_wrong_places() {
    let lines = vec![text(78_700, 3000, "still here"), pgs(79_000, 0x80, 1)];
    for off in [9, 1 << 31] {
        let script = Script {
            lines: lines.clone(),
            off,
            ..Default::default()
        };
        assert_eq!(earlier(&script), []);
        let mut d = open(&at_hand(&script.film()), None);
        d.deliver_earlier_subtitles(vec![TEXT.into(), PGS.into()]);
        d.seek(LANDING as i64 * 1000).unwrap();
        while d.read_packet().unwrap().is_some() {}
        let rules: Vec<_> = d
            .take_diagnostics()
            .iter()
            .map(|d| (d.rule, d.track))
            .collect();
        assert_eq!(rules, [("MKV-D54", Some(2)), ("MKV-D54", Some(3))]);
    }
}

/// An interrupted read can be repeated. After any other failure the film goes on without them.
#[test]
fn failed_reads() {
    let lines = vec![text(70_200, 13_000, "one"), text(78_700, 3000, "two")];
    let film = Script {
        lines,
        ..Default::default()
    }
    .film();
    let run = |fail: Option<(usize, IoError)>| {
        let source = at_hand(&film);
        let mut d = open(&source, None);
        d.deliver_earlier_subtitles(vec![TEXT.into()]);
        d.seek(LANDING as i64 * 1000).unwrap();
        let mut packets = vec![seen(&mut d).unwrap()];
        let mut line = source.line.lock().unwrap();
        line.fail = fail.map(|(n, e)| (line.reads.len() + n, e));
        drop(line);
        let mut failures = 0;
        for _ in 0..60 {
            match d.read_packet() {
                Ok(Some(p)) => {
                    let data = p.data.as_slice();
                    let end = data[data.len().saturating_sub(8)..].to_vec();
                    packets.push((
                        p.track_id as u8,
                        p.pts.unwrap() as u64,
                        p.duration as u64,
                        end,
                    ));
                }
                Ok(None) => break,
                Err(_) => failures += 1,
            }
        }
        (packets, failures)
    };
    let (expected, _) = run(None);
    assert_eq!(expected.iter().filter(|p| p.0 == TEXT).count(), 2);
    for n in 0..4 {
        assert_eq!(
            run(Some((n, IoError::Interrupted))),
            (expected.clone(), 1),
            "{n}"
        );
    }
    let (packets, failures) = run(Some((1, IoError::UnexpectedEof)));
    assert_eq!((packets.len(), failures), (expected.len() - 1, 0));
}

/// A second skip forgets what the first one was still waiting for, and the start of the film has
/// nothing before it.
#[test]
fn skips_in_a_row() {
    let line = text(70_200, 13_000, "still here");
    let film = Script {
        lines: vec![line.clone()],
        ..Default::default()
    }
    .film();
    let mut d = open(&at_hand(&film), None);
    d.deliver_earlier_subtitles(vec![TEXT.into()]);
    d.seek(LANDING as i64 * 1000).unwrap();
    seen(&mut d).unwrap();
    d.seek(90_000_000).unwrap();
    assert!(!all(&mut d).contains(&shown(&line)));
    d.seek(0).unwrap();
    let packets = all(&mut d);
    assert_eq!(packets.iter().filter(|p| **p == shown(&line)).count(), 1);
    assert_eq!(packets.len() as u64, PICTURES + 1);
}
