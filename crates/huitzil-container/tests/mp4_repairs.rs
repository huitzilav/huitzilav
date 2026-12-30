// SPDX-License-Identifier: MPL-2.0
//! MP4-D56: what is repaired in an MP4, what isn't, and that the repairs are counted.
#![forbid(unsafe_code)]
#![cfg(feature = "isobmff")]
use huitzil_container::{RepairStats, isobmff::Mp4Demuxer};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet};

/// 15 pictures with B-frames; the second film is the same one without its table of composition offsets.
const REORDERED: &[u8] = include_bytes!("fixtures/reordered.mp4");
const REORDERED_NO_CTTS: &[u8] = include_bytes!("fixtures/reordered_no_ctts.mp4");
/// Without that table too, but its header says that no picture is shown out of order.
const NOT_REORDERED: &[u8] = include_bytes!("fixtures/not_reordered.mp4");

struct Film(Vec<u8>);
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
        true
    }
}

fn read(film: &[u8]) -> (Vec<Packet>, RepairStats) {
    let mut d = Mp4Demuxer::open(Film(film.to_vec()), HeapAllocator, Limits::default()).unwrap();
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

#[test]
fn nothing_is_held_back_without_reordering() {
    let (packets, stats) = read(NOT_REORDERED);
    assert_eq!(stats.pts_repaired, 0);
    // Sound and pictures alternate in the file. A picture that waits for others comes behind later sound.
    assert!(packets.windows(2).all(|p| p[0].pos < p[1].pos));
}

#[test]
fn a_broken_length_is_cut_off_and_counted() {
    let (packets, _) = read(REORDERED);
    let film = |at: u64, bytes: [u8; 4]| {
        let mut film = REORDERED.to_vec();
        film[at as usize..][..4].copy_from_slice(&bytes);
        film
    };
    // The first packet holds a unit with the encoder's settings and the picture.
    let first = packets.iter().find(|p| p.track_id == 1).unwrap();
    let length =
        |at: usize| u32::from_be_bytes(first.data[at..at + 4].try_into().unwrap()) as usize;
    let second = 4 + length(0);
    assert!(second < first.data.len());
    let (cut, stats) = read(&film(first.pos + second as u64, [0, 0xff, 0xff, 0xff]));
    assert_eq!(stats.packets_sanitized, 1);
    let cut = cut.iter().find(|p| p.track_id == 1).unwrap();
    assert_eq!(&cut.data[..], &first.data[..second]);
    // Nothing readable is left: the packet stays as it is, whoever decodes it may know more.
    let (kept, stats) = read(&film(first.pos, [0, 0xff, 0xff, 0xff]));
    assert_eq!(stats.packets_sanitized, 0);
    let kept = kept.iter().find(|p| p.track_id == 1).unwrap();
    assert_eq!(kept.data.len(), first.data.len());
}
