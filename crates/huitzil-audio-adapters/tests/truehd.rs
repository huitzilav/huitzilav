// SPDX-License-Identifier: MPL-2.0
//! TrueHD and MLP. `fixtures/make.sh` says how the files were made.
#![forbid(unsafe_code)]
#![cfg(feature = "truehd")]
use huitzil_audio::{Codecs, Error};
use huitzil_audio_adapters::TrueHd;
use huitzil_core::*;

#[path = "common/mod.rs"]
mod common;
use common::*;

/// Packets from one major sync to the next in all of the files.
const SYNC: usize = 16;

fn codecs() -> Codecs {
    Codecs::empty().fall_back(TrueHd)
}
/// The samples of each packet.
fn each(track: &Track, packets: &[Packet]) -> Vec<Vec<f32>> {
    let mut decoder = codecs().open(track).unwrap();
    let mut out = vec![];
    let samples = packets.iter().map(|p| {
        decoder.decode(p, &mut out).unwrap();
        out.clone()
    });
    samples.collect()
}

/// ADA-D30, ADA-D31, ADA-D32. The check values are FNV-1a over the samples as FFmpeg 9.0.3 decodes them. The files with
/// more than two channels have a presentation for two as well.
#[test]
fn the_same_samples_as_ffmpeg() {
    let hashes: [u64; 7] = [
        0x701a2ec2cd5eeda5,
        0xa14825f83ed1b425,
        0x9af69443d4956525,
        0x457664ca468e8225,
        0x686f5bd17822d56d,
        0xa14825f83ed1b425,
        0x3c75225532a407a5,
    ];
    let files = files! {
        "truehd-1.mkv" 1 0x4 48000,
        "truehd-2.mp4" 2 0x3 48000,
        "truehd-4.mkv" 4 0x107 48000,
        "truehd-6.m2ts" 6 0x60f 48000,
        "truehd-2-192.mkv" 2 0x3 192000,
        "mlp-2.mkv" 2 0x3 48000,
        "mlp-5.mkv" 5 0x10f 48000,
    };
    for ((name, data, channels, layout, rate), expected) in files.into_iter().zip(hashes) {
        let (track, packets) = read(data);
        let (format, samples) = decode_with(&codecs(), &track, &packets);
        let found = (format.sample_rate, format.channels, format.layout);
        assert_eq!(found, (rate, channels, layout), "{name}");
        let hash = samples.iter().fold(0xcbf29ce484222325, |hash: u64, s| {
            (hash ^ u64::from(s.to_bits())).wrapping_mul(0x100000001b3)
        });
        assert_eq!(hash, expected, "{name}");
        // Every packet gives its own samples at once.
        let own = rate as usize / 1200 * usize::from(channels);
        assert!(each(&track, &packets).iter().all(|s| s.len() == own));
    }
}

#[test]
fn every_channel_in_its_place() {
    for (name, data, channels, ..) in files! {
        "truehd-1.mkv" 1 0 0, "truehd-2.mp4" 2 0 0, "truehd-4.mkv" 4 0 0, "truehd-6.m2ts" 6 0 0, "mlp-2.mkv" 2 0 0,
        "mlp-5.mkv" 5 0 0,
    } {
        let (track, packets) = read(data);
        let (format, samples) = decode_with(&codecs(), &track, &packets);
        for channel in 0..channels {
            for tone in 0..channels {
                let bass = channels >= 5 && tone == 3;
                let hz = if bass { 60 } else { 300 + 170 * tone };
                let found = strength(&samples, format, channel, hz);
                let wanted = if channel == tone { 0.3 } else { 0.0 };
                assert!(
                    (found - wanted).abs() < 0.001,
                    "{name}: {tone} in {channel} is {found}"
                );
            }
        }
    }
}

/// ADA-D33. After a seek into the middle the packets before the next major sync are refused, then all is right.
#[test]
fn starts_at_a_major_sync() {
    for (name, data, ..) in files! { "truehd-6.m2ts" 6 0 0, "mlp-2.mkv" 2 0 0, } {
        assert_eq!(change_after_reset(&codecs(), data), 0.0, "{name}");
        let (track, packets) = read(data);
        let clean = each(&track, &packets);
        let mut decoder = codecs().open(&track).unwrap();
        let mut out = vec![];
        for start in [5, 3 * SYNC, 7 * SYNC + 1, 2 * SYNC - 1] {
            decoder.reset();
            for (i, packet) in packets.iter().enumerate().skip(start).take(3 * SYNC) {
                let result = decoder.decode(packet, &mut out);
                if i < start.next_multiple_of(SYNC) {
                    assert_eq!(result, Err(Error::Damaged), "{name}: {i}");
                } else {
                    assert_eq!((result.is_ok(), &out), (true, &clean[i]), "{name}: {i}");
                }
            }
        }
    }
}

/// ADA-D33. Packets with changed bytes, zeros or the end missing never give other samples than the right ones, and the
/// next major sync sets everything right.
#[test]
fn damaged_packets_do_no_harm() {
    let mut state = 1u32;
    let mut random = |n: usize| {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (state >> 8) as usize % n
    };
    for (name, data, ..) in files! { "truehd-1.mkv" 1 0 0, "truehd-6.m2ts" 6 0 0, "truehd-2-192.mkv" 2 0 0, "mlp-2.mkv" 2 0 0, }
    {
        assert!(damage(&codecs(), data) > 0);
        let (track, packets) = read(data);
        let clean = each(&track, &packets);
        let mut decoder = codecs().open(&track).unwrap();
        let mut out = vec![];
        for round in 0..250 {
            let start = random(packets.len() / SYNC - 1) * SYNC;
            let hit = start + random(SYNC);
            let mut packet = packets[hit].clone();
            let mut bytes = packet.data.to_vec();
            let at = random(bytes.len());
            match round % 4 {
                0 => bytes[at] ^= 1 << random(8),
                1 => bytes[at..].iter_mut().take(9).for_each(|b| *b = 0xa5),
                2 => bytes[at..].fill(0),
                _ => bytes.truncate(at),
            }
            packet.data = PacketBuf::from_vec(bytes);
            for i in start..start + 2 * SYNC {
                let p = if i == hit { &packet } else { &packets[i] };
                let good = decoder.decode(p, &mut out).is_ok();
                assert!(good || (hit..start + SYNC).contains(&i), "{name}: {i}");
                assert!(!good || out == clean[i], "{name}: {i} after {hit}");
            }
        }
        // Nothing of the packet before is left to be read again.
        for header in [[0xf0, 0, 0, 0], [0xe0, 1, 0, 0], [0, 0, 0, 0]] {
            decoder.reset();
            decoder.decode(&packets[0], &mut out).unwrap();
            let mut packet = packets[1].clone();
            packet.data = PacketBuf::from_vec(header.to_vec());
            assert_eq!(decoder.decode(&packet, &mut out), Err(Error::Damaged));
        }
    }
}

/// ADA-D34. As where two parts of a film were joined and the second begins with the time that the first ended with.
#[test]
fn duplicates_play_once() {
    let (track, packets) = read(include_bytes!("fixtures/truehd-6.m2ts"));
    let clean = each(&track, &packets).concat();
    let mut decoder = codecs().open(&track).unwrap();
    let (mut out, mut all) = (vec![], vec![]);
    for packet in packets[..=SYNC].iter().chain(&packets[SYNC..]) {
        decoder.decode(packet, &mut out).unwrap();
        all.extend_from_slice(&out);
    }
    assert!(all == clean);
}

/// ADA-D33. Another rate or other channels in the middle of a stream, without a reset.
#[test]
fn other_settings_in_the_middle() {
    let files = files! { "truehd-6.m2ts" 6 0x60f 48000, "truehd-2-192.mkv" 2 0x3 192000, "truehd-4.mkv" 4 0x107 48000, "mlp-5.mkv" 5 0x10f 48000, "mlp-2.mkv" 2 0x3 48000, "truehd-1.mkv" 1 0x4 48000, };
    let mut decoder = codecs().open(&read(files[0].1).0).unwrap();
    let mut out = vec![];
    for (n, (name, data, channels, layout, rate)) in files.into_iter().enumerate() {
        let (track, packets) = read(data);
        let clean = each(&track, &packets);
        // The first ones end in the middle of an interval.
        for (i, packet) in packets.iter().take(2 * SYNC + 5).enumerate() {
            let decoded = decoder.decode(packet, &mut out).unwrap();
            // A transport stream says nothing of the side channels.
            assert_eq!(decoded.format_changed, i == 0, "{name}: {n} {i}");
            let format = decoder.format();
            let found = (format.sample_rate, format.channels, format.layout);
            assert_eq!(found, (rate, channels, layout), "{name}");
            assert!(out == clean[i], "{name}: {i}");
        }
    }
}

#[test]
fn what_is_refused() {
    let (mut track, _) = read(include_bytes!("fixtures/truehd-1.mkv"));
    assert!(codecs().supports(&track));
    track.codec.codec = CodecId::Eac3;
    assert!(!codecs().supports(&track));
    assert_eq!(codecs().open(&track).err(), Some(Error::Unsupported));
}
