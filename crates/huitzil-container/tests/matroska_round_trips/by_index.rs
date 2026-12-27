// SPDX-License-Identifier: MPL-2.0
//! A skip that leaves reading at its place to the first packet (MKV-D52).
use super::*;

/// Between the skip and the first packet nobody has waited for the film there.
#[test]
fn lands_like_a_seek_without_reading() {
    for layout in [
        long(20),
        long(500),
        Layout {
            cues: Place::Front,
            ..long(300)
        },
    ] {
        let film = Arc::new(Film::new(&layout));
        let pictures = film.front.len() as u64..film.size() - film.end.len() as u64;
        let mut local = open(&Distant::new(film.clone(), SPEED, (film.size(), 0)), None);
        let source = Distant::new(film.clone(), SPEED, (128 * KIB, 0));
        let mut distant = open(&source, Some(1));
        let length = film.clusters * STEP * 1000;
        for i in 0..40 {
            let time = (i * i * 7_919_777 % (length + 1_000_000)) as i64 - 500_000;
            let before = source.line.lock().unwrap().reads.len();
            let landing = distant.seek_by_index(time).unwrap();
            let line = source.line.lock().unwrap();
            assert!(
                line.reads[before..]
                    .iter()
                    .all(|r| !pictures.contains(&r.start))
            );
            drop(line);
            assert_eq!(landing, local.seek(time).unwrap(), "{time}");
            assert_eq!(packets(&mut distant, 3), packets(&mut local, 3), "{time}");
        }
    }
}

/// An app that takes two round trips to set up its decoder finds the picture there. The line also
/// brings some more of the cues.
#[test]
fn the_place_loads_in_the_meantime() {
    let film = Arc::new(Film::new(&long(300)));
    let time = (film.clusters / 2 * STEP) as i64 * 1000;
    let waited = |by_index: bool| {
        let source = Distant::new(film.clone(), SPEED, OPENING);
        let mut d = open(&source, Some(time));
        let seek = if by_index {
            Demuxer::seek_by_index
        } else {
            Demuxer::seek
        };
        seek(&mut d, time).unwrap();
        let landed = source.now();
        source.line.lock().unwrap().now += 2.;
        let ready = source.now();
        assert_eq!(packets(&mut d, 2).len(), 2);
        (landed, source.now() - ready)
    };
    let (opened, wait) = waited(false);
    let (sooner, still) = waited(true);
    assert!(sooner + 0.9 <= opened, "{sooner} {opened}");
    assert_eq!((wait, still), (0., 0.));
}

/// With `late_index` the open takes as long as at the beginning of the film, and the cues are on their way.
#[test]
fn a_late_index() {
    let film = Arc::new(Film::new(&long(300)));
    let time = (film.clusters / 2 * STEP) as i64 * 1000;
    let opened = |start: i64, late: bool| {
        // Nothing of the end of the file comes with the opening.
        let source = Distant::new(film.clone(), SPEED, (OPENING.0, 0));
        let mut options = OpenOptions::default();
        options.start_time_us = Some(start);
        options.late_index = late;
        let mut d = try_open(&source, &options).unwrap();
        let ready = d.landing_ready(time);
        (source.now(), ready, source, d)
    };
    let (beginning, ..) = opened(0, false);
    let (waited, known, ..) = opened(time, false);
    let (at_once, ready, source, mut d) = opened(time, true);
    assert_eq!((known, ready), (true, false));
    assert!(waited >= beginning + 0.9, "{waited} {beginning}");
    assert!(at_once <= beginning + 0.1, "{at_once} {beginning}");
    // The app was busy for so long.
    source.line.lock().unwrap().now += 1.5;
    assert!(d.landing_ready(time));
    let before = source.now();
    let landing = d.seek_by_index(time).unwrap();
    assert_eq!(landing, SeekOutcome::Done { landed_us: time });
    assert_eq!(source.now(), before);
}

/// The cues give other times than the film. It plays from where any seek would land.
#[test]
fn wrong_times() {
    let retimed = |change: fn(u64) -> u64| {
        let mut film = Film::new(&long(20));
        let len = (film.cues.end - film.cues.start - 12) / film.clusters;
        let start = film.end.len() as u64 - (film.size() - film.cues.start) + 12;
        for i in 0..film.clusters {
            // The id and size of the point, then those of the time.
            let at = (start + i * len + 18) as usize;
            assert_eq!(film.end[at..at + 8], (i * STEP).to_be_bytes());
            film.end[at..at + 8].copy_from_slice(&change(i * STEP).to_be_bytes());
        }
        Arc::new(film)
    };
    for change in [
        (|t| t + 1) as fn(u64) -> u64,
        |t| t.saturating_sub(1),
        |t| t + STEP / 2,
        |t| t * 2,
        |t| t / 2,
        |_| 0,
    ] {
        let film = retimed(change);
        let near = || open(&Distant::new(film.clone(), SPEED, (film.size(), 0)), None);
        let (mut plain, mut d) = (near(), near());
        for time in [0, 1, 7, 20].map(|i| (i * STEP) as i64 * 1000 + 100_000) {
            plain.seek(time).unwrap();
            d.seek_by_index(time).unwrap();
            assert_eq!(packets(&mut d, 4), packets(&mut plain, 4), "{time}");
        }
    }
}

/// One cluster with a keyframe every 100 ms. The packets begin at the one that was promised.
#[test]
fn keyframe_inside_a_cluster() {
    let full = Film::new(&long(20));
    let block = |track: u8, ms: u8, flags: u8| element(0xa3, &[0x80 | track, 0, ms, flags, ms]);
    let blocks = (0..12).flat_map(|i| {
        let key = if i % 5 == 0 { 0x80 } else { 0 };
        [block(1, i * 20, key), block(2, i * 20, 0x80)].concat()
    });
    let body = [uint(0xe7, 0), blocks.collect()].concat();
    let cluster = element(0x1f43_b675, &body);
    let at = full.front.len();
    // Positions count from the segment's data.
    let segment = full
        .front
        .windows(4)
        .position(|w| w == [0x18, 0x53, 0x80, 0x67]);
    let first = (at - segment.unwrap() - 12) as u64;
    let points = (0..3).flat_map(|i| {
        let position = [uint(0xf7, 1), uint(0xf1, first)].concat();
        element(
            0xbb,
            &[uint(0xb3, i * 100), element(0xb7, &position)].concat(),
        )
    });
    let points = points.collect::<Vec<_>>();
    let mut front = full.front.clone();
    // The list at the front names the cues where the full film had them.
    let old = (full.cues.start - segment.unwrap() as u64 - 12).to_be_bytes();
    let new = (first + cluster.len() as u64).to_be_bytes();
    let listed = front.windows(8).position(|w| w == old).unwrap();
    front[listed..listed + 8].copy_from_slice(&new);
    let film = Arc::new(Film {
        front: [front, cluster].concat(),
        clusters: 0,
        end: element(CUES, &points),
        cues: 0..0,
    });
    let near = || open(&Distant::new(film.clone(), SPEED, (film.size(), 0)), None);
    for (time, landed_us) in [
        (99_999, 0),
        (100_000, 100_000),
        (199_000, 100_000),
        (900_000, 200_000),
    ] {
        let mut d = near();
        assert_eq!(
            d.seek_by_index(time).unwrap(),
            SeekOutcome::Done { landed_us }
        );
        let all = packets(&mut d, 100);
        let picture = all.iter().find(|p| p.0 == 1).unwrap();
        assert_eq!((picture.1, picture.3), (Some(landed_us / 1000), true));
        assert_eq!(all.last().unwrap().1, Some(220));
    }
}
