// SPDX-License-Identifier: MPL-2.0
//! The check values come from `silk_Decode` of libopus 1.6.1, called with the same packets.
use super::*;

/// Speech-like sound made for this test, coded by libopus: 8, 12 and 16 kHz, 10 to 60 ms, mono and stereo in turns, with
/// lost packets. Some packets also have a redundant copy of the one before.
const PACKETS: &[u8] = include_bytes!("../../../tests/fixtures/opus/silk.bin");

const STEREO: (usize, [u32; 3]) = (72960, [2_361_705_367, 2_327_609_708, 590_342_674]);
const MONO: (usize, [u32; 3]) = (72960, [1_452_245_773, 2_327_609_708, 590_342_674]);

struct Packet {
    lost: bool,
    settings: Settings,
    data: &'static [u8],
}

/// Each packet has a kind, the output channels, kHz, coded channels, milliseconds and two bytes of length in front.
fn packets() -> Vec<Packet> {
    let mut rest = PACKETS;
    let mut packets = Vec::new();
    while let [kind, _, khz, coded, ms, high, low, after @ ..] = rest {
        let (data, next) = after.split_at(usize::from(*high) << 8 | usize::from(*low));
        rest = next;
        if *kind > 1 {
            continue;
        }
        let settings = Settings {
            rate: u32::from(*khz) * 1000,
            coded_channels: (*coded).into(),
            milliseconds: (*ms).into(),
        };
        packets.push(Packet {
            lost: *kind == 1,
            settings,
            data,
        });
    }
    packets
}

/// Samples per channel, and check values of the samples and of the state of the range decoder after each frame.
fn decode_all(silk: &mut Silk) -> (usize, [u32; 3]) {
    let (mut count, mut checks) = (0, [0u32; 3]);
    let add = |sum: u32, x: u32| sum.wrapping_mul(31).wrapping_add(x);
    let mut out = [0f32; 1920];
    for p in packets() {
        let mut range = RangeDecoder::new(p.data);
        let mut done = 0;
        while done < p.settings.milliseconds * 48 {
            let n = silk
                .decode(
                    (!p.lost).then_some(&mut range),
                    &p.settings,
                    done == 0,
                    &mut out,
                )
                .expect("a frame");
            let samples = &out[..n * silk.channels];
            let sound = samples
                .iter()
                .fold(0, |sum, &x| add(sum, (x * 32768.) as i32 as u32));
            let now = [sound, range.tell() as u32, range.range()];
            for (check, x) in checks.iter_mut().zip(now) {
                *check = add(*check, x);
            }
            done += n;
        }
        count += done;
    }
    (count, checks)
}

#[test]
fn gives_the_samples_of_libopus() {
    assert_eq!(decode_all(&mut Silk::new(2)), STEREO);
    assert_eq!(decode_all(&mut Silk::new(1)), MONO);
}

#[test]
fn starts_again_after_a_reset() {
    let mut silk = Silk::new(2);
    decode_all(&mut silk);
    silk.reset();
    // Only the number of channels before the reset is still known, and the first packet is mono at another rate.
    assert_eq!(decode_all(&mut silk), STEREO);
}

#[test]
fn refuses_frames_that_a_packet_does_not_have() {
    let mut silk = Silk::new(1);
    let mut out = [0f32; 960];
    let good = Settings {
        rate: 16000,
        coded_channels: 1,
        milliseconds: 40,
    };
    let mut decode = |settings: Settings, first: bool, length: usize| {
        let range = &mut RangeDecoder::new(&[90; 80]);
        silk.decode(Some(range), &settings, first, &mut out[..length])
    };
    for bad in [
        Settings {
            rate: 24000,
            ..good
        },
        Settings {
            coded_channels: 0,
            ..good
        },
        Settings {
            coded_channels: 3,
            ..good
        },
        Settings {
            milliseconds: 5,
            ..good
        },
    ] {
        assert_eq!(decode(bad, true, 960), None);
    }
    assert_eq!(decode(good, true, 959), None);
    assert_eq!(decode(good, true, 960), Some(960));
    let other = Settings {
        coded_channels: 2,
        ..good
    };
    assert_eq!(decode(other, false, 960), None);
    assert_eq!(decode(good, false, 960), Some(960));
    assert_eq!(decode(good, false, 960), None);
}

/// In debug builds this also finds sums that overflow.
#[test]
fn survives_damaged_packets() {
    let mut state = 1u32;
    let mut random = |n: usize| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (state >> 16) as usize % n
    };
    let mut out = [0f32; 1920];
    for channels in [1, 2] {
        let mut silk = Silk::new(channels);
        for _ in 0..6 {
            for p in packets() {
                let mut data = p.data.to_vec();
                for _ in 0..random(5).min(data.len()) {
                    let at = random(data.len());
                    data[at] = random(256) as u8;
                }
                data.truncate(random(4 * data.len() + 1));
                let mut range = RangeDecoder::new(&data);
                let mut first = true;
                while silk
                    .decode(
                        (!p.lost).then_some(&mut range),
                        &p.settings,
                        first,
                        &mut out,
                    )
                    .is_some()
                {
                    first = false;
                    assert!(out.iter().all(|x| x.abs() <= 1.));
                }
            }
        }
    }
}
