// SPDX-License-Identifier: MPL-2.0
//! Openings on a distant server, counted in round trips.
use super::*;

/// What is announced or asked for arrives one round trip later, however much it is.
pub(super) struct Distant<'a> {
    pub(super) input: Input<'a>,
    pub(super) now: u32,
    piece: usize,
    /// How much comes in one round trip. A longer part takes more of them.
    pub(super) speed: u64,
    /// Bring the rest of a short index at once.
    whole: bool,
    /// Start, end and time of arrival. They don't overlap.
    pub(super) coming: Vec<(u64, u64, u32)>,
}

impl<'a> Distant<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self {
            input: Input::new(data),
            now: 0,
            piece: usize::MAX,
            speed: u64::MAX,
            whole: false,
            coming: vec![],
        }
    }

    /// Asks for what is not coming yet.
    fn ask(&mut self, mut start: u64, end: u64) {
        while start < end {
            if let Some(c) = self.coming.iter().find(|c| (c.0..c.1).contains(&start)) {
                start = c.1;
                continue;
            }
            let later = self.coming.iter().map(|c| c.0).filter(|&at| at > start);
            let stop = later.min().map_or(end, |at| at.min(end));
            let trips = 1 + ((stop - start) / self.speed) as u32;
            self.coming.push((start, stop, self.now + trips));
            start = stop;
        }
    }
}

impl ByteSource for Distant<'_> {
    fn size(&self) -> Option<u64> {
        self.input.size()
    }
    fn seekable(&self) -> bool {
        true
    }
    fn resident(&self, mut offset: u64, len: u64) -> bool {
        let end = offset + len;
        let here = |at| {
            let mut there = self.coming.iter().filter(|c| c.2 <= self.now);
            there.find(|c| (c.0..c.1).contains(&at)).map(|c| c.1)
        };
        while offset < end {
            let Some(next) = here(offset) else {
                return false;
            };
            offset = next;
        }
        true
    }
    fn hint(&mut self, hint: TransportHint) {
        if let TransportHint::WillRead {
            offset,
            len,
            priority: HintPriority::Now,
        } = hint
        {
            // A short probe only brings its first piece, even if the whole box was requested.
            let len = if self.input.calls == 1 {
                len.min(READ_CAP.get() as u64)
            } else {
                len
            };
            self.ask(offset, offset + len);
        }
        if let TransportHint::Keep { offset, len } = hint
            && self.whole
        {
            self.ask(offset, offset + len);
        }
        self.input.hint(hint);
    }
    /// Returns what comes first, like a source that reads from a network.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        assert!(
            !self.input.abort || self.input.fail == 0 || self.input.calls < self.input.fail,
            "read after an abort"
        );
        let end = (offset + buf.len().min(READ_CAP.get()) as u64).min(self.input.data.len() as u64);
        if offset >= end {
            return Ok(0);
        }
        self.ask(offset, end);
        let first = self.coming.iter().find(|c| (c.0..c.1).contains(&offset));
        let Some(&(_, stop, time)) = first else {
            return Ok(0);
        };
        self.now = self.now.max(time);
        let n = (stop.min(end) - offset) as usize;
        let n = if self.input.calls >= 2 {
            n.min(self.piece)
        } else {
            n
        };
        self.input.read_at(offset, &mut buf[..n])
    }
}

/// How many round trips it takes to open a film, and how many until its first packet is there.
fn opening(data: &[u8], start_time_us: Option<i64>) -> [u32; 2] {
    let source = Distant::new(data);
    let options = crate::any::OpenOptions {
        start_time_us,
        ..Default::default()
    };
    let mut d = Mp4Demuxer::open_with(source, HeapAllocator, Limits::default(), &options).unwrap();
    let open = d.reader.source.now;
    if let Some(time) = start_time_us.filter(|&t| t > 0) {
        d.seek(time).unwrap();
    }
    d.read_packet().unwrap().unwrap();
    [open, d.reader.source.now]
}

type Packets = Vec<(u32, Option<i64>, Vec<u8>)>;

/// Opens a film at one hour and reads on. The number is how many round trips the first packet took.
fn at_one_hour(data: &[u8], whole: bool) -> (Distant<'_>, u32, Packets) {
    let time = 3_603_000_000;
    let mut source = Distant::new(data);
    source.whole = whole;
    let options = crate::any::OpenOptions {
        start_time_us: Some(time),
        ..Default::default()
    };
    let mut d = Mp4Demuxer::open_with(source, HeapAllocator, Limits::default(), &options).unwrap();
    d.seek(time).unwrap();
    let mut trips = None;
    let packets = (0..50).map(|_| {
        let p = d.read_packet().unwrap().unwrap();
        trips.get_or_insert(d.reader.source.now);
        (p.track_id, p.pts, p.data.to_vec())
    });
    let packets = packets.collect();
    (d.reader.source, trips.unwrap(), packets)
}

/// MP4-D52. The rest of a short index is announced, and with it there is no more going from part to part.
#[test]
fn rest_of_a_short_index() {
    // The announcements come before the first read of the walk.
    let rest = |source: &Distant<'_>| {
        let mut before = source.input.hints.iter().take_while(|h| h.0 <= 2);
        before.find_map(|&(_, hint)| match hint {
            TransportHint::Keep { offset, len } => Some((offset, offset + len)),
            _ => None,
        })
    };
    let short = film_in_chunks(1, Some(1000));
    let (_, parts, expected) = at_one_hour(&short, false);
    let (source, whole, packets) = at_one_hour(&short, true);
    assert!(packets == expected);
    assert!(whole < parts, "{whole} instead of {parts} round trips");
    let (start, end) = rest(&source).unwrap();
    assert!(start < short.len() as u64 - (3 << 20));
    assert_eq!(end, short.len() as u64);
    // Of a long one the parts that matter come first (MP4-D43).
    let long = film(4);
    assert!(long.len() > 8 << 20);
    assert_eq!(rest(&at_one_hour(&long, true).0), None);
}

/// MP4-D44. Include half-second chunks, whose offset tables fall below 256 KiB.
#[test]
fn round_trips() {
    // Until the film is open, and until its first packet is there: from the start, then at one hour.
    for (audio, chunks, start, hour) in [
        (1, None, [4, 4], [4, 5]),
        (4, None, [6, 6], [6, 7]),
        (1, Some(14_400), [4, 4], [4, 5]),
        (4, Some(14_400), [7, 7], [7, 8]),
    ] {
        let data = film_in_chunks(audio, chunks);
        for (time, most) in [(None, start), (Some(0), start), (Some(3_603_000_000), hour)] {
            let trips = opening(&data, time);
            eprintln!("audio={audio} chunks={chunks:?} {time:?}: {trips:?} trips");
            assert!(trips[0] <= most[0] && trips[1] <= most[1]);
        }
    }
}

fn same_movie(data: &[u8], tiny: bool, piece: usize, damaged: bool) {
    TINY.set(tiny);
    let plain = try_hint(Input::new(data), None, Limits::default());
    // The top-level parser needs an eight-byte header in its first piece.
    READ_CAP.set(if tiny {
        piece.clamp(8, 1000)
    } else {
        usize::MAX
    });
    let mut src = Distant::new(data);
    src.piece = piece;
    let remote = Mp4Demuxer::open(src, HeapAllocator, Limits::default());
    READ_CAP.set(usize::MAX);
    let (mut a, mut b) = match (plain, remote) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(a), Err(b)) if damaged => return assert_eq!(format!("{a:?}"), format!("{b:?}")),
        (a, b) => panic!("open {:?} vs {:?}", a.err(), b.err()),
    };
    assert_eq!(a.tracks(), b.tracks());
    if !damaged {
        let size = paged_index::page_size() + 64;
        let windows = b
            .reader
            .source
            .input
            .hints
            .iter()
            .filter(|(_, h)| matches!(h,TransportHint::WillRead{len,..} if *len==size))
            .count();
        assert!(windows > 0, "no scout windows, piece {piece}");
    }
    if !tiny {
        // Keep the arrival list small while comparing millions of single-byte samples.
        b.reader.source.coming.retain(|c| c.0 >= 3_000_008);
        b.reader.source.coming.insert(0, (0, 3_000_008, 0));
    }
    for (seek, limit) in [
        (None, 7),
        (Some(0), usize::MAX),
        (Some(800_000), 7),
        (Some(3_603_000_000), 10),
        (Some(0), 7),
    ] {
        if let Some(time) = seek {
            assert_eq!(
                a.seek(time).map_err(|e| format!("{e:?}")),
                b.seek(time).map_err(|e| format!("{e:?}"))
            );
        }
        for _ in 0..limit {
            let x = a.read_packet().map_err(|e| format!("{e:?}"));
            let y = b.read_packet().map_err(|e| format!("{e:?}"));
            assert_eq!(x, y);
            if !matches!(x, Ok(Some(_))) {
                break;
            }
        }
    }
    assert_eq!(a.take_diagnostics(), b.take_diagnostics());
}

#[test]
fn long_movies() {
    for audio in [1, 4] {
        for chunks in [None, Some(14_400)] {
            same_movie(&film_in_chunks(audio, chunks), false, usize::MAX, false);
        }
    }
}

fn unusual_movies() -> Vec<Vec<u8>> {
    let mut tables = words(b"stts", &[0, 1, 75, 40]);
    tables.extend(atom(b"free", &[0; 110]));
    tables.extend(words(b"stsc", &[0, 1, 1, 75, 1]));
    tables.extend(atom(b"what", &[0; 115]));
    tables.extend(words(b"stsz", &[0, 1, 75]));
    tables.extend(words(b"stco", &[0, 1, 8]));
    tables.extend(atom(b"tail", &[0; 10]));
    let first = track(1, tables.clone());
    let mut second = track(2, tables.clone());
    second[8..].rotate_left(24);
    let mut wide = 1u32.to_be_bytes().to_vec();
    wide.extend(b"free");
    wide.extend(16u64.to_be_bytes());
    let udta = atom(b"udta", &vec![0; 300_000]);
    let mut result = vec![];
    for middle in [wide, udta.clone(), track(1, tables)] {
        let mut moov = first.clone();
        moov.extend(middle);
        moov.extend(&second);
        moov.extend(&udta);
        moov.extend(b"\0\0\0\0free");
        let mut data = atom(b"mdat", &[42; 75]);
        data.extend(atom(b"moov", &moov));
        result.push(data);
    }
    result
}

#[test]
fn short_pieces() {
    let mut films = unusual_movies();
    films.push(complete_tables());
    films.push(front_movie(300));
    for bits in [0, 4, 8, 16, 32] {
        for version in [0, 1] {
            films.push(movie(bits, version, 75, 0));
        }
    }
    for (i, data) in films.iter().enumerate() {
        if let Some(dir) = std::env::var_os("MP4_CORPUS") {
            let mut seed = vec![16, 63, 0, 2, 0, 0, 0, 0];
            seed.extend(data);
            std::fs::write(std::path::Path::new(&dir).join(format!("movie-{i}")), seed).unwrap();
        }
        for piece in [1, 7, 1000] {
            same_movie(data, true, piece, false);
        }
    }
}

#[test]
fn damaged_movies() {
    let good = movie(32, 0, 75, 0);
    let fields: Vec<_> = good
        .windows(4)
        .enumerate()
        .filter(|(_, w)| {
            matches!(
                *w,
                b"moov"
                    | b"trak"
                    | b"mdia"
                    | b"minf"
                    | b"stbl"
                    | b"tkhd"
                    | b"stts"
                    | b"stsc"
                    | b"stsz"
                    | b"ctts"
                    | b"stco"
                    | b"co64"
            )
        })
        .map(|(i, _)| i - 4)
        .collect();
    let mut seed = 19u32;
    let mut draw = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as usize
    };
    for i in 0..300 {
        let mut data = good.clone();
        if i % 5 == 0 {
            data.truncate(draw() % good.len());
        } else {
            let pos = fields[draw() % fields.len()] + draw() % 20;
            data[pos] ^= (draw() as u8).max(1);
        }
        same_movie(&data, true, 1000, true);
    }
}

#[test]
fn abort_each_read() {
    TINY.set(true);
    READ_CAP.set(8);
    let data = movie(32, 0, 75, 0);
    for fail in 1..=40 {
        let mut src = Distant::new(&data);
        src.input.fail = fail;
        src.input.abort = true;
        let result = Mp4Demuxer::open(src, HeapAllocator, Limits::default());
        assert!(
            matches!(result, Err(Error::Io(IoError::Aborted))),
            "read {fail}"
        );
    }
    READ_CAP.set(usize::MAX);
}

fn front_movie(n: u32) -> Vec<u8> {
    let mut data = page_film(n);
    let media = n as usize + 8;
    data.rotate_left(media);
    let end = data.len() - media;
    let first = end - 4 * n as usize;
    for (i, entry) in data[first..end]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        entry.copy_from_slice(&((end + 8 + i) as u32).to_be_bytes());
    }
    data
}

#[test]
fn first_picture() {
    let data = front_movie(150_000);
    for time in [None, Some(0)] {
        let [open, packet] = opening(&data, time);
        assert_eq!(open, packet);
    }
    let announced = |data: &[u8], end: u64, start_time_us| {
        let options = crate::any::OpenOptions {
            start_time_us,
            ..Default::default()
        };
        let d = Mp4Demuxer::open_with(
            Distant::new(data),
            HeapAllocator,
            Limits::default(),
            &options,
        )
        .unwrap();
        d.reader.source.input.hints.iter().any(|(_,hint)| matches!(hint,TransportHint::WillRead{offset,len:65536,priority:HintPriority::Now} if *offset==end))
    };
    let end = (data.len() - 150_008) as u64;
    assert!(announced(&data, end, None));
    assert!(!announced(&data, end, Some(1_000_000)));
    let mut behind = page_film(150_000);
    let end = behind.len() as u64;
    behind.extend(atom(b"free", &vec![0; 65536]));
    assert!(!announced(&behind, end, None));
}

/// Even the top-level probe can be shorter than a box header. The two sources must agree
/// before the walk starts too.
#[test]
fn short_top_level_header() {
    TINY.set(true);
    let data = front_movie(300);
    for piece in [1, 7] {
        READ_CAP.set(piece);
        let plain = try_hint(Input::new(&data), None, Limits::default()).err();
        let remote = Mp4Demuxer::open(Distant::new(&data), HeapAllocator, Limits::default()).err();
        assert_eq!(format!("{plain:?}"), format!("{remote:?}"));
    }
    READ_CAP.set(usize::MAX);
}

/// A server can claim more than it has. Only what the walk needs has to be there, near or far.
#[test]
fn less_than_claimed() {
    TINY.set(true);
    let mut data = movie(32, 0, 8, 0);
    let moov = 8 * 32 + 64 + 8;
    let tail = atom(b"udta", &[0; 100]);
    data.extend(&tail);
    let size = (data.len() - moov) as u32;
    data[moov..moov + 4].copy_from_slice(&size.to_be_bytes());
    for cap in [8, 1000, usize::MAX] {
        READ_CAP.set(cap);
        for missing in 0..data.len() - moov {
            let there = &data[..data.len() - missing];
            let mut near = Input::new(there);
            near.missing = missing as u64;
            let mut far = Distant::new(there);
            far.input.missing = missing as u64;
            let near = try_hint(near, None, Limits::default()).err();
            let far = Mp4Demuxer::open(far, HeapAllocator, Limits::default()).err();
            assert_eq!(
                near.is_none(),
                far.is_none(),
                "{missing} missing, cap {cap}"
            );
            // The walk looks at 32 bytes of the last box, not at the rest.
            assert_eq!(
                near.is_none(),
                missing <= tail.len() - 32,
                "{missing} missing, cap {cap}"
            );
        }
    }
    READ_CAP.set(usize::MAX);
}
