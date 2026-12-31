// SPDX-License-Identifier: MPL-2.0
//! How many round trips to a distant server it takes until a Matroska film is open and until its
//! first picture is there (MKV-D47 to MKV-D50).
#![cfg(feature = "matroska")]
#![forbid(unsafe_code)]

mod by_index;
mod earlier_subtitles;
mod film;

use film::*;
use huitzil_container::{
    SeekOutcome,
    any::{AnyDemuxer, Error, OpenOptions},
};
use huitzil_core::{HeapAllocator, IoError, Limits, TransportHint};
use std::sync::Arc;

type Demuxer = AnyDemuxer<Distant, HeapAllocator>;

fn open(source: &Distant, start_time_us: Option<i64>) -> Demuxer {
    let mut options = OpenOptions::default();
    options.start_time_us = start_time_us;
    try_open(source, &options).unwrap()
}

fn try_open(source: &Distant, options: &OpenOptions) -> Result<Demuxer, Error> {
    AnyDemuxer::open_with(
        "mkv",
        source.clone(),
        HeapAllocator,
        Limits::default(),
        options,
    )
}

/// 100 Mbit/s at 130 ms, and what the reader asks for before it knows the file.
const SPEED: u64 = 1536 * KIB;
const OPENING: (u64, u64) = (640 * KIB, 256 * KIB);

/// When the film is open, and when its first picture is there.
fn trips(film: &Arc<Film>, opening: (u64, u64), hint: bool, seek: Option<i64>) -> [f64; 2] {
    let source = Distant::new(film.clone(), SPEED, opening);
    let mut d = open(&source, seek.filter(|_| hint));
    let opened = source.now();
    if let Some(time) = seek {
        let step = STEP as i64 * 1000;
        let landed_us = time / step * step;
        assert_eq!(d.seek(time).unwrap(), SeekOutcome::Done { landed_us });
    }
    while d.read_packet().unwrap().unwrap().track_id != 1 {}
    [opened, source.now()]
}

/// Compares the first picture of a start, a skip after it and a resume with the `most` trips that
/// they may take. In comments: before MKV-D47. `opening` stands for what the reader
/// asks for before it knows the file, which is less on a slow line.
fn limits(layout: Layout, most: [[f64; 3]; 2]) {
    let film = Arc::new(Film::new(&layout));
    let time = film.clusters as i64 * STEP as i64 * 600 + 123_456;
    for (opening, most) in [OPENING, (128 * KIB, 0)].into_iter().zip(most) {
        let start = trips(&film, opening, false, None);
        let skip = trips(&film, opening, false, Some(time));
        let resume = trips(&film, opening, true, Some(time));
        eprintln!("start {start:4.1?} skip {skip:4.1?} resume {resume:4.1?}");
        let trips = [start[1], skip[1], resume[1]];
        assert!(
            trips.iter().zip(most).all(|(&t, most)| t <= most),
            "{trips:?} {most:?}"
        );
    }
}

fn long(cue_bytes: u64) -> Layout {
    Layout {
        cue_bytes: cue_bytes * KIB,
        ..Default::default()
    }
}

#[test]
fn cues_of_100_kib() {
    // A resume took 1.6 and 4.0.
    let most = [[0.0, 1.7, 1.7], [0.0, 3.2, 2.2]];
    limits(long(100), most);
}

#[test]
fn cues_of_300_kib() {
    // A resume took 2.7 and 4.1.
    let most = [[0.0, 1.7, 1.7], [0.0, 3.2, 2.2]];
    limits(long(300), most);
}

#[test]
fn cues_of_500_kib() {
    // A resume took 3.8 and 4.3.
    let most = [[0.0, 1.7, 1.7], [0.0, 3.2, 2.3]];
    limits(long(500), most);
}

#[test]
fn cues_of_1000_kib() {
    // A resume took 4.1 and 4.6.
    let most = [[0.0, 2.8, 2.2], [0.0, 3.3, 2.4]];
    limits(long(1000), most);
}

#[test]
fn cues_of_3000_kib() {
    // A resume took 5.4 and 5.9.
    let most = [[0.0, 4.4, 3.8], [0.0, 4.9, 3.9]];
    limits(long(3000), most);
}

#[test]
fn cues_at_the_front() {
    // A resume took 1.8 and 2.2.
    let most = [[0.0, 1.9, 1.9], [1.3, 2.3, 2.3]];
    limits(
        Layout {
            cues: Place::Front,
            ..long(300)
        },
        most,
    );
}

#[test]
fn long_tags() {
    // A resume took 2.1 and 4.1.
    let most = [[1.2, 2.2, 1.2], [1.2, 3.2, 2.2]];
    limits(
        Layout {
            tags: 4 * MIB,
            ..long(100)
        },
        most,
    );
}

#[test]
fn small_fonts() {
    // A resume took 9.0 and 10.6.
    let most = [[7.1, 8.1, 6.9], [7.3, 9.5, 8.2]];
    limits(
        Layout {
            fonts: (20, 300 * KIB),
            ..long(300)
        },
        most,
    );
}

#[test]
fn large_fonts() {
    // A resume took 12.2 and 13.3.
    let most = [[10.2, 12.3, 11.2], [10.2, 12.3, 11.4]];
    limits(
        Layout {
            fonts: (10, 2 * MIB),
            ..long(300)
        },
        most,
    );
}

#[test]
fn two_seek_heads() {
    // A resume took 3.8 and 5.3.
    let most = [[0.0, 1.7, 1.7], [2.0, 4.2, 4.2]];
    limits(
        Layout {
            two_seek_heads: true,
            ..long(500)
        },
        most,
    );
}

#[test]
fn tracks_and_chapters_last() {
    // A resume took 3.8 and 4.3.
    let most = [[1.7, 2.8, 2.8], [2.0, 4.2, 3.3]];
    limits(
        Layout {
            tracks_at_end: true,
            chapters_at_end: true,
            ..long(500)
        },
        most,
    );
}

#[test]
fn five_tracks() {
    // A resume took 3.8 and 4.3.
    let most = [[0.0, 1.7, 1.7], [0.0, 3.2, 2.3]];
    limits(
        Layout {
            sound_tracks: 4,
            ..long(500)
        },
        most,
    );
}

#[test]
fn unlisted_cues() {
    // A resume took 11.4 and 11.7.
    let most = [[0.0, 11.5, 11.5], [0.0, 11.8, 11.8]];
    limits(
        Layout {
            cues: Place::Unlisted,
            ..long(100)
        },
        most,
    );
}

/// Subtitles often begin late in the film. The picture and the sound say when it begins.
#[test]
fn first_times_without_waiting_for_subtitles() {
    let film = Arc::new(Film::new(&Layout {
        subtitles: true,
        ..long(20)
    }));
    let source = Distant::new(film.clone(), SPEED, OPENING);
    let mut d = open(&source, None);
    assert_eq!(d.tracks().len(), 3);
    let opened = source.line.lock().unwrap().reads.len();
    let times = d.first_times().unwrap();
    assert_eq!(times.starts, [Some(0), Some(0), None]);
    let read = source.line.lock().unwrap().reads[opened..].to_vec();
    let end = read.iter().map(|r| r.end).max().unwrap_or(0);
    assert!(end <= film.front.len() as u64 + 2 * CLUSTER, "{end}");
}

/// Packets without their pictures, which follow from the position.
fn packets(d: &mut Demuxer, n: usize) -> Vec<(u32, Option<i64>, u64, bool, u8)> {
    let next = |d: &mut Demuxer| d.read_packet().unwrap();
    let short = |p: huitzil_core::Packet| (p.track_id, p.pts, p.pos, p.keyframe, p.data[0]);
    (0..n).map_while(|_| next(d)).map(short).collect()
}

/// A right, wrong or impossible position changes no landing and no packet.
#[test]
fn positions_change_nothing() {
    let layouts = [
        long(200),
        Layout {
            cues: Place::Front,
            ..long(200)
        },
        Layout {
            cues: Place::Unlisted,
            ..long(20)
        },
        Layout {
            fonts: (3, 700 * KIB),
            two_seek_heads: true,
            ..long(200)
        },
        Layout {
            tracks_at_end: true,
            chapters_at_end: true,
            tags: MIB,
            ..long(200)
        },
    ];
    std::thread::scope(|scope| {
        for layout in layouts {
            scope.spawn(move || same_with_any_position(layout));
        }
    });
}

fn same_with_any_position(layout: Layout) {
    let film = Arc::new(Film::new(&layout));
    let length = (film.clusters * STEP) as i64 * 1000;
    let near = |opening| Distant::new(film.clone(), SPEED, opening);
    let mut silent = near((film.size(), 0));
    silent.tells = false;
    for hint in [
        None,
        Some(i64::MIN),
        Some(0),
        Some(1),
        Some(length / 2),
        Some(i64::MAX),
    ] {
        for seek in [None, Some(length / 2), Some(0), Some(length * 2)] {
            let mut plain = open(&silent, None);
            let mut others = [open(&near(OPENING), hint), open(&near((64 * KIB, 0)), hint)];
            let landing = seek.map(|t| plain.seek(t).unwrap());
            let expected = packets(&mut plain, 7);
            assert!(!expected.is_empty());
            for d in &mut others {
                assert_eq!(seek.map(|t| d.seek(t).unwrap()), landing);
                assert_eq!(packets(d, 7), expected, "{layout:?} {hint:?} {seek:?}");
                assert_eq!(d.tracks(), plain.tracks());
                assert_eq!(d.attachments(), plain.attachments());
            }
        }
    }
}

/// A film with the cue points in another order.
fn reordered(order: impl Fn(usize) -> usize) -> Film {
    let mut film = Film::new(&long(500));
    let start = film.end.len() - (film.size() - film.cues.start) as usize + 12;
    let end = film.end.len() - (film.size() - film.cues.end) as usize;
    let old = film.end.clone();
    let len = (end - start) / film.clusters as usize;
    for (i, point) in film.end[start..end].chunks_exact_mut(len).enumerate() {
        point.copy_from_slice(&old[start + order(i) * len..][..len]);
    }
    film
}

/// Where cues are out of order, a seek may land on an earlier one, but never after its target
/// (MKV-D48).
#[test]
fn unordered_cues() {
    let n = Film::new(&long(500)).clusters as usize;
    let rotated = reordered(|i| (i + n * 9 / 10) % n);
    let backwards = reordered(|i| n - 1 - i);
    let far_swaps = reordered(|i| {
        if i % 5 == 0 {
            (i + n / 10 * 5) % (n / 5 * 5)
        } else {
            i
        }
    });
    for (film, exact) in [(rotated, true), (backwards, true), (far_swaps, false)] {
        let film = Arc::new(film);
        let source = Distant::new(film.clone(), SPEED, (128 * KIB, 0));
        for i in [1, 777, film.clusters / 2, film.clusters - 2] {
            let time = (i * STEP) as i64 * 1000;
            for hint in [None, Some(time)] {
                let mut d = open(&source, hint);
                let SeekOutcome::Done { landed_us } = d.seek(time).unwrap() else {
                    panic!("seekable")
                };
                assert!(
                    landed_us <= time && (landed_us == time || !exact),
                    "{i} {landed_us}"
                );
                let landed = film.cluster_at(landed_us as u64 / 1000 / STEP);
                assert_eq!(packets(&mut d, 1)[0].2, landed + 59);
            }
        }
    }
}

/// Seeks one after the other land like those of a film that is there, with all or part of the
/// cues read.
#[test]
fn many_seeks() {
    let film = Arc::new(Film::new(&long(500)));
    let mut local = open(&Distant::new(film.clone(), SPEED, (film.size(), 0)), None);
    let mut distant = open(&Distant::new(film.clone(), SPEED, (128 * KIB, 0)), Some(1));
    let length = film.clusters * STEP * 1000;
    for i in 0..40 {
        let time = (i * i * 7_919_777 % (length + 1_000_000)) as i64 - 500_000;
        assert_eq!(
            distant.seek(time).unwrap(),
            local.seek(time).unwrap(),
            "{time}"
        );
        assert_eq!(packets(&mut distant, 3), packets(&mut local, 3), "{time}");
    }
}

/// Long cues are announced whole, and nothing else at the end of the film (MKV-D47).
#[test]
fn all_cues_are_announced() {
    for (kib, tells) in [
        (20, true),
        (500, true),
        (500, false),
        (3000, true),
        (3000, false),
    ] {
        let film = Arc::new(Film::new(&long(kib)));
        let mut source = Distant::new(film.clone(), SPEED, (128 * KIB, 0));
        source.tells = tells;
        let mut d = open(&source, None);
        // Before the first cue a part of them does not do.
        d.seek(-5000).unwrap();
        let line = source.line.lock().unwrap();
        let mut at = film.cues.start;
        let will_read = |h: &TransportHint| match *h {
            TransportHint::WillRead { offset, len, .. } => Some(offset..offset + len),
            _ => None,
        };
        while at < film.cues.end {
            let next = line
                .hints
                .iter()
                .filter_map(will_read)
                .find(|r| r.contains(&at));
            at = next.expect("announced").end;
        }
        assert_eq!(at, film.cues.end);
    }
}

/// Large fonts stay on the server (MKV-D50).
#[test]
fn large_fonts_stay_on_the_server() {
    let film = Arc::new(Film::new(&Layout {
        fonts: (10, 2 * MIB),
        ..long(100)
    }));
    let source = Distant::new(film.clone(), SPEED, (128 * KIB, 0));
    let d = open(&source, None);
    assert_eq!(d.attachments().len(), 10);
    let fonts = source.asked(0..film.cluster_at(0));
    assert!(fonts < 5 * MIB, "{fonts}");
}

/// MKV-D57. Without them a film with fonts starts as fast as one without.
#[test]
fn skipped_fonts() {
    for fonts in [(20, 300 * KIB), (10, 2 * MIB)] {
        let film = Arc::new(Film::new(&Layout { fonts, ..long(300) }));
        for start in [None, Some(600_000_000)] {
            let source = Distant::new(film.clone(), SPEED, (128 * KIB, 0));
            let mut options = OpenOptions::default();
            options.start_time_us = start;
            options.skip_attachments = true;
            let mut d = try_open(&source, &options).unwrap();
            assert!(d.attachments().is_empty());
            if let Some(time) = start {
                let landed_us = time;
                assert_eq!(d.seek(time).unwrap(), SeekOutcome::Done { landed_us });
            }
            while d.read_packet().unwrap().unwrap().track_id != 1 {}
            let (asked, trips) = (source.asked(0..film.cluster_at(0)), source.now());
            eprintln!("{fonts:?} {start:?} {trips:.1} trips, {asked} bytes");
            assert!(asked < 512 * KIB, "{asked}");
            assert!(trips < if start.is_some() { 3.3 } else { 1.8 }, "{trips}");
        }
    }
}

/// Whichever read fails, the host hears about its own interrupts, and the next seek lands right
/// (MKV-D39).
#[test]
fn failed_reads() {
    let layout = Layout {
        tracks_at_end: true,
        fonts: (2, 300 * KIB),
        ..long(300)
    };
    let film = Arc::new(Film::new(&layout));
    let time = 600_000_000;
    let mut options = OpenOptions::default();
    options.start_time_us = Some(time);
    let run = |fail| {
        let source = Distant::new(film.clone(), SPEED, (64 * KIB, 0));
        source.line.lock().unwrap().fail = fail;
        let opened = try_open(&source, &options);
        let failed_open = source.line.lock().unwrap().reads.len();
        let mut d = match opened {
            Ok(d) => d,
            Err(e) => return (failed_open, Some(e)),
        };
        let first = d.seek(time);
        let outcome = SeekOutcome::Done { landed_us: time };
        let error = match first {
            Ok(o) => {
                assert_eq!(o, outcome);
                None
            }
            Err(e) => {
                assert_eq!(d.seek(time).unwrap(), outcome);
                Some(e)
            }
        };
        assert_eq!(packets(&mut d, 1)[0].2, film.cluster_at(1200) + 59);
        (source.line.lock().unwrap().reads.len(), error)
    };
    let (reads, none) = run(None);
    assert!(none.is_none());
    for i in 0..reads - 1 {
        let interrupted = run(Some((i, IoError::Interrupted))).1;
        let expected = matches!(interrupted, Some(Error::Io(IoError::Interrupted)));
        assert!(expected, "read {i} of {reads}: {interrupted:?}");
        run(Some((i, IoError::Other("line".into()))));
    }
}
