// SPDX-License-Identifier: MPL-2.0
//! Streams that no encoder writes, made by hand.
#![forbid(unsafe_code)]
#![cfg(feature = "vorbis")]
mod vorbis_support;
use huitzil_audio::{AudioDecoder, Error};
use huitzil_core::*;
use vorbis_support::*;

/// Writes the hand-made files among the fixtures again: `HUITZIL_FIXTURES=<folder> cargo test … -- --ignored`.
#[test]
#[ignore = "writes fixtures"]
fn write_files() {
    let Some(folder) = std::env::var_os("HUITZIL_FIXTURES") else {
        return;
    };
    for (name, stream, count, zero) in [
        ("floor0.ogg", floor_zero(), 24, true),
        ("submaps.ogg", two_submaps(), 24, false),
        ("large_book.ogg", large_book(), 16, false),
    ] {
        let file = random_file(&stream, count, 0x1234_5678, zero);
        std::fs::write(std::path::Path::new(&folder).join(name), file).unwrap();
    }
}

fn open(extradata: Vec<u8>) -> Result<AudioDecoder, Error> {
    AudioDecoder::new(&Track {
        id: 1,
        kind: TrackKind::Audio,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec: CodecId::Vorbis,
            extradata,
            audio: None,
            video: None,
            nal_format: None,
        },
        language: None,
        default: true,
        duration: None,
        name: None,
        forced: false,
        hearing_impaired: false,
        visual_impaired: false,
        original: false,
        commentary: false,
        codec_delay_ns: None,
        seek_preroll_ns: None,
        block_addition_mappings: vec![],
    })
}

fn decode(decoder: &mut AudioDecoder, data: &[u8]) -> Result<Vec<f32>, Error> {
    let packet = Packet {
        track_id: 1,
        pts: None,
        dts: None,
        duration: 0,
        keyframe: true,
        pos: 0,
        data: PacketBuf::from_vec(data.to_vec()),
        trim_start_samples: 0,
        trim_end_samples: 0,
        side_data: vec![],
    };
    let mut out = vec![];
    decoder.decode(&packet, &mut out)?;
    assert!(out.iter().all(|x| x.is_finite()));
    Ok(out)
}

/// A packet of the floor 0 stream with that amplitude and book number.
fn floor_zero_packet(stream: &Stream, mode: u32, amplitude: u32, book: u32) -> Vec<u8> {
    let mut w = stream.packet(mode, true, true);
    w.put_all(&[(amplitude, 6), (book, 1)]);
    let mut random = Random(5);
    (0..400).for_each(|_| {
        w.put(random.next() >> 7, 8);
    });
    w.bytes
}

type Change = fn(&mut Stream);

fn check(changes: &[(&str, Change)], stream: fn() -> Stream, expected: Option<Error>) {
    for (name, change) in changes {
        let mut s = stream();
        change(&mut s);
        assert_eq!(open(s.extradata()).err(), expected, "{name}");
    }
}

/// VOR-D01, VOR-D03 and VOR-D04: everything the specification calls undecodable.
#[test]
fn wrong_headers_are_refused() {
    let changes: &[(&str, Change)] = &[
        ("no channels", |s| s.channels = 0),
        ("no rate", |s| s.rate = 0),
        ("block below 64", |s| s.block_bits.0 = 5),
        ("block above 8192", |s| s.block_bits.1 = 14),
        ("short longer than long", |s| s.block_bits = (11, 10)),
        ("tree with a hole", |s| {
            s.books[0] = Book::scalar(2, &[1, 2, 3])
        }),
        ("tree too full", |s| {
            s.books[0] = Book::scalar(2, &[1, 1, 1])
        }),
        ("no entry in use", |s| s.books[0] = Book::scalar(2, &[0, 0])),
        ("ordered tree with a hole", |s| {
            s.books[0].lengths = Lengths::Ordered(vec![(1, 1), (2, 1)]);
        }),
        ("ordered tree too full", |s| {
            s.books[0].lengths = Lengths::Ordered(vec![(1, 2), (2, 1)]);
        }),
        ("ordered lengths above 32", |s| {
            s.books[0].lengths = Lengths::Ordered(vec![(32, 1), (33, 1)]);
        }),
        ("single entry of two bits", |s| {
            s.books[3].lengths = Lengths::Each(vec![0, 0, 2]);
        }),
        ("floor 0 without vectors", |s| s.floors[0][7].0 = 0),
        ("floor 0 with an unknown book", |s| s.floors[0][7].0 = 4),
        ("floor 0 without a rate", |s| s.floors[0][2].0 = 0),
        ("floor 0 without a map", |s| s.floors[0][3].0 = 0),
        ("unknown class book", |s| s.residues[0][5].0 = 9),
        ("too few class words", |s| {
            s.books[0] = Book::scalar(2, &[1, 2, 2])
        }),
        ("residue book without vectors", |s| s.residues[0][11].0 = 0),
        ("unknown residue book", |s| s.residues[0][11].0 = 4),
        ("partition that vectors don't fill", |s| {
            s.residues[0][3].0 = 14
        }),
        ("reserved bits in a mapping", |s| s.mappings[0][3].0 = 1),
        ("unknown floor", |s| s.mappings[0][5].0 = 2),
        ("unknown residue", |s| s.mappings[0][6].0 = 1),
        ("unknown mapping", |s| s.modes[0].1 = 2),
    ];
    check(changes, floor_zero, Some(Error::Damaged));
    let changes: &[(&str, Change)] = &[
        ("position twice", |s| s.floors[0][20].0 = 100),
        ("position 0 again", |s| s.floors[0][20].0 = 0),
        ("unknown master book", |s| s.floors[0][7].0 = 5),
        ("unknown subclass book", |s| s.floors[0][8].0 = 6),
        ("magnitude is the angle", |s| s.mappings[0][6].0 = 2),
        ("unknown coupled channel", |s| s.mappings[0][6].0 = 3),
        ("unknown submap", |s| s.mappings[0][8].0 = 2),
    ];
    check(changes, two_submaps, Some(Error::Damaged));
    let changes: &[(&str, Change)] = &[
        ("floor type", |s| s.floors[0][0].0 = 2),
        ("residue type", |s| s.residues[0][0].0 = 3),
        ("mapping type", |s| s.mappings[0][0].0 = 1),
        ("lookup type", |s| {
            s.books[1].lookup.as_mut().unwrap().kind = 3
        }),
    ];
    check(changes, floor_zero, Some(Error::Unsupported));
    let changes: &[(&str, Change)] = &[
        ("no change", |_| {}),
        ("65 positions", many_positions::<63>),
    ];
    check(changes, two_submaps, None);
    check(
        &[("66 positions", many_positions::<64>)],
        two_submaps,
        Some(Error::Damaged),
    );
}

fn many_positions<const N: u32>(s: &mut Stream) {
    // Seven partitions with 8 values and one with the rest.
    let mut floor = vec![(1, 16), (8, 5)];
    floor.extend((0..8).map(|i| (u32::from(i == 7), 4)));
    floor.extend([(7, 3), (0, 2), (0, 8), (N - 57, 3), (0, 2), (0, 8)]);
    floor.extend([(0, 2), (10, 4)]);
    floor.extend((1..=N).map(|x| (x, 10)));
    s.floors[0] = floor;
}

#[test]
fn headers_cut_short_are_refused() {
    for stream in [floor_zero(), two_submaps()] {
        let headers = stream.headers();
        for (i, header) in headers.iter().enumerate() {
            for len in 0..header.len() {
                let mut cut = headers.clone();
                cut[i].truncate(len);
                // §4.2: the end of the comments is not an error.
                assert_eq!(
                    open(lace(&cut)).is_ok(),
                    i == 1,
                    "header {i} with {len} bytes"
                );
            }
        }
        let whole = lace(&headers);
        assert!(open(whole[1..].to_vec()).is_err());
        assert!(open(whole[..3].to_vec()).is_err());
        assert!(open(vec![]).is_err());
    }
}

/// VOR-D09. Few bits can announce a lot. All of this has to be quick and without much memory.
#[test]
fn announced_sizes_are_not_trusted() {
    let huge = |dimensions, lengths, kind| Book {
        dimensions,
        lengths,
        lookup: Some(Lookup {
            kind,
            minimum: float(1, 0),
            delta: float(1, 0),
            bits: 1,
            sequence: false,
            values: vec![0; 1],
        }),
    };
    // A full tree with 2^23 entries in a few bytes, which is allowed, and its vectors, which stay out of tables.
    let mut s = floor_zero();
    s.books
        .push(huge(65535, Lengths::Ordered(vec![(23, 1 << 23)]), 1));
    assert!(open(s.extradata()).is_ok());
    // The same with a list of all vector elements, of which nearly everything is missing.
    s.books[4].lookup.as_mut().unwrap().kind = 2;
    assert_eq!(open(s.extradata()).err(), Some(Error::Damaged));
    // As many entries as possible in the unordered form, without their lengths.
    let mut w = BitWriter::default();
    w.put_all(&[(5, 8)]);
    b"vorbis".iter().for_each(|&b| {
        w.put(b.into(), 8);
    });
    w.put_all(&[(0, 8), (0x564342, 24), (1, 16), (0xff_ffff, 24), (0, 2)]);
    let [first, second, _] = s.headers();
    assert_eq!(
        open(lace(&[first, second, w.bytes])).err(),
        Some(Error::Damaged)
    );
}

/// §4.3 and §4.3.1. Everything here leaves the state alone.
#[test]
fn packets_without_sound_change_nothing() {
    let s = floor_zero();
    let mut decoder = open(s.extradata()).unwrap();
    let packets = [1, 2, 3, 4].map(|a| floor_zero_packet(&s, 1, a, 0));
    decode(&mut decoder, &packets[0]).unwrap();
    let second = decode(&mut decoder, &packets[1]).unwrap();
    let third = decode(&mut decoder, &packets[2]).unwrap();
    assert_eq!(second.len(), 512);
    decoder.reset();
    assert!(decode(&mut decoder, &packets[0]).unwrap().is_empty());
    for wrong in [&s.headers()[0][..], &s.headers()[2], &[]] {
        assert_eq!(decode(&mut decoder, wrong), Err(Error::Damaged));
        assert_eq!(decoder.format().channels, 1);
    }
    assert_eq!(decode(&mut decoder, &packets[1]).unwrap(), second);
    assert_eq!(decode(&mut decoder, &packets[2]).unwrap(), third);

    // A mode that doesn't exist.
    let mut s = floor_zero();
    s.modes.truncate(3);
    let mut decoder = open(s.extradata()).unwrap();
    assert_eq!(decode(&mut decoder, &[0b110]), Err(Error::Damaged));
}

/// VOR-D06. Any packet may end early: in the floor it is silent, in the residue it keeps what is there.
#[test]
fn packets_may_end_early() {
    let s = floor_zero();
    let whole = floor_zero_packet(&s, 1, 9, 0);
    let mut decoder = open(s.extradata()).unwrap();
    let mut energies = vec![];
    for len in 1..whole.len() {
        decoder.reset();
        // Silence before it, so that only this packet is heard.
        assert!(decode(&mut decoder, &[0b11010]).unwrap().is_empty());
        let out = decode(&mut decoder, &whole[..len]).unwrap();
        assert_eq!(out.len(), 512);
        energies.push(out.iter().map(|x| x * x).sum::<f32>());
    }
    assert_eq!(energies[..2], [0., 0.]);
    assert!(energies[5] > 0.);
    // The residue ends at 500 of 512, long before this packet does.
    assert_eq!(energies[energies.len() - 1], energies[energies.len() - 2]);
}

/// VOR-D08. The packet is lost, but the time goes on and nothing of it reaches the next one.
#[test]
fn a_packet_that_cannot_be_decoded_counts_as_silence() {
    let mut s = floor_zero();
    // Vectors far beyond what 32 bits can hold.
    s.books[3].lookup.as_mut().unwrap().minimum = float(1, 230);
    let mut decoder = open(s.extradata()).unwrap();
    let silent = [0b11010];
    let overflow = floor_zero_packet(&s, 1, 9, 0);
    let reserved_book = floor_zero_packet(&s, 1, 9, 1);
    for bad in [overflow, reserved_book] {
        decoder.reset();
        decode(&mut decoder, &silent).unwrap();
        assert_eq!(decode(&mut decoder, &bad), Err(Error::Damaged));
        assert_eq!(decode(&mut decoder, &silent).unwrap(), [0.; 512]);
    }
}
