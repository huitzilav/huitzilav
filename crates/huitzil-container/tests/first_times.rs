// SPDX-License-Identifier: MPL-2.0
//! MP4-D30, MP4-D63 and MKV-D59: what an open learns from the first packets of a film, such as when
//! its tracks begin, doesn't depend on the pieces in which the file arrives.
#![forbid(unsafe_code)]
#![cfg(all(feature = "isobmff", feature = "matroska"))]
use huitzil_container::{
    Timeline,
    any::OpenOptions,
    isobmff::{Error, Mp4Demuxer},
    matroska::{self, MkvDemuxer},
};
use huitzil_core::{
    ByteSource, HeapAllocator, IoError, Limits, Packet, Rational, TrackKind, VideoParams,
};
use std::{cell::Cell, rc::Rc};

/// 23.976 pictures per second on a clock of 16 kHz that was rounded to milliseconds before, in
/// fragments of half a second. Its picture header claims 25.
const FILM: &[u8] = include_bytes!("fixtures/fragments_23976.mp4");
/// Pictures and sound have fragments of their own.
const SEPARATE: &[u8] = include_bytes!("fixtures/separate_moofs.mp4");
const RATE: Option<Rational> = Some(Rational::new(24000, 1001));

/// Gives at most `piece` bytes for each read, like a network connection does.
struct Pieces {
    data: Rc<[u8]>,
    piece: usize,
    seekable: bool,
    /// How far the film was read.
    read: Rc<Cell<usize>>,
    /// One read ends here.
    cut: usize,
    /// The first read that starts here or behind fails, once.
    fails_at: usize,
    stopped: Rc<Cell<bool>>,
}
impl ByteSource for Pieces {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let at = offset as usize;
        assert!(self.seekable || at >= self.read.get(), "read backwards");
        if at >= self.fails_at {
            self.fails_at = usize::MAX;
            return Err(IoError::Interrupted);
        }
        let rest = self.data.get(at..).unwrap_or_default();
        let cut = self.cut.checked_sub(at).filter(|&n| n > 0);
        let n = (rest.len().min(buf.len()))
            .min(self.piece)
            .min(cut.unwrap_or(usize::MAX));
        buf[..n].copy_from_slice(&rest[..n]);
        self.read.set(self.read.get().max(at + n));
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        self.seekable.then_some(self.data.len() as u64)
    }
    fn seekable(&self) -> bool {
        self.seekable
    }
    fn aborted(&self) -> bool {
        self.stopped.get()
    }
}

fn pieces(data: &[u8], piece: usize) -> Pieces {
    Pieces {
        data: data.into(),
        piece,
        seekable: false,
        read: Rc::default(),
        cut: 0,
        fails_at: usize::MAX,
        stopped: Rc::default(),
    }
}
type Film = Mp4Demuxer<Pieces, HeapAllocator>;
fn open(source: Pieces) -> Film {
    Mp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap()
}
fn video(d: &Film) -> &VideoParams {
    let mut tracks = d.tracks().iter();
    let track = tracks.find(|t| t.kind == TrackKind::Video).unwrap();
    track.codec.video.as_ref().unwrap()
}
fn packets(d: &mut Film) -> Vec<Packet> {
    std::iter::from_fn(|| d.read_packet().unwrap()).collect()
}
/// Where the box `name` starts, the `nth` one of them.
fn place(film: &[u8], name: &[u8; 4], nth: usize) -> usize {
    let mut found = (4..film.len()).filter(|&at| film[at..].starts_with(name));
    found.nth(nth).unwrap() - 4
}

#[test]
fn the_rate_does_not_depend_on_how_the_file_arrives() {
    let mut whole = open(pieces(FILM, usize::MAX));
    assert_eq!(video(&whole).frame_rate, RATE);
    let times = whole.first_times().unwrap();
    assert!(times.starts.iter().all(Option::is_some));
    let expected = packets(&mut whole);
    assert!(expected.len() > 60);
    for seekable in [false, true] {
        for piece in [100, 1000, 1400, 4096] {
            let mut source = pieces(FILM, piece);
            source.seekable = seekable;
            let mut d = open(source);
            assert_eq!(video(&d).frame_rate, RATE, "{piece} {seekable}");
            assert_eq!(d.first_times().unwrap(), times);
            assert_eq!(packets(&mut d), expected);
        }
    }
}

#[test]
fn a_header_may_arrive_in_pieces() {
    let expected = packets(&mut open(pieces(FILM, usize::MAX)));
    for seekable in [false, true] {
        for piece in 1..17 {
            let mut source = pieces(FILM, piece);
            source.seekable = seekable;
            let mut d = open(source);
            assert_eq!(video(&d).frame_rate, RATE, "{piece} {seekable}");
            assert_eq!(packets(&mut d), expected);
            // Also in front of `moov`, and that of a `uuid` box is longer.
            let (kind, rest) = FILM.split_at(place(FILM, b"moov", 0));
            let mut source = pieces(&[kind, &uuid(), rest].concat(), piece);
            source.seekable = seekable;
            assert_eq!(video(&open(source)).frame_rate, RATE, "{piece} {seekable}");
        }
    }
}

/// Only the first fragment is waited for, and nothing of its pictures.
#[test]
fn no_more_than_the_first_fragment_is_read() {
    let end = place(FILM, b"mdat", 0);
    let source = pieces(FILM, 100);
    let read = source.read.clone();
    assert_eq!(video(&open(source)).frame_rate, RATE);
    assert!((end..end + 100).contains(&read.get()), "{}", read.get());
}

#[test]
fn an_app_can_refuse_to_wait_for_it() {
    let source = pieces(FILM, 100);
    let read = source.read.clone();
    let mut options = OpenOptions::default();
    options.late_fragments = true;
    let mut d = Mp4Demuxer::open_with(source, HeapAllocator, Limits::default(), &options).unwrap();
    assert!(read.get() <= place(FILM, b"moof", 0) + 100);
    assert_ne!(video(&d).frame_rate, RATE);
    assert_eq!(packets(&mut d), packets(&mut open(pieces(FILM, 100))));
}

/// As in the header before. The times would be wrong if the open went on without the fragment.
#[test]
fn a_failure_while_waiting_ends_the_open() {
    let fragment = place(FILM, b"moof", 0);
    for at in [fragment, fragment + 10, fragment + 300] {
        let mut source = pieces(FILM, 50);
        source.fails_at = at;
        let result = Mp4Demuxer::open(source, HeapAllocator, Limits::default());
        assert!(matches!(result, Err(Error::Io(IoError::Interrupted))));
        // The film ends there.
        let mut d = open(pieces(&FILM[..at], 50));
        assert_ne!(video(&d).frame_rate, RATE);
        while let Ok(Some(_)) = d.read_packet() {}
    }
}

/// The longest header there is, that of a `uuid` box with a long size.
fn uuid() -> Vec<u8> {
    [&[0, 0, 0, 1][..], b"uuid", &40u64.to_be_bytes(), &[7; 24]].concat()
}
/// The box `name` and what is in it.
fn part<'a>(film: &'a [u8], name: &[u8; 4], nth: usize) -> &'a [u8] {
    let at = place(film, name, nth);
    let size = u32::from_be_bytes(film[at..at + 4].try_into().unwrap());
    &film[at..at + size as usize]
}

/// A read that ends just in front of a fragment, in it or behind it changes nothing.
#[test]
fn what_an_open_finds_does_not_depend_on_where_a_read_ends() {
    // The same with sound that comes much later than the pictures.
    let first = place(SEPARATE, b"moof", 0);
    let pictures = [part(SEPARATE, b"moof", 0), part(SEPARATE, b"mdat", 0)].concat();
    let late = [&SEPARATE[..first], &pictures.repeat(9), &SEPARATE[first..]].concat();
    let (header, fragments) = FILM.split_at(place(FILM, b"moof", 0));
    let between = [header, &uuid(), fragments].concat();
    for film in [FILM, SEPARATE, &late, &between] {
        let mut seekable = pieces(film, usize::MAX);
        seekable.seekable = true;
        let mut d = open(seekable);
        let (tracks, times) = (d.tracks().to_vec(), d.first_times().unwrap());
        assert!(times.starts.iter().all(Option::is_some));
        let first = place(film, b"moof", 0);
        let end = place(film, b"mdat", 0);
        let last = place(
            film,
            b"mdat",
            film.windows(4).filter(|w| w == b"mdat").count() - 1,
        );
        let cuts = (first - 20..end + 20).chain((end + 20..last).step_by(97));
        for cut in cuts {
            let mut source = pieces(film, usize::MAX);
            source.cut = cut;
            let mut d = open(source);
            assert_eq!(d.tracks(), tracks, "{cut}");
            assert_eq!(d.first_times().unwrap(), times, "{cut}");
        }
    }
}

/// A track can have an empty part in front of that with its samples. Its time doesn't count.
#[test]
fn an_empty_part_says_nothing() {
    let add = |bytes: &mut [u8], n: u32| {
        let old = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        bytes[..4].copy_from_slice(&(old + n).to_be_bytes());
    };
    let mut film = FILM.to_vec();
    let (moof, traf) = (place(FILM, b"moof", 0), place(FILM, b"traf", 0));
    let decode_time = place(FILM, b"tfdt", 0);
    // Its track and time, but no samples.
    let mut empty = FILM[traf..decode_time + 20].to_vec();
    empty[..4].copy_from_slice(&((decode_time + 20 - traf) as u32).to_be_bytes());
    // The pictures begin half a second later than that says.
    add(&mut film[decode_time + 16..], 8000);
    let expected = open(pieces(&film, usize::MAX)).first_times().unwrap();
    add(&mut film[moof..], empty.len() as u32);
    for nth in 0..2 {
        add(
            &mut film[place(FILM, b"trun", nth) + 16..],
            empty.len() as u32,
        );
    }
    film.splice(traf..traf, empty);
    let mut d = open(pieces(&film, usize::MAX));
    assert!(expected.starts[0] >= Some(8000));
    assert_eq!(d.first_times().unwrap(), expected);
    assert_eq!(video(&d).frame_rate, RATE);
    assert_eq!(
        packets(&mut d).len(),
        packets(&mut open(pieces(FILM, 9999))).len()
    );
}

/// A film without pictures at first is no reason to give up, but neither is it read without end.
#[test]
fn a_track_that_never_begins() {
    let start = place(FILM, b"moof", 0);
    let mut sound = [part(FILM, b"moof", 0), part(FILM, b"mdat", 0)].concat();
    // Not the track of the pictures any more.
    let track = place(&sound, b"tfhd", 0) + 15;
    assert_eq!(sound[track], 1);
    sound[track] = 9;
    for (count, found) in [(3, true), (1000, false)] {
        let film = [&FILM[..start], &sound.repeat(count), &FILM[start..]].concat();
        let mut times = Vec::new();
        for piece in [1000, 50_000, usize::MAX] {
            let source = pieces(&film, piece);
            let read = source.read.clone();
            let mut d = open(source);
            assert_eq!(video(&d).frame_rate == RATE, found, "{count}");
            assert!(read.get() < (1 << 20) + 70_000, "{}", read.get());
            times.push(d.first_times().unwrap());
        }
        assert_eq!(times[0].starts[0].is_some(), found);
        assert!(times[0].starts[1].is_some());
        assert!(times.windows(2).all(|t| t[0] == t[1]));
    }
}

type Mkv = MkvDemuxer<Pieces, HeapAllocator>;
fn open_mkv(source: Pieces) -> Mkv {
    MkvDemuxer::open(source, HeapAllocator, Limits::default()).unwrap()
}
fn mkv_packets(d: &mut Mkv) -> Vec<Packet> {
    std::iter::from_fn(|| d.read_packet().unwrap()).collect()
}
const MKV: &[u8] = include_bytes!("fixtures/mkv/mkv_h264_aac.mkv");
/// Where the first cluster starts.
fn cluster(film: &[u8]) -> usize {
    let id = [0x1f, 0x43, 0xb6, 0x75];
    film.windows(4).position(|w| w == id).unwrap()
}

/// MKV-D59.
#[test]
fn an_mkv_says_the_same_however_it_arrives() {
    let films: [&[u8]; 7] = [
        MKV,
        include_bytes!("fixtures/mkv/mkv_hevc_ac3_flac_vorbis.mkv"),
        // Its first picture says how bright the film is.
        include_bytes!("fixtures/mkv/hdr_in_picture.mkv"),
        include_bytes!("fixtures/mkv/mkv_live_no_cues.mkv"),
        include_bytes!("fixtures/mkv/mkv_laced_audio.mkv"),
        include_bytes!("fixtures/mkv/mkv_zlib_comp.mkv"),
        include_bytes!("fixtures/mkv/webm_vp9_opus.webm"),
    ];
    for (i, film) in films.into_iter().enumerate() {
        let mut seekable = pieces(film, usize::MAX);
        seekable.seekable = true;
        let mut d = open_mkv(seekable);
        let times = d.first_times().unwrap();
        assert!(times.zero_us.is_some());
        let tracks = d.tracks().to_vec();
        let expected = mkv_packets(&mut open_mkv(pieces(film, usize::MAX)));
        let first = cluster(film);
        let near = (first - 4..film.len().min(first + 100)).step_by(3);
        for cut in near.chain((first + 100..film.len()).step_by(film.len() / 40)) {
            let mut source = pieces(film, usize::MAX);
            source.cut = cut;
            let mut d = open_mkv(source);
            assert_eq!(d.first_times().unwrap(), times, "film {i} cut at {cut}");
            assert_eq!(d.tracks(), tracks, "film {i} cut at {cut}");
            assert_eq!(mkv_packets(&mut d), expected, "film {i} cut at {cut}");
        }
        let mut d = open_mkv(pieces(film, 100));
        assert_eq!(d.first_times().unwrap(), times, "film {i}");
        assert_eq!(mkv_packets(&mut d), expected, "film {i}");
    }
}

#[test]
fn an_mkv_with_a_track_that_never_begins() {
    let first = cluster(MKV);
    let cues = [0x1c, 0x53, 0xbb, 0x6b];
    let cues = MKV.windows(4).rposition(|w| w == cues).unwrap();
    let (mut header, clusters) = (MKV[..first].to_vec(), &MKV[first..cues]);
    let mut replace = |old: &[u8], new: &[u8]| {
        let at = header.windows(old.len()).position(|w| w == old).unwrap();
        header[at + old.len()..][..new.len()].copy_from_slice(new);
    };
    // The number of the sound track, which no block has any more.
    replace(&[0x5d, 0xd7, 0x81], &[9]);
    // The segment goes on for as long as there is something.
    replace(
        &[0x18, 0x53, 0x80, 0x67],
        &[1, 255, 255, 255, 255, 255, 255, 255],
    );
    let film = [header, clusters.repeat((3 << 20) / clusters.len())].concat();
    let mut times = Vec::new();
    for piece in [1000, 50_000, usize::MAX] {
        let source = pieces(&film, piece);
        let read = source.read.clone();
        let mut d = open_mkv(source);
        assert!(read.get() < first + (1 << 20) + 70_000, "{}", read.get());
        times.push(d.first_times().unwrap());
        assert_eq!(times[0].starts, [Some(0), None]);
        assert!(mkv_packets(&mut d).iter().all(|p| p.track_id == 1));
    }
    assert!(times.windows(2).all(|t| t[0] == t[1]));
}

#[test]
fn an_mkv_that_fails_while_it_is_read_on() {
    let first = cluster(MKV);
    for at in [first + 12, first + 40] {
        let failing = || {
            let mut source = pieces(MKV, usize::MAX);
            (source.cut, source.fails_at) = (at, at);
            source
        };
        let result = MkvDemuxer::open(failing(), HeapAllocator, Limits::default());
        let error = result.err().unwrap();
        assert!(matches!(error, matroska::Error::Io(IoError::Interrupted)));
        // The film ends there.
        let d = &mut open_mkv(pieces(&MKV[..at], usize::MAX));
        while let Ok(Some(_)) = d.read_packet() {}
        // Nobody asks for the times of a film that goes on, so nothing is read for them.
        d.resume(failing(), Timeline::Continues).unwrap();
    }
}

#[test]
fn a_stop_ends_the_look_at_the_first_packets() {
    let mut source = pieces(MKV, 100);
    source.seekable = true;
    let stopped = source.stopped.clone();
    let mut d = open_mkv(source);
    stopped.set(true);
    let result = d.first_times();
    assert!(matches!(result, Err(matroska::Error::Io(IoError::Aborted))));
}

/// On a connection that was opened to go on with the film, the first packets may be gone already.
#[test]
fn nobody_knows_the_first_times_once_they_have_passed() {
    let mut source = pieces(MKV, usize::MAX);
    source.seekable = true;
    let mut d = open_mkv(source);
    d.resume(pieces(MKV, usize::MAX), Timeline::Continues)
        .unwrap();
    for _ in 0..3 {
        d.read_packet().unwrap().unwrap();
        let times = d.first_times().unwrap();
        assert_eq!((times.starts, times.zero_us), (vec![None; 2], None));
    }
}
