// SPDX-License-Identifier: MPL-2.0
//! MP4-D45. The first picture is asked for before the long tables of the index are there.
use super::distant::Distant;
use super::*;

type Remote<'a> = Mp4Demuxer<Distant<'a>, HeapAllocator>;

fn open_distant(data: &[u8], speed: u64, start_time_us: Option<i64>) -> Remote<'_> {
    let mut source = Distant::new(data);
    source.speed = speed;
    let options = crate::any::OpenOptions {
        start_time_us,
        ..Default::default()
    };
    Mp4Demuxer::open_with(source, HeapAllocator, Limits::default(), &options).unwrap()
}

/// Where the picture is that the last seek went to.
fn picture<S: ByteSource>(d: &Mp4Demuxer<S, HeapAllocator>) -> u64 {
    let ts = &d.track_states[&1];
    ts.stbl_cursor.extent(&ts.sample_table).unwrap().0
}

/// One entry per picture in `ctts`. With one sound track its `stsc` is long as well.
fn film_with_long_tables(audio: u32, signed: bool) -> Vec<u8> {
    let mut data = film(audio);
    if signed {
        let at = data.windows(4).position(|w| w == b"ctts").unwrap() + 4;
        data[at] = 1;
        for entry in data[at + 8..][..210_000 * 8].as_chunks_mut::<8>().0 {
            let offset = u32::from_be_bytes(entry[4..].try_into().unwrap());
            entry[4..].copy_from_slice(&offset.wrapping_sub(1).to_be_bytes());
        }
    }
    data
}

/// When the first picture is there and when the first packet is.
fn arrival(d: &mut Remote<'_>) -> [u32; 2] {
    let at = picture(d);
    d.read_packet().unwrap().unwrap();
    let source = &d.reader.source;
    let mut there = source.coming.iter().filter(|c| (c.0..c.1).contains(&at));
    [there.next().unwrap().2, source.now]
}

const SPEED: u64 = 512 * 1024;

fn resume_trips(audio: u32, signed: bool, seconds: i64) -> [u32; 2] {
    let data = film_with_long_tables(audio, signed);
    let time = seconds * 1_000_000;
    let mut d = open_distant(&data, SPEED, Some(time));
    d.seek(time).unwrap();
    arrival(&mut d)
}

#[test]
fn resume_before_long_offsets() {
    let trips = [3603, 7100].map(|s| [1, 4].map(|audio| resume_trips(audio, false, s)));
    assert_eq!(trips, [[[5, 7], [7, 7]], [[5, 10], [7, 7]]]);
}

/// Signed offsets are read whole while the film is opened.
#[test]
fn resume_before_long_signed_offsets() {
    let trips = [3603, 7100].map(|s| [1, 4].map(|audio| resume_trips(audio, true, s)));
    assert_eq!(trips, [[[5, 9], [7, 7]], [[5, 12], [7, 7]]]);
}

#[test]
fn far_seek_before_long_offsets() {
    let trips = [1, 4].map(|audio| {
        let data = film_with_long_tables(audio, false);
        [3603, 7100].map(|seconds| {
            let mut d = open_distant(&data, SPEED, None);
            d.read_packet().unwrap().unwrap();
            let start = d.reader.source.now;
            d.seek(seconds * 1_000_000).unwrap();
            arrival(&mut d).map(|t| t - start)
        })
    });
    assert_eq!(trips, [[[2, 3], [2, 6]], [[2, 2], [2, 4]]]);
}

/// A table that comes together with the small pages needs no guess.
#[test]
fn no_guess_when_the_tables_are_there() {
    let data = film_with_long_tables(1, false);
    let time = 3_603_000_000;
    let mut d = open_distant(&data, u64::MAX, Some(time));
    d.seek(time).unwrap();
    assert_eq!(landings(&d.reader.source.input).len(), 1);
    let mut local = hinted(&data, false, Some(time));
    local.seek(time).unwrap();
    assert_eq!(landings(&local.reader.source).len(), 1);
}

fn landings(input: &Input<'_>) -> Vec<u64> {
    let landing = |h: &(usize, TransportHint)| match h.1 {
        TransportHint::Landing { offset, .. } => Some(offset),
        _ => None,
    };
    input.hints.iter().filter_map(landing).collect()
}

#[derive(Clone, Copy, Debug)]
struct Shape {
    version: u32,
    constant_size: bool,
    wide_offsets: bool,
    /// Composition offset of every other sync sample. The rest have 80.
    sync_offset: u32,
    edit: Option<u32>,
}

const PICTURES: u32 = 600;

/// Groups of 12 pictures of 40 ms.
fn grouped_movie(shape: Shape) -> Vec<u8> {
    let n = PICTURES;
    let mut moov = vec![];
    for id in 1..=2 {
        let mut tables = words(b"stts", &[0, 1, n, 40]);
        let mut stsc = vec![0, 1, 1, 1, 1];
        if id == 1 {
            let mut ctts = vec![shape.version << 24, n];
            for i in 0..n {
                let offset = match (i % 24, i % 3) {
                    (0, _) => shape.sync_offset,
                    (12, _) => 80,
                    (_, r) if shape.version == 1 => (r * 80).wrapping_sub(40),
                    (_, r) => r * 80,
                };
                ctts.extend([1, offset]);
            }
            tables.extend(words(b"ctts", &ctts));
            let mut sync = vec![0, n / 12];
            sync.extend((1..=n).step_by(12));
            tables.extend(words(b"stss", &sync));
        } else {
            stsc = vec![0, n / 3];
            for i in 0..n / 3 {
                stsc.extend([i + 1, 2 + i % 2 * 2, 1]);
            }
        }
        let chunks = if id == 1 { n } else { n / 3 };
        tables.extend(words(b"stsc", &stsc));
        let mut sizes = vec![0, u32::from(shape.constant_size), n];
        if !shape.constant_size {
            sizes.extend((0..n).map(|i| 1 + i % 5));
        }
        tables.extend(words(b"stsz", &sizes));
        let mut offsets = vec![0, chunks];
        for i in 0..chunks {
            if shape.wide_offsets {
                offsets.push(0);
            }
            offsets.push(8 + i * 48 / id + id * 10);
        }
        let kind = if shape.wide_offsets { b"co64" } else { b"stco" };
        tables.extend(words(kind, &offsets));
        let mut trak = track(id, tables);
        if let Some(media_time) = shape.edit {
            let elst = words(b"elst", &[0, 1, n * 40, media_time, 0x10000]);
            let edts = atom(b"edts", &elst);
            // Behind the track header.
            trak.splice(32..32, edts);
            let size = trak.len() as u32;
            trak[..4].copy_from_slice(&size.to_be_bytes());
        }
        moov.extend(trak);
    }
    let media: Vec<u8> = (0..n * 48 + 64).map(|i| (i % 251) as u8).collect();
    let mut data = atom(b"mdat", &media);
    data.extend(atom(b"moov", &moov));
    data
}

fn shapes() -> Vec<Shape> {
    let mut shapes = vec![];
    for version in [0, 1] {
        for constant_size in [false, true] {
            for wide_offsets in [false, true] {
                for sync_offset in [80, 0, 4000] {
                    for edit in [None, Some(80)] {
                        shapes.push(Shape {
                            version,
                            constant_size,
                            wide_offsets,
                            sync_offset,
                            edit,
                        });
                    }
                }
            }
        }
    }
    shapes
}

fn same_seek(plain: &mut Mp4Demuxer<Input<'_>, HeapAllocator>, d: &mut Remote<'_>, time: i64) {
    assert_eq!(plain.seek(time).unwrap(), d.seek(time).unwrap());
    for _ in 0..30 {
        assert_eq!(plain.read_packet().unwrap(), d.read_packet().unwrap());
    }
}

/// Right and wrong guesses, next to every kind of sync sample, never change what comes out.
#[test]
fn guesses_change_nothing() {
    let (mut right, mut wrong) = (0, 0);
    for (i, shape) in shapes().into_iter().enumerate() {
        let data = grouped_movie(shape);
        if let Some(dir) = std::env::var_os("MP4_CORPUS") {
            // Resume at 9.5 s, then seek to 4.8 s.
            let mut seed = vec![16, 63, 0, 12, 144, 135, 0, 0];
            seed.extend(&data);
            std::fs::write(
                std::path::Path::new(&dir).join(format!("landing-{i}")),
                seed,
            )
            .unwrap();
        }
        for target in (240..=252)
            .step_by(12)
            .flat_map(|i| [-80, -1, 0, 1, 80].map(|d| i * 40 + d))
            .chain([0, 24_100, 99_000])
        {
            let time = target * 1000;
            TINY.set(true);
            let mut plain = try_hint(Input::new(&data), Some(time), Limits::default()).unwrap();
            READ_CAP.set(1000);
            let mut d = open_distant(&data, 64, Some(time));
            READ_CAP.set(usize::MAX);
            assert_eq!(plain.tracks(), d.tracks());
            same_seek(&mut plain, &mut d, time);
            let landings = landings(&d.reader.source.input);
            d.seek(time).unwrap();
            if landings.len() > 1 || shape.version == 1 {
                assert!(landings.len() <= 2, "{shape:?} {target}: {landings:?}");
                if landings.first() == Some(&picture(&d)) {
                    right += 1;
                } else if !landings.is_empty() {
                    wrong += 1;
                }
            }
            for time in [22_000_000, 15_359_000] {
                same_seek(&mut plain, &mut d, time);
            }
            assert_eq!(plain.take_diagnostics(), d.take_diagnostics());
        }
    }
    eprintln!("{right} right, {wrong} wrong");
    assert!(right > 50 && wrong > 50);
}

/// A read that fails while the guess waits for its pages is left to the exact path.
#[test]
fn failed_reads_around_the_guess() {
    let time = 9_700_000;
    for version in [0, 1] {
        let data = grouped_movie(Shape {
            version,
            constant_size: false,
            wide_offsets: false,
            sync_offset: 80,
            edit: None,
        });
        TINY.set(true);
        let mut plain = try_hint(Input::new(&data), None, Limits::default()).unwrap();
        let outcome = plain.seek(time).unwrap();
        let packet = plain.read_packet().unwrap();
        READ_CAP.set(1000);
        for abort in [false, true] {
            for failure in 1..60 {
                let mut d = open_distant(&data, 64, None);
                let input = &mut d.reader.source.input;
                input.fail = input.calls + failure;
                input.abort = abort;
                let mut result = d.seek(time);
                if let Err(e) = result {
                    assert_eq!(matches!(e, Error::Io(IoError::Aborted)), abort);
                    d.reader.source.input.fail = 0;
                    result = d.seek(time);
                }
                assert_eq!(result.unwrap(), outcome);
                d.reader.source.input.fail = 0;
                assert_eq!(d.read_packet().unwrap(), packet);
            }
        }
        READ_CAP.set(usize::MAX);
    }
}

/// The same while the film is opened, where signed offsets are read whole.
#[test]
fn failed_reads_while_opening() {
    let time = 9_700_000;
    let data = grouped_movie(Shape {
        version: 1,
        constant_size: false,
        wide_offsets: false,
        sync_offset: 80,
        edit: None,
    });
    let options = crate::any::OpenOptions {
        start_time_us: Some(time),
        ..Default::default()
    };
    TINY.set(true);
    let mut plain = try_hint(Input::new(&data), None, Limits::default()).unwrap();
    let outcome = plain.seek(time).unwrap();
    let packet = plain.read_packet().unwrap();
    READ_CAP.set(1000);
    for abort in [false, true] {
        for fail in 1..80 {
            let mut source = Distant::new(&data);
            source.speed = 64;
            source.input.fail = fail;
            source.input.abort = abort;
            match Mp4Demuxer::open_with(source, HeapAllocator, Limits::default(), &options) {
                Ok(mut d) => {
                    assert!(!abort || d.reader.source.input.calls < fail);
                    d.reader.source.input.fail = 0;
                    assert_eq!(d.seek(time).unwrap(), outcome);
                    assert_eq!(d.read_packet().unwrap(), packet);
                }
                Err(Error::Io(IoError::Aborted)) => assert!(abort),
                Err(e) => assert!(!abort, "{e}"),
            }
        }
    }
    READ_CAP.set(usize::MAX);
}
