// SPDX-License-Identifier: MPL-2.0
use super::*;
use CaptionChannel::*;
use huitzil_core::{CodecConfig, CodecId, NalFormat, PacketBuf, Rational, TrackKind};

fn track(codec: CodecId, nal_format: Option<NalFormat>) -> Track {
    Track {
        id: 1,
        kind: TrackKind::Video,
        time_base: Rational::new(1, 1_000_000),
        codec: CodecConfig {
            codec,
            extradata: vec![],
            video: None,
            audio: None,
            nal_format,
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
    }
}

fn packet(data: Vec<u8>) -> Packet {
    Packet {
        track_id: 1,
        pts: Some(0),
        dts: None,
        duration: 0,
        keyframe: true,
        pos: 0,
        data: PacketBuf::Vec(data),
        side_data: vec![],
        trim_start_samples: 0,
        trim_end_samples: 0,
    }
}

fn parity(b: u8) -> u8 {
    if odd(b).is_some() { b } else { b | 128 }
}

fn user(pairs: &[[u8; 3]]) -> Vec<u8> {
    let mut data = b"GA94\x03".to_vec();
    data.extend([0xc0 | pairs.len() as u8, 255]);
    for &[field, a, b] in pairs {
        data.extend([0xfc | field, parity(a), parity(b)])
    }
    data.push(255);
    data
}

#[test]
fn units_and_cuts() {
    for (codec, header) in [
        (CodecId::H264, vec![6]),
        (CodecId::Hevc, vec![78, 1]),
        (CodecId::Hevc, vec![80, 1]),
    ] {
        for n in 0..=4 {
            let format = if n == 0 {
                NalFormat::AnnexB
            } else {
                NalFormat::LengthPrefixed(n)
            };
            let t = track(codec, Some(format));
            let mut unit = header.clone();
            // An escaped byte in an unrelated message, then two T.35 messages.
            unit.extend([5, 3, 0, 0, 3, 1]);
            for a in [0x14, 0x1c] {
                unit.extend([4, 14, 181, 0, 49]);
                unit.extend(user(&[[0, a, 0x20]]));
            }
            unit.push(128);
            let mut data = if n == 0 {
                vec![0, 0, 0, 1]
            } else {
                (unit.len() as u32).to_be_bytes()[4 - n as usize..].to_vec()
            };
            data.extend(unit);
            data.extend_from_within(..);
            for len in 0..=data.len() {
                let got = caption_channels(&t, &packet(data[..len].to_vec())).collect::<Vec<_>>();
                assert!([Cc1, Cc2, Cc1, Cc2].starts_with(&got));
                if len == data.len() {
                    assert_eq!(got, [Cc1, Cc2, Cc1, Cc2])
                }
            }
        }
    }
}

fn video(pairs: &[[u8; 3]]) -> Packet {
    packet([&[0, 0, 1, 0xb2][..], &user(pairs)].concat())
}

#[test]
fn fields_and_flags() {
    let t = track(CodecId::Mpeg2Video, None);
    let mut data = b"\0\0\x01\xb2".to_vec();
    let mut skip = user(&[[0, 20, 32]]);
    skip[5] &= !64;
    data.extend(skip);
    data.extend([0, 0, 1, 0xb2]);
    let mut mixed = user(&[
        [0, 20, 32],
        [0, 20, 32],
        [2, 20, 32],
        [3, 20, 32],
        [1, 21, 37],
        [1, 29, 38],
        [1, 28, 39],
        [0, 28, 41],
        [0, 20, 47],
    ]);
    mixed[7] &= !4;
    mixed[11] ^= 128;
    data.extend(mixed);
    assert_eq!(
        caption_channels(&t, &packet(data)).collect::<Vec<_>>(),
        [Cc3, Cc4, Cc4, Cc2, Cc1]
    );
    assert_eq!(
        caption_channels(
            &t,
            &video(&[
                [0, 20, 42],
                [1, 21, 43],
                [0, 17, 64],
                [1, 1, 2],
                [0, 21, 32]
            ])
        )
        .count(),
        0
    );
}
