// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::HeapAllocator;
use std::cell::Cell;

thread_local! {pub(super) static TINY:Cell<bool>=const {Cell::new(false)};}

thread_local! {static READ_CAP:Cell<usize>=const {Cell::new(usize::MAX)};}

struct Input<'a> {
    forward: bool,
    data: &'a [u8],
    /// How much more the source claims to have.
    missing: u64,
    reads: Vec<(u64, usize)>,
    hints: Vec<(usize, TransportHint)>,
    calls: usize,
    bytes: usize,
    fail: usize,
    eof: bool,
    interrupt: bool,
    abort: bool,
}
impl ByteSource for Input<'_> {
    fn hint(&mut self, h: TransportHint) {
        self.hints.push((self.calls, h));
    }
    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64 + self.missing)
    }
    fn seekable(&self) -> bool {
        !self.forward
    }
    fn read_at(&mut self, pos: u64, out: &mut [u8]) -> Result<usize, IoError> {
        self.reads.push((pos, out.len()));
        self.calls += 1;
        if self.calls == self.fail {
            if self.eof {
                return Ok(0);
            }
            return Err(if self.abort {
                IoError::Aborted
            } else if self.interrupt {
                IoError::Interrupted
            } else {
                IoError::Other("injected".into())
            });
        }
        let bytes = self.data.get(pos as usize..).unwrap_or_default();
        let n = bytes.len().min(out.len()).min(READ_CAP.get());
        out[..n].copy_from_slice(&bytes[..n]);
        self.bytes += n;
        Ok(n)
    }
}
fn atom(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut b = ((data.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend(kind);
    b.extend(data);
    b
}
fn words(kind: &[u8; 4], values: &[u32]) -> Vec<u8> {
    atom(
        kind,
        &values
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect::<Vec<_>>(),
    )
}
fn track(id: u32, tables: Vec<u8>) -> Vec<u8> {
    let mut trak = words(b"tkhd", &[3, 0, 0, id]);
    let mut mdia = words(b"mdhd", &[0, 0, 0, 1000, 0, 0]);
    let mut hdlr = vec![0; 8];
    hdlr.extend(if id == 1 { b"vide" } else { b"soun" });
    mdia.extend(atom(b"hdlr", &hdlr));
    let mut stsd = vec![0; 8];
    stsd[7] = 1;
    stsd.extend(atom(if id == 1 { b"mp4v" } else { b"mp4a" }, &[0; 32]));
    let mut stbl = atom(b"stsd", &stsd);
    stbl.extend(tables);
    mdia.extend(atom(b"minf", &atom(b"stbl", &stbl)));
    trak.extend(atom(b"mdia", &mdia));
    atom(b"trak", &trak)
}
fn movie(bits: u32, version: u32, n: u32, extra: i32) -> Vec<u8> {
    let mut moov = Vec::new();
    for id in 1..=2 {
        let mut tables = words(b"stts", &[0, 1, n, 40]);
        let mut sizes = vec![0; 12];
        sizes[7] = bits as u8;
        sizes[8..].copy_from_slice(&n.to_be_bytes());
        let mut offsets = vec![0, n];
        let mut stsc = vec![0, n];
        let count = n.saturating_add_signed(extra);
        let mut ctts = vec![version << 24, count];
        let mut seed = 12345u32;
        for i in 0..n {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let size = 1 + (seed >> 29) as u8;
            match bits {
                4 if i % 2 == 0 => sizes.push(size << 4),
                4 => *sizes.last_mut().unwrap() |= size,
                8 => sizes.push(size),
                16 => sizes.extend(u16::from(size).to_be_bytes()),
                32 => {
                    sizes[7] = 0;
                    sizes.extend(u32::from(size).to_be_bytes());
                }
                _ => sizes[7] = 1,
            }
            if id == 2 {
                offsets.push(0);
            }
            offsets.push(8 + i * 32 + id * 10);
            stsc.extend([i + 1, 1 + seed % 2, 1]);
        }
        for i in 0..count {
            ctts.extend([1, if i == 7 { u32::MAX } else { i % 3 }]);
        }
        tables.extend(words(b"stsc", &stsc));
        tables.extend(words(b"ctts", &ctts));
        tables.extend(atom(
            if bits == 0 || bits == 32 {
                b"stsz"
            } else {
                b"stz2"
            },
            &sizes,
        ));
        tables.extend(words(if id == 1 { b"stco" } else { b"co64" }, &offsets));
        moov.extend(track(id, tables));
    }
    let mut data = atom(b"mdat", &vec![42; n as usize * 32 + 64]);
    data.extend(atom(b"moov", &moov));
    data
}
fn open(data: &[u8], tiny: bool) -> Mp4Demuxer<Input<'_>, HeapAllocator> {
    hinted(data, tiny, None)
}
fn hinted(data: &[u8], tiny: bool, time: Option<i64>) -> Mp4Demuxer<Input<'_>, HeapAllocator> {
    TINY.set(tiny);
    try_hint(Input::new(data), time, Limits::default()).unwrap()
}
impl<'a> Input<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            forward: false,
            data,
            missing: 0,
            reads: vec![],
            abort: false,
            hints: vec![],
            calls: 0,
            bytes: 0,
            fail: 0,
            eof: false,
            interrupt: true,
        }
    }
}
fn try_hint(
    input: Input<'_>,
    time: Option<i64>,
    limits: Limits,
) -> Result<Mp4Demuxer<Input<'_>, HeapAllocator>, Error> {
    Mp4Demuxer::open_with(
        input,
        HeapAllocator,
        limits,
        &crate::any::OpenOptions {
            start_time_us: time,
            ..Default::default()
        },
    )
}
fn compare(data: &[u8]) {
    compare_with_hint(data, None);
}

fn compare_with_hint(data: &[u8], time: Option<i64>) {
    let mut full = hinted(data, false, time);
    let mut paged = hinted(data, true, time);
    assert_eq!(full.tracks(), paged.tracks());
    for _ in 0..17 {
        assert_eq!(full.read_packet().unwrap(), paged.read_packet().unwrap());
    }
    for time in [0, 1_200_000, 3_000_000, 20_000_000, 0, 0, 800_000] {
        assert_eq!(full.seek(time).unwrap(), paged.seek(time).unwrap());
        for _ in 0..200 {
            let a = full.read_packet().unwrap();
            let b = paged.read_packet().unwrap();
            assert_eq!(a, b);
            if a.is_none() {
                break;
            }
        }
    }
    let diag = |d: &mut Mp4Demuxer<Input<'_>, HeapAllocator>| {
        let mut rules = d
            .take_diagnostics()
            .into_iter()
            .map(|d| (d.rule, d.track))
            .collect::<Vec<_>>();
        rules.sort();
        rules
    };
    assert_eq!(diag(&mut full), diag(&mut paged));
}

#[test]
fn differential() {
    for bits in [0, 4, 8, 16, 32] {
        for version in [0, 1] {
            for extra in [-3, 0, 1, 19] {
                compare(&movie(bits, version, 75, extra));
            }
        }
    }
    for clip in [
        include_bytes!("../../../../test-media/open/avc.mp4").as_slice(),
        include_bytes!("../../../../test-media/open/hevc.mp4").as_slice(),
    ] {
        compare(clip);
    }
}

/// MP4-D37. The first trak with an id is kept and still gives all its packets.
#[test]
fn repeated_track_id() {
    let mut data = movie(32, 0, 75, 0);
    let second = data
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"tkhd")
        .nth(1)
        .unwrap()
        .0;
    data[second + 4 + 12..second + 4 + 16].copy_from_slice(&1u32.to_be_bytes());
    let first = |mut d: Mp4Demuxer<Input<'_>, HeapAllocator>| {
        std::iter::from_fn(|| d.read_packet().unwrap())
            .filter(|p| p.track_id == 1)
            .collect::<Vec<_>>()
    };
    let intact = movie(32, 0, 75, 0);
    let repeated = open(&data, true);
    assert_eq!(repeated.tracks().len(), 1);
    assert_eq!(first(repeated), first(open(&intact, true)));
}

#[test]
fn retry_packet() {
    let data = movie(32, 0, 75, 0);
    let mut baseline = open(&data, true);
    let expected = (0..150)
        .map(|_| baseline.read_packet().unwrap())
        .collect::<Vec<_>>();
    for interrupt in [false, true] {
        for fail in 1..=baseline.reader.source.calls {
            let source = Input {
                forward: false,
                data: &data,
                missing: 0,
                reads: vec![],
                abort: false,
                hints: vec![],
                calls: 0,
                bytes: 0,
                fail,
                eof: false,
                interrupt,
            };
            let mut hit = false;
            let mut retry = match Mp4Demuxer::open(source, HeapAllocator, Limits::default()) {
                Ok(d) => d,
                Err(Error::Io(_)) => {
                    hit = true;
                    open(&data, true)
                }
                Err(e) => panic!("{e}"),
            };
            for packet in &expected {
                let actual = match retry.read_packet() {
                    Err(Error::Io(_)) => {
                        assert!(!hit);
                        hit = true;
                        retry.read_packet().unwrap()
                    }
                    result => result.unwrap(),
                };
                assert_eq!(&actual, packet);
            }
            assert!(hit);
        }
    }
}

#[test]
fn retry_seek() {
    let data = movie(32, 0, 75, 0);
    for interrupt in [false, true] {
        for failure in 1..100 {
            let mut full = open(&data, false);
            let mut paged = open(&data, true);
            paged.reader.source.fail = paged.reader.source.calls + failure;
            paged.reader.source.interrupt = interrupt;
            let result = paged.seek(2_000_000);
            if result.is_ok() {
                break;
            }
            assert!(matches!(result, Err(Error::Io(_))));
            assert_eq!(paged.read_packet().unwrap(), full.read_packet().unwrap());
            assert_eq!(
                paged.seek(2_000_000).unwrap(),
                full.seek(2_000_000).unwrap()
            );
            assert_eq!(paged.read_packet().unwrap(), full.read_packet().unwrap());
        }
    }
}

/// MP4-D58. Pictures that wait for their times survive a seek that fails.
#[test]
fn a_failed_seek_loses_no_waiting_picture() {
    let data = include_bytes!("../../tests/fixtures/reordered_no_ctts.mp4");
    let rest = |d: &mut Mp4Demuxer<Input<'_>, HeapAllocator>| {
        std::iter::from_fn(|| d.read_packet().unwrap()).collect::<Vec<_>>()
    };
    let expected = rest(&mut open(data, true));
    let mut failures = 0;
    for failure in 1.. {
        let mut d = open(data, true);
        let first = d.read_packet().unwrap().unwrap();
        d.reader.source.fail = d.reader.source.calls + failure;
        if d.seek(200_000).is_ok() {
            break;
        }
        failures += 1;
        assert_eq!(first, expected[0]);
        assert_eq!(rest(&mut d), expected[1..], "read {failure}");
    }
    assert!(failures > 0);
}

fn film(audio: u32) -> Vec<u8> {
    film_in_chunks(audio, None)
}

/// Every track has so many chunks. Otherwise most samples have their own.
fn film_in_chunks(audio: u32, chunks: Option<u32>) -> Vec<u8> {
    let mut moov = Vec::new();
    for id in 1..=audio + 1 {
        let n = if id == 1 {
            210_000
        } else if id <= 3 {
            330_000
        } else {
            220_000
        };
        let mut tables = words(b"stts", &[0, 1, n, 7_200_000 / n]);
        if id == 1 {
            let mut ctts = vec![0, n];
            for i in 0..n {
                ctts.extend([1, i % 3]);
            }
            tables.extend(words(b"ctts", &ctts));
            let mut sync = vec![0, n / 60];
            sync.extend((1..=n).step_by(60));
            tables.extend(words(b"stss", &sync));
        }
        let chunks = chunks.unwrap_or(if audio == 1 && id == 2 { 220_000 } else { n });
        if chunks != n {
            let mut stsc = vec![0, chunks];
            let before = |i: u32| (u64::from(n) * u64::from(i) / u64::from(chunks)) as u32;
            for i in 0..chunks {
                stsc.extend([i + 1, before(i + 1) - before(i), 1]);
            }
            tables.extend(words(b"stsc", &stsc));
        } else {
            tables.extend(words(b"stsc", &[0, 1, 1, 1, 1]));
        }
        let mut sizes = vec![0, u32::from(id > 3), n];
        if id <= 3 {
            sizes.resize(n as usize + 3, 1);
        }
        tables.extend(words(b"stsz", &sizes));
        let mut offsets = vec![0, chunks];
        for i in 0..chunks {
            offsets.extend([0, 8 + i * 8 + id]);
        }
        tables.extend(words(b"co64", &offsets));
        moov.extend(track(id, tables));
    }
    let mut data = atom(b"mdat", &vec![1; 3_000_000]);
    data.extend(atom(b"moov", &moov));
    data
}

#[test]
fn counting() {
    for audio in [1, 4] {
        let data = film(audio);
        let mut d = open(&data, false);
        assert_eq!(d.read_packet().unwrap().unwrap().track_id, 1);
        let src = &mut d.reader.source;
        eprintln!("audio={audio} open {} bytes {} calls", src.bytes, src.calls);
        assert!(src.bytes < 700_000 && src.calls < 45);
        for (seconds, max_bytes) in [(0, 0), (601, 600_000), (3603, 2_600_000), (6607, 4_400_000)] {
            let mut d = open(&data, false);
            d.read_packet().unwrap();
            for pass in 0..2 {
                let src = &mut d.reader.source;
                src.calls = 0;
                src.bytes = 0;
                src.hints.clear();
                d.seek(seconds * 1_000_000).unwrap();
                let src = &d.reader.source;
                eprintln!(
                    "audio={audio} time={seconds} pass={pass} {} bytes {} calls",
                    src.bytes, src.calls
                );
                let resets = src
                    .hints
                    .iter()
                    .filter(|(_, h)| matches!(h, TransportHint::SeekTarget { len: 0, .. }))
                    .collect::<Vec<_>>();
                assert_eq!(resets.len(), usize::from(src.calls > 0));
                assert!(!src.hints.iter().any(|(_, h)| matches!(
                    h,
                    TransportHint::WillRead {
                        priority: HintPriority::Soon,
                        ..
                    }
                )));
                if src.calls > 0 {
                    assert_eq!(resets[0].0, 0);
                    assert_eq!(resets[0], &src.hints[0]);
                    assert!(src.hints.iter().any(|(n, h)| *n == src.calls
                        && matches!(h, TransportHint::SeekTarget { len: 1.., .. })));
                }
                assert!(src.bytes <= max_bytes && src.calls <= 12);
                if pass == 1 {
                    assert_eq!(src.calls, 0);
                }
            }
        }
    }
}

#[test]
fn truncated_entries_and_count_mismatch() {
    for (kind, at, value) in [
        (b"stsz", 12, 68u32),
        (b"stsz", 12, 90),
        (b"stts", 12, 71),
        (b"stco", 8, 90),
        (b"ctts", 8, 95),
        (b"stsc", 8, 98),
    ] {
        let mut data = movie(32, 0, 75, 0);
        let i = data.windows(4).position(|w| w == kind).unwrap() + at;
        data[i..i + 4].copy_from_slice(&value.to_be_bytes());
        compare(&data);
    }
}

#[test]
fn retained_index_budget() {
    let data = movie(32, 0, 750, 0);
    TINY.set(true);
    let limits = Limits {
        max_box_size: 2300,
        ..Limits::default()
    };
    let mut d = try_hint(Input::new(&data), None, limits).unwrap();
    assert!(matches!(
        d.seek(29_000_000),
        Err(Error::LimitExceeded {
            what: "movie index",
            ..
        })
    ));
}

#[test]
fn uneven_run_density() {
    let mut data = movie(32, 0, 160, 0);
    // The first 100 samples have one entry each, then one run covers the tail.
    for (kind, width, field) in [(b"ctts", 8, 0), (b"stsc", 12, 4)] {
        let positions = data
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == kind).then_some(i))
            .collect::<Vec<_>>();
        for pos in positions {
            data[pos + 8..pos + 12].copy_from_slice(&101u32.to_be_bytes());
            for i in 0..101 {
                let index = pos + 12 + i * width + field;
                let count = if i == 100 { 60u32 } else { 1 };
                data[index..index + 4].copy_from_slice(&count.to_be_bytes());
            }
        }
    }
    let mut full = open(&data, false);
    let mut paged = open(&data, true);
    for target in [3_400_000, 5_000_000, 1_700_000] {
        assert_eq!(full.seek(target).unwrap(), paged.seek(target).unwrap());
        for _ in 0..30 {
            assert_eq!(full.read_packet().unwrap(), paged.read_packet().unwrap());
        }
    }
    assert!(
        !full
            .reader
            .source
            .hints
            .iter()
            .any(|(_, h)| matches!(h, TransportHint::SeekTarget { len: 0, .. }))
    );
}

#[test]
fn recovery_short_reads_bound_buffer_work() {
    struct Short(usize);
    impl ByteSource for Short {
        fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.0 += buf.len();
            Ok(buf
                .len()
                .min(25)
                .min(66000usize.saturating_sub(pos as usize)))
        }
        fn size(&self) -> Option<u64> {
            Some(66000)
        }
        fn seekable(&self) -> bool {
            true
        }
    }
    let mut reader = StreamReader::new(Short(0));
    assert!(reader.scan_moof(&Limits::default()).unwrap().is_none());
    assert!(
        reader.source.0 < 220_000,
        "{} bytes initialized",
        reader.source.0
    );
}

fn playback_film(audio: u32) -> Vec<u8> {
    let mut data = film(audio);
    let start = data.windows(4).position(|w| w == b"stsz").unwrap() + 16;
    for entry in data[start..start + 4000].as_chunks_mut::<4>().0 {
        *entry = 32768u32.to_be_bytes();
    }
    data
}

#[test]
fn settled_playback() {
    for audio in [1, 4] {
        let data = playback_film(audio);
        let mut d = open(&data, false);
        while d.bytes_since_reset < 20_000_000 {
            d.read_packet().unwrap().unwrap();
        }
        assert!(d.track_states.values().all(|ts| {
            [(&ts.runs.chunks, 12), (&ts.runs.composition, 8)]
                .iter()
                .all(|(run, width)| {
                    run.as_ref()
                        .is_none_or(|r| r.background_range(*width).is_none())
                })
        }));
        for seconds in [601, 3603, 6607, 44] {
            d.reader.source.reads.clear();
            d.reader.source.hints.clear();
            d.seek(seconds * 1_000_000).unwrap();
            let reads = &d.reader.source.reads;
            for (_, hint) in &d.reader.source.hints {
                if let TransportHint::WillRead {
                    offset,
                    len,
                    priority: HintPriority::Now,
                } = hint
                    && *offset > 3_000_000
                {
                    assert!(
                        reads.contains(&(*offset, *len as usize)),
                        "unused page {offset}"
                    );
                }
            }
            eprintln!(
                "settled audio={audio} time={seconds} {} bytes {} reads",
                reads.iter().map(|r| r.1).sum::<usize>(),
                reads.len()
            );
            assert!(reads.len() <= if audio == 1 { 4 } else { 8 });
            assert!(reads.iter().all(|&(_, len)| len <= 16 * 1024));
        }
    }
}

#[test]
fn background_failures() {
    let data = playback_film(1);
    for mode in 0..4 {
        let mut d = open(&data, false);
        let mut reference = open(&data, false);
        let next = |d: &Mp4Demuxer<Input<'_>, HeapAllocator>| {
            d.track_states[&1]
                .runs
                .composition
                .as_ref()
                .unwrap()
                .background_range(8)
                .unwrap()
        };
        let (offset, len) = next(&d);
        d.bytes_since_reset = 2 * 1024 * 1024;
        assert_eq!(d.read_packet().unwrap(), reference.read_packet().unwrap());
        assert!(d.reader.source.hints.iter().any(|(_, h)| *h
            == TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Soon
            }));
        d.bytes_since_reset += 4 * len;
        if mode == 3 {
            d.remaining = 0;
        } else {
            let src = &mut d.reader.source;
            src.fail = src.calls + 1;
            src.interrupt = mode == 1;
            src.abort = mode == 2;
        }
        let budget = d.remaining;
        let result = d.read_packet();
        assert_eq!(next(&d), (offset, len));
        assert_eq!(budget, d.remaining);
        if mode == 2 {
            assert!(matches!(result, Err(Error::Io(IoError::Aborted))));
            assert_eq!(d.read_packet().unwrap(), reference.read_packet().unwrap());
            assert_eq!(next(&d).0, offset + len);
            continue;
        }
        assert_eq!(result.unwrap(), reference.read_packet().unwrap());
        d.bytes_since_reset += 4 * len;
        assert_eq!(d.read_packet().unwrap(), reference.read_packet().unwrap());
        if mode == 3 {
            assert_eq!(next(&d), (offset, len));
            for _ in 0..10_000 {
                match d.read_packet() {
                    Err(Error::LimitExceeded {
                        what: "movie index",
                        ..
                    }) => {
                        assert_eq!(next(&d), (offset, len));
                        return;
                    }
                    Ok(Some(packet)) => assert_eq!(Some(packet), reference.read_packet().unwrap()),
                    result => panic!("unexpected packet result {result:?}"),
                }
            }
            panic!("playback never requested the missing prefix");
        } else {
            assert_eq!(next(&d).0, offset + len);
        }
    }
}

#[test]
fn early_media() {
    let data = film(4);
    let second = data
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"trak")
        .nth(1)
        .unwrap()
        .0 as u64;
    for seconds in [601, 50] {
        let mut d = open(&data, false);
        let src = &mut d.reader.source;
        src.calls = 0;
        src.reads.clear();
        src.hints.clear();
        d.seek(seconds * 1_000_000).unwrap();
        let primary = &d.track_states[&1];
        let pos = primary
            .stbl_cursor
            .peek(&primary.sample_table, primary.edit_offset)
            .unwrap()
            .pos;
        let src = &d.reader.source;
        let first_audio = src
            .reads
            .iter()
            .position(|&(offset, _)| offset >= second)
            .unwrap();
        assert_eq!(first_audio, if seconds == 50 { 0 } else { 3 });
        if first_audio > 0 {
            for (_, hint) in &src.hints[1..=first_audio] {
                assert!(
                    matches!(hint, TransportHint::WillRead { offset, priority: HintPriority::Now, .. } if *offset < second)
                );
            }
        }
        assert!(
            src.hints.contains(&(
                first_audio,
                TransportHint::WillRead {
                    offset: pos,
                    len: 1,
                    priority: HintPriority::Now
                }
            )),
            "{:?} {:?}",
            src.reads,
            src.hints
        );
        let src = &mut d.reader.source;
        src.hints.clear();
        d.seek(seconds * 1_000_000).unwrap();
        assert!(matches!(
            d.reader.source.hints.as_slice(),
            [
                (_, TransportHint::SeekTarget { .. }),
                (_, TransportHint::WillRead { .. })
            ]
        ));
    }
    let d = open(&data, false);
    let src = &d.reader.source;
    let n = src
        .hints
        .iter()
        .find_map(|&(n, h)| {
            matches!(
                h,
                TransportHint::WillRead {
                    offset: 9,
                    len: 1,
                    priority: HintPriority::Now
                }
            )
            .then_some(n)
        })
        .unwrap();
    assert!(n < src.calls && src.reads[n].0 >= second);
}

#[test]
fn retry_four_audio_seek() {
    let data = film(4);
    let mut baseline = open(&data, false);
    let start = baseline.reader.source.calls;
    let expected = baseline.seek(601_000_000).unwrap();
    let reads = baseline.reader.source.calls - start;
    let packets = (0..20)
        .map(|_| baseline.read_packet().unwrap())
        .collect::<Vec<_>>();
    for interrupt in [true, false] {
        for failure in 1..=reads {
            let mut d = open(&data, false);
            d.reader.source.interrupt = interrupt;
            d.reader.source.fail = d.reader.source.calls + failure;
            assert!(matches!(d.seek(601_000_000), Err(Error::Io(_))));
            assert_eq!(
                d.read_packet().unwrap(),
                open(&data, false).read_packet().unwrap()
            );
            assert_eq!(d.seek(601_000_000).unwrap(), expected);
            for packet in &packets {
                assert_eq!(&d.read_packet().unwrap(), packet);
            }
        }
    }
}

thread_local! { pub(super) static PREPARATIONS: Cell<usize> = const { Cell::new(0) }; }

#[test]
fn resident_packets_skip_preparation() {
    let data = film(4);
    let mut d = open(&data, false);
    for time in [0, 601_000_000] {
        d.seek(time).unwrap();
        d.read_packet().unwrap().unwrap();
        PREPARATIONS.set(0);
        for _ in 0..100 {
            d.read_packet().unwrap().unwrap();
        }
        assert!(
            PREPARATIONS.get() < 5,
            "{} preparations",
            PREPARATIONS.get()
        );
    }
}

/// MP4-D37. A multi-window index below the threshold stays resident on seek.
#[test]
fn ordinary_index_packets_and_immediate_seeks() {
    let data = movie(32, 0, 11_000, 0);
    for packet_count in [0, 300] {
        let mut full = open(&data, false);
        let mut paged = open(&data, true);
        assert_eq!(full.tracks(), paged.tracks());
        for _ in 0..packet_count {
            assert_eq!(full.read_packet().unwrap(), paged.read_packet().unwrap());
        }
        for target in [390, 20, 260, 0, 85, 320, 150, 430, 1, 220, 0] {
            let before = full.reader.source.calls;
            let time = target * 1_000_000;
            assert_eq!(full.seek(time).unwrap(), paged.seek(time).unwrap());
            assert_eq!(full.reader.source.calls, before);
            assert_eq!(full.read_packet().unwrap(), paged.read_packet().unwrap());
        }
    }
    let mut full = open(&data, false);
    let mut paged = open(&data, true);
    loop {
        let packet = full.read_packet().unwrap();
        assert_eq!(packet, paged.read_packet().unwrap());
        if packet.is_none() {
            break;
        }
    }
}

#[test]
fn start_hint_preserves_playback() {
    let data = movie(32, 0, 500, 0);
    for tiny in [false, true] {
        for hint in [None, Some(-1), Some(0), Some(8_000_000), Some(i64::MAX)] {
            for action in [None, Some(8_000_000), Some(3_000_000)] {
                let mut a = open(&data, tiny);
                let mut b = hinted(&data, tiny, hint);
                assert_eq!(a.tracks(), b.tracks());
                if let Some(t) = action {
                    assert_eq!(a.seek(t).unwrap(), b.seek(t).unwrap());
                }
                loop {
                    let packet = a.read_packet().unwrap();
                    assert_eq!(packet, b.read_packet().unwrap());
                    if packet.is_none() {
                        break;
                    }
                }
            }
        }
    }
}

#[test]
fn start_hint_reuses_pages() {
    let data = film(4);
    let time = 3_603_000_000;
    let mut d = hinted(&data, false, Some(time));
    let src = &d.reader.source;
    assert!(src.hints.iter().any(|(call, h)| *call < src.calls
        && matches!(h,TransportHint::WillRead{len,..} if *len>256*1024)));
    assert!(
        !src.hints
            .iter()
            .any(|(_, h)| matches!(h,TransportHint::WillRead{offset,..} if *offset<3_000_000))
    );
    d.seek(time).unwrap();
    assert!(
        !d.reader
            .source
            .hints
            .iter()
            .any(|(_, h)| matches!(h, TransportHint::SeekTarget { len: 0, .. }))
    );
}

#[test]
fn start_hint_during_movie() {
    let data = movie(32, 0, 5000, 0);
    for time in [0, 80_000_000] {
        READ_CAP.set(16384);
        let mut d = hinted(&data, false, Some(time));
        READ_CAP.set(usize::MAX);
        let calls = d.reader.source.calls;
        if time > 0 {
            d.seek(time).unwrap();
        }
        let ts = &d.track_states[&1];
        let (pos, size) = ts.stbl_cursor.extent(&ts.sample_table).unwrap();
        assert!(d.reader.source.hints.iter().any(|(n, h)| *n < calls
            && *h
                == TransportHint::WillRead {
                    offset: pos,
                    len: size.into(),
                    priority: HintPriority::Now
                }));
    }
}

#[test]
fn start_hint_retry() {
    let data = movie(32, 0, 500, 0);
    let time = 8_000_000;
    for seek in [false, true] {
        let action = |d: &mut Mp4Demuxer<Input<'_>, HeapAllocator>| {
            if seek {
                d.seek(time)?;
            }
            d.read_packet()
        };
        let mut good = hinted(&data, true, Some(time));
        let before = good.reader.source.calls;
        let packet = action(&mut good).unwrap();
        for call in before + 1..=good.reader.source.calls {
            let mut d = hinted(&data, true, Some(time));
            d.reader.source.fail = call;
            assert!(matches!(
                action(&mut d),
                Err(Error::Io(IoError::Interrupted))
            ));
            assert_eq!(action(&mut d).unwrap(), packet);
        }
    }
}

#[test]
fn start_hint_open_errors() {
    let data = movie(32, 0, 1000, 0);
    READ_CAP.set(4096);
    for tiny in [false, true] {
        for time in [Some(0), Some(8_000_000)] {
            let good = hinted(&data, tiny, time);
            for fail in 1..=good.reader.source.calls {
                for abort in [false, true] {
                    let mut input = Input::new(&data);
                    input.fail = fail;
                    input.abort = abort;
                    let err = try_hint(input, time, Limits::default()).err().unwrap();
                    assert!(matches!(
                        (abort, err),
                        (true, Error::Io(IoError::Aborted))
                            | (false, Error::Io(IoError::Interrupted))
                    ));
                }
            }
            assert_eq!(hinted(&data, tiny, time).tracks(), good.tracks());
        }
    }
    READ_CAP.set(usize::MAX);
}

#[test]
fn start_hint_bad_tables_and_limits() {
    let data = movie(32, 0, 75, 0);
    let check = |bytes: &[u8], limit| {
        for tiny in [false, true] {
            TINY.set(tiny);
            let outcome = |time| -> Result<_, Error> {
                let mut d = try_hint(
                    Input::new(bytes),
                    time,
                    Limits {
                        max_box_size: limit,
                        ..Default::default()
                    },
                )?;
                Ok((d.seek(800_000)?, d.read_packet()?))
            };
            for time in [Some(0), Some(800_000), Some(i64::MAX)] {
                match (outcome(None), outcome(time)) {
                    (Ok(a), Ok(b)) => assert_eq!(a, b),
                    (Err(a), Err(b)) => {
                        assert_eq!(std::mem::discriminant(&a), std::mem::discriminant(&b))
                    }
                    pair => panic!("different outcomes {pair:?}"),
                }
            }
        }
    };
    check(&data, 2300);
    for cut in [1, 256, data.len() / 2] {
        check(&data[..data.len() - cut], 1 << 20);
    }
    for (kind, offset) in [(b"stsz", 12), (b"ctts", 8), (b"stco", 8), (b"stsc", 8)] {
        let mut bad = data.clone();
        let pos = bad.windows(4).position(|w| w == kind).unwrap() + offset;
        bad[pos..pos + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        check(&bad, 1 << 20);
    }
}

#[test]
fn start_hint_video_after_audio() {
    let mut data = movie(32, 0, 5000, 0);
    let moov = data.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let second = data
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"trak")
        .nth(1)
        .unwrap()
        .0
        - 4;
    data[moov + 8..].rotate_left(second - moov - 8);
    data.extend(atom(b"free", &[0; 32768]));
    let size = (data.len() - moov) as u32;
    data[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
    READ_CAP.set(16384);
    let d = hinted(&data, false, Some(0));
    READ_CAP.set(usize::MAX);
    let src = &d.reader.source;
    assert!(src.hints.iter().any(|(n,h)|*n<src.calls && matches!(h,TransportHint::WillRead{offset:18,..})));
}

/// MP4-D38. Each prediction parses the whole prefix, so rejected video tracks must not repeat it.
#[test]
fn start_hint_predicts_at_most_twice() {
    let mut tables = words(b"stts", &[0, 1, 1, 40]);
    tables.extend(words(b"stsc", &[0, 1, 1, 1, 1]));
    tables.extend(words(b"stsz", &[0, 4, 1]));
    tables.extend(words(b"stco", &[0, 1, 8]));
    let mut moov = track(2, tables);
    // Video tracks without a tkhd, which the parser drops.
    let mut handler = vec![0; 8];
    handler.extend(b"vide");
    let video = atom(b"trak", &atom(b"mdia", &atom(b"hdlr", &handler)));
    moov.extend(video.repeat(500));
    let mut data = atom(b"mdat", &[42; 64]);
    data.extend(atom(b"moov", &moov));
    data.extend(atom(b"free", &[0; 64]));
    READ_CAP.set(8192);
    let d = hinted(&data, false, Some(0));
    READ_CAP.set(usize::MAX);
    let src = &d.reader.source;
    let predictions = src
        .hints
        .iter()
        .filter(|(n, h)| *n < src.calls && matches!(h, TransportHint::WillRead { offset: 8, .. }))
        .count();
    assert!((1..=2).contains(&predictions), "{predictions} predictions");
}

#[test]
fn dense_runs_fit_movie_index() {
    let n = 6000u32;
    let mut times = vec![0, n];
    let mut offsets = vec![0, n];
    let mut chunks = vec![0, n / 3 * 2];
    let mut positions = vec![0, n / 3 * 2];
    for i in 0..n {
        times.extend([1, 40 + i % 2]);
        offsets.extend([1, i % 3]);
    }
    for i in 0..n / 3 * 2 {
        chunks.extend([i + 1, 1 + i % 2, 1]);
        positions.push(8 + i * 3 / 2);
    }
    let mut tables = words(b"stts", &times);
    tables.extend(words(b"ctts", &offsets));
    tables.extend(words(b"stsc", &chunks));
    tables.extend(words(b"stco", &positions));
    tables.extend(words(b"stsz", &[0, 1, n]));
    let mut data = atom(b"mdat", &vec![42; n as usize]);
    data.extend(atom(b"moov", &track(1, tables)));
    let mut reference = open(&data, false);
    TINY.set(true);
    let limits = Limits {
        max_box_size: 80_000,
        ..Limits::default()
    };
    let mut d = try_hint(Input::new(&data), None, limits).unwrap();
    for _ in 0..n {
        let packet = d.read_packet().unwrap();
        assert!(packet.is_some());
        assert_eq!(packet, reference.read_packet().unwrap());
    }
    assert!(d.read_packet().unwrap().is_none());
    assert_eq!(
        d.seek(242_000_000).unwrap(),
        reference.seek(242_000_000).unwrap()
    );
    assert_eq!(d.read_packet().unwrap(), reference.read_packet().unwrap());
}

#[test]
fn partial_run_entries_with_huge_counts() {
    let mut tables = Vec::new();
    for (kind, values) in [
        (b"stts", vec![0, u32::MAX, 2, 40, 99]),
        (b"ctts", vec![0, u32::MAX, 2, 1, 99]),
        (b"stsc", vec![0, u32::MAX, 1, 2, 1, 99, 10]),
    ] {
        tables.extend(words(kind, &values));
    }
    tables.extend(words(b"stco", &[0, 1, 8]));
    tables.extend(words(b"stsz", &[0, 1, 2]));
    let mut data = atom(b"mdat", &[1, 2]);
    data.extend(atom(b"moov", &track(1, tables)));
    for tiny in [false, true] {
        TINY.set(tiny);
        let limits = Limits {
            max_box_size: 1024,
            ..Limits::default()
        };
        let mut d = try_hint(Input::new(&data), None, limits).unwrap();
        assert!(d.read_packet().unwrap().is_some());
        assert!(d.read_packet().unwrap().is_some());
        assert!(d.read_packet().unwrap().is_none());
        assert!(
            d.diagnostics
                .iter()
                .all(|diag| !matches!(diag.rule, "MP4-D17" | "MP4-D18" | "MP4-D19"))
        );
    }
}

#[test]
fn repeated_track_after_large_table() {
    let mut data = movie(32, 0, 75, 0);
    let moov = data.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let mut duplicate = track(1, atom(b"stts", &vec![0; 256 * 1024]));
    // Put mdia before tkhd so the walker discovers the duplicate after stts.
    duplicate[8..].rotate_left(24);
    data.extend(duplicate);
    let size = (data.len() - moov) as u32;
    data[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
    assert_eq!(open(&data, true).tracks().len(), 2);
}

// The first stts is exactly 256 KiB. The second spans more than one header window.
fn complete_tables() -> Vec<u8> {
    let mut moov = Vec::new();
    for (id, n) in [(1, 32766), (2, 4096), (3, 16)] {
        let mut runs = vec![0, n];
        for i in 0..n {
            runs.extend([1, 40 + i % 2]);
        }
        let mut tables = words(b"stts", &runs);
        tables.extend(words(b"stss", &[0, 3, 1, 5, 10]));
        tables.extend(words(b"ctts", &[1 << 24, 2, 8, 2, n - 8, u32::MAX]));
        tables.extend(words(b"stsc", &[0, 1, 1, n, 1]));
        tables.extend(words(b"stsz", &[0, 1, n]));
        tables.extend(words(b"stco", &[0, 1, 8]));
        moov.extend(track(id, tables));
        // Keep the next track header outside the current read window.
        if id != 3 {
            moov.extend(atom(b"free", &vec![0; 16384]));
        }
    }
    let mut data = atom(b"mdat", &vec![42; 32766]);
    data.extend(atom(b"moov", &moov));
    data
}

#[test]
fn postponed_tables() {
    let data = complete_tables();
    let offsets = |kind: &[u8; 4]| {
        data.windows(4)
            .enumerate()
            .filter(|(_, w)| *w == kind)
            .map(|(i, _)| (i - 4) as u64)
            .collect::<Vec<_>>()
    };
    let tracks = offsets(b"trak");
    let tables = offsets(b"stts");
    for time in [None, Some(800_000)] {
        compare_with_hint(&data, time);
        let d = hinted(&data, true, time);
        let src = &d.reader.source;
        let header_read = |pos| {
            src.reads
                .iter()
                .position(|&(start, n)| start <= pos && pos + 8 <= start + n as u64)
                .unwrap()
        };
        for &pos in &tables[..2] {
            let len = u32::from_be_bytes(data[pos as usize..][..4].try_into().unwrap()) as u64;
            let next = pos + len;
            let now = |offset, len| TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Now,
            };
            let index = src
                .hints
                .iter()
                .position(|(_, h)| *h == now(pos, len))
                .unwrap();
            let call = src.hints[index].0;
            assert_eq!(
                src.hints[index - 1],
                (call, now(next, (data.len() as u64 - next).min(16384)))
            );
            let reads = src
                .reads
                .iter()
                .enumerate()
                .filter(|(_, (start, n))| *start >= pos && *start < next && *n > 0)
                .collect::<Vec<_>>();
            assert_eq!(reads.len(), 1);
            let (read, range) = reads[0];
            assert_eq!(*range, (pos, len as usize));
            assert!(call <= read);
            if time.is_some() && pos == tables[0] {
                assert!(read < header_read(tracks[1]));
            } else {
                assert!(header_read(tracks[1]) < read && header_read(tracks[2]) < read);
            }
        }
        for kind in [b"stss", b"ctts"] {
            let pos = offsets(kind)[0];
            assert!(
                src.reads
                    .contains(&(pos, if kind == b"stss" { 28 } else { 32 }))
            );
        }
    }
}

#[test]
fn postponed_read_errors() {
    let data = complete_tables();
    let good = open(&data, true);
    let fail = good
        .reader
        .source
        .reads
        .iter()
        .position(|&(_, n)| n == 256 * 1024)
        .unwrap()
        + 1;
    for (abort, eof) in [(true, false), (false, false), (false, true)] {
        let mut input = Input::new(&data);
        input.fail = fail;
        input.abort = abort;
        input.eof = eof;
        let err = try_hint(input, None, Limits::default()).err().unwrap();
        match (abort, eof) {
            (true, _) => assert!(matches!(err, Error::Io(IoError::Aborted))),
            (_, true) => {
                assert!(matches!(err, Error::InvalidHeader(s) if s == "truncated moov child"))
            }
            _ => assert!(matches!(err, Error::Io(IoError::Interrupted))),
        }
        assert_eq!(open(&data, true).tracks(), good.tracks());
    }
}
mod interleave;

fn page_film(n: u32) -> Vec<u8> {
    let mut tables = words(b"stts", &[0, 1, n, 1]);
    tables.extend(words(b"stsc", &[0, 1, 1, 1, 1]));
    let mut sizes = vec![0, 0, n];
    sizes.resize(3 + n as usize, 1);
    tables.extend(words(b"stsz", &sizes));
    let mut offsets = vec![0, n];
    offsets.extend(8..8 + n);
    tables.extend(words(b"stco", &offsets));
    let mut data = atom(b"mdat", &vec![42; n as usize]);
    data.extend(atom(b"moov", &track(1, tables)));
    data
}

#[test]
fn page_reads_per_film() {
    for tiny in [false, true] {
        TINY.set(tiny);
        let page = paged_index::page_size() as usize;
        let n = page * 36 / 4;
        let data = page_film(n as u32);
        let mut d = open(&data, tiny);
        let calls = d.reader.source.calls;
        let bytes = d.reader.source.bytes;
        assert_eq!(
            d.reader
                .source
                .reads
                .iter()
                .rev()
                .take(2)
                .map(|r| r.1)
                .collect::<Vec<_>>(),
            [page; 2]
        );
        for _ in 0..n {
            d.read_packet().unwrap().unwrap();
        }
        let src = &d.reader.source;
        let index_reads = src.calls - calls - n + 2;
        let index_bytes = src.bytes - bytes - n + 2 * page;
        eprintln!("page={page} index reads={index_reads} bytes={index_bytes}");
        assert_eq!(index_bytes, n * 8);
        let hints = d
            .reader
            .source
            .hints
            .iter()
            .filter_map(|(_, h)| match h {
                TransportHint::WillRead {
                    offset,
                    len,
                    priority: HintPriority::Soon,
                } if *offset > n as u64 + 8 => Some((*offset, *len as usize)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(hints.len(), 10);
        assert_eq!(hints.iter().filter(|r| r.1 == 8 * page).count(), 8);
        assert_eq!(
            hints,
            src.reads[calls..]
                .iter()
                .copied()
                .filter(|r| r.1 > 1)
                .collect::<Vec<_>>()
        );
        let mut seek = open(&data, tiny);
        let pos = page as i64 * 2 * 1000;
        for d in [&mut seek, &mut d] {
            d.reader.source.reads.clear();
            d.seek(pos).unwrap();
            assert_eq!(d.reader.source.reads.len(), 2);
            assert!(d.reader.source.reads.iter().all(|r| r.1 == page));
        }
        assert_eq!(seek.reader.source.reads, d.reader.source.reads);
        assert_eq!(index_reads, 12);
    }
}

#[test]
fn page_budget_fallback() {
    let data = page_film(288);
    let mut d = open(&data, true);
    d.remaining = 0;
    let calls = d.reader.source.calls;
    for _ in 0..288 {
        d.read_packet().unwrap().unwrap();
    }
    assert_eq!(d.reader.source.calls - calls, 288 + 70);
}

#[test]
fn sequential_at_two_mib() {
    let data = playback_film(1);
    let mut d = open(&data, false);
    let count = |d: &Mp4Demuxer<Input<'_>, HeapAllocator>| {
        d.reader
            .source
            .hints
            .iter()
            .filter(|(_, h)| *h == TransportHint::Sequential)
            .count()
    };
    let threshold = 2 * 1024 * 1024;
    d.record_payload_bytes_read(threshold - 1);
    assert_eq!(count(&d), 0);
    d.record_payload_bytes_read(1);
    assert_eq!(count(&d), 1);
    d.record_payload_bytes_read(4 * threshold);
    assert_eq!(count(&d), 1);
    d.seek(0).unwrap();
    d.bytes_since_reset = threshold as u64;
    d.playback_index().unwrap();
    assert!(matches!(
        d.reader.source.hints.last(),
        Some((
            _,
            TransportHint::WillRead {
                priority: HintPriority::Soon,
                ..
            }
        ))
    ));
    d.record_payload_bytes_read(1);
    assert_eq!(count(&d), 2);
    d.resume(Input::new(&data), Timeline::Continues).unwrap();
    d.record_payload_bytes_read(threshold);
    assert_eq!(count(&d), 1);
}
mod distant;
mod early_landing;
mod pcm;
mod resident;
