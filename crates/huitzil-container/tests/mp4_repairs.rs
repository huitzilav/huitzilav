// SPDX-License-Identifier: MPL-2.0
//! MP4-D56: what is repaired in an MP4, what isn't, and that the repairs are counted.
#![forbid(unsafe_code)]
#![cfg(feature = "isobmff")]
use huitzil_container::{RepairStats, SeekOutcome, Timeline, any::AnyDemuxer, isobmff::Mp4Demuxer};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet, TrackKind};

/// 15 pictures with B-frames; the second film is the same one without its table of composition offsets.
const REORDERED: &[u8] = include_bytes!("fixtures/reordered.mp4");
const REORDERED_NO_CTTS: &[u8] = include_bytes!("fixtures/reordered_no_ctts.mp4");
/// Without that table too, but its header says that no picture is shown out of order.
const NOT_REORDERED: &[u8] = include_bytes!("fixtures/not_reordered.mp4");

struct Film(Vec<u8>, bool);
impl ByteSource for Film {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let rest = self.0.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        self.1
    }
}

fn read(film: &[u8]) -> (Vec<Packet>, RepairStats) {
    let mut d =
        Mp4Demuxer::open(Film(film.to_vec(), true), HeapAllocator, Limits::default()).unwrap();
    let mut packets = Vec::new();
    while let Some(p) = d.read_packet().unwrap() {
        packets.push(p);
    }
    (packets, d.repair_stats())
}

#[test]
fn missing_composition_offsets_are_made_up_and_counted() {
    let (expected, none) = read(REORDERED);
    let (repaired, stats) = read(REORDERED_NO_CTTS);
    assert_eq!((none.pts_repaired, none.packets_sanitized), (0, 0));
    assert!(stats.pts_repaired > 0);
    assert_eq!(stats.packets_sanitized, 0);
    // The same picture at the same time, seen from the first one.
    let times = |p: &[Packet]| -> Vec<i64> {
        let first = p[0].pts.unwrap();
        p.iter().map(|p| p.pts.unwrap() - first).collect()
    };
    assert_eq!(times(&repaired), times(&expected));
    let bytes = |p: &[Packet]| -> Vec<Vec<u8>> { p.iter().map(|p| p.data.to_vec()).collect() };
    assert_eq!(bytes(&repaired), bytes(&expected));
}

/// MP4-D62. The pictures that wait for others are gone once the reader jumps over the next ones.
#[test]
fn a_picture_track_that_was_off_comes_back_without_old_pictures() {
    let mut film = include_bytes!("fixtures/reordered_with_sound.mp4").to_vec();
    let ctts = film.windows(4).position(|w| w == b"ctts").unwrap();
    film[ctts..ctts + 4].copy_from_slice(b"free");
    let expected = read(&film).0;
    let (picture, sound) = (1, 2);
    let film = Film(film, true);
    let mut d = AnyDemuxer::open("mp4", film, HeapAllocator, Limits::default()).unwrap();
    assert_eq!(d.tracks()[0].kind, TrackKind::Video);
    let mut next = || d.read_packet().unwrap();
    while next().unwrap().track_id != picture {}
    d.ignore_payloads(vec![picture]);
    let mut at = 0;
    while at < 64_000 {
        let p = d.read_packet().unwrap().unwrap();
        // Those that were ready before still come.
        if p.track_id == sound {
            at = p.pts.unwrap();
        }
    }
    d.ignore_payloads(vec![]);
    let place = expected
        .iter()
        .find(|p| p.track_id == sound && p.pts == Some(at));
    let place = place.unwrap().pos;
    let mut pictures = 0;
    while let Some(p) = d.read_packet().unwrap() {
        assert!(p.pos > place, "{} at {place}", p.pos);
        pictures += usize::from(p.track_id == picture);
        // From the next keyframe on everything has its own time again.
        if p.track_id == picture && pictures > 15 {
            assert!(expected.contains(&p));
        }
    }
    assert!(pictures > 15);
}

#[test]
fn nothing_is_held_back_without_reordering() {
    let (packets, stats) = read(NOT_REORDERED);
    assert_eq!(stats.pts_repaired, 0);
    // Sound and pictures alternate in the file. A picture that waits for others comes behind later sound.
    assert!(packets.windows(2).all(|p| p[0].pos < p[1].pos));
}

/// The film with its header in front, so that it can be read without seeking.
fn moov_first(film: &[u8]) -> Vec<u8> {
    let find = |name: &[u8]| film.windows(4).position(|w| w == name).unwrap() - 4;
    let (mdat, moov) = (find(b"mdat"), find(b"moov"));
    let (data, header) = film[mdat..].split_at(moov - mdat);
    let mut header = header.to_vec();
    for stco in 0..header.len() - 4 {
        if &header[stco..stco + 4] == b"stco" {
            let number = |b: &[u8]| u32::from_be_bytes(b[..4].try_into().unwrap());
            for i in 0..number(&header[stco + 8..]) as usize {
                let at = stco + 12 + i * 4;
                let moved = number(&header[at..]) + (film.len() - moov) as u32;
                header[at..at + 4].copy_from_slice(&moved.to_be_bytes());
            }
        }
    }
    [&film[..mdat], &header, data].concat()
}

/// MP4-D58. A new connection starts with a clean slate.
#[test]
fn a_new_connection_gives_every_picture_once() {
    let bytes = moov_first(REORDERED_NO_CTTS);
    let (expected, _) = read(&bytes);
    let film = || Film(bytes.clone(), false);
    let mut d = Mp4Demuxer::open(film(), HeapAllocator, Limits::default()).unwrap();
    d.read_packet().unwrap().unwrap();
    assert_eq!(d.seek(0).unwrap(), SeekOutcome::NeedsReopen { time_us: 0 });
    d.resume(film(), Timeline::Continues).unwrap();
    let again: Vec<_> = std::iter::from_fn(|| d.read_packet().unwrap()).collect();
    assert_eq!(again, expected);
}

/// MP4-D59. Nothing larger than the budget, whether it comes from the file or has waited.
#[test]
fn waiting_pictures_keep_to_the_budget() {
    let (expected, _) = read(REORDERED_NO_CTTS);
    let film = Film(REORDERED_NO_CTTS.to_vec(), true);
    let mut d = AnyDemuxer::open("mp4", film, HeapAllocator, Limits::default()).unwrap();
    for packet in &expected {
        let len = packet.data.len();
        // With the full budget first, so that pictures are waiting.
        if packet == &expected[0] {
            assert_eq!(d.read_bounded(usize::MAX).unwrap().as_ref(), Some(packet));
            continue;
        }
        assert_eq!(d.read_bounded(len - 1).unwrap(), None);
        assert_eq!(d.read_packet().unwrap().as_ref(), Some(packet));
    }
    assert_eq!(d.read_packet().unwrap(), None);
}

/// The first picture of the film: a unit with the encoder's settings, then one slice.
fn first_picture() -> (Packet, usize) {
    let (packets, _) = read(REORDERED);
    let first = packets.into_iter().find(|p| p.track_id == 1).unwrap();
    let slice = 4 + u32::from_be_bytes(first.data[..4].try_into().unwrap()) as usize;
    assert!(slice < first.data.len());
    (first, slice)
}

/// Reads the film with other bytes in its first picture.
fn read_patched(patches: &[(usize, &[u8])]) -> (Packet, RepairStats) {
    let (first, _) = first_picture();
    let mut film = REORDERED.to_vec();
    for (at, bytes) in patches {
        film[first.pos as usize + at..][..bytes.len()].copy_from_slice(bytes);
    }
    let (packets, stats) = read(&film);
    let picture = packets.into_iter().find(|p| p.track_id == 1).unwrap();
    (picture, stats)
}

#[test]
fn a_broken_length_is_cut_off_and_counted() {
    let (first, slice) = first_picture();
    // The slice ends early, and what follows has no sensible length.
    let short = first.data.len() - slice - 4 - 20;
    let (cut, stats) = read_patched(&[
        (slice, &(short as u32).to_be_bytes()),
        (slice + 4 + short, &[0, 0xff, 0xff, 0xff]),
    ]);
    assert_eq!(stats.packets_sanitized, 1);
    assert_eq!(cut.data.len(), slice + 4 + short);
    assert_eq!(cut.data[slice + 4..], first.data[slice + 4..][..short]);
}

/// MP4-D60. Whoever decodes the packet may know more about it than its lengths say.
#[test]
fn a_picture_never_loses_its_only_slice() {
    let (first, slice) = first_picture();
    for at in [0, slice] {
        let (kept, stats) = read_patched(&[(at, &[0, 0xff, 0xff, 0xff])]);
        assert_eq!(stats.packets_sanitized, 0);
        assert_eq!(kept.data.len(), first.data.len());
    }
}
