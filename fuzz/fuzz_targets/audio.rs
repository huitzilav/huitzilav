// SPDX-License-Identifier: MPL-2.0
#![no_main]
use huitzil_audio::AudioDecoder;
use huitzil_core::*;
use libfuzzer_sys::fuzz_target;

fn take(input: &mut &[u8], size: usize) -> Vec<u8> {
    let (bytes, rest) = input.split_at(size.min(input.len()));
    *input = rest;
    bytes.to_vec()
}

fuzz_target!(|input: &[u8]| {
    let &[choice, channels, settings, ref rest @ ..] = input else {
        return;
    };
    let mut data = rest;
    let codec = if choice & 1 == 0 {
        CodecId::Flac
    } else {
        CodecId::Pcm {
            bits: [8, 16, 24, 32, 64][(choice as usize >> 3) % 5],
            float: choice & 2 != 0,
            big_endian: choice & 4 != 0,
        }
    };
    let track = Track {
        id: 1,
        kind: TrackKind::Audio,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec,
            extradata: take(&mut data, settings.into()),
            audio: Some(AudioParams {
                profile: None,
                sample_rate: 48000,
                channels: u16::from(channels % 8) + 1,
                bits_per_sample: None,
            }),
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
    };
    let Ok(mut decoder) = AudioDecoder::new(&track) else {
        return;
    };
    let mut out = vec![];
    for _ in 0..32 {
        let &[flags, start, end, lo, hi, ref rest @ ..] = data else {
            break;
        };
        data = rest;
        if flags & 1 != 0 {
            decoder.reset()
        }
        let mut side_data = vec![];
        if flags & 2 != 0 {
            side_data.push(SideData {
                kind: SideDataKind::NewExtradata,
                id: 0,
                mapping_type: 0,
                data: take(&mut data, (flags >> 2).into()),
            });
        }
        let packet = Packet {
            track_id: 1,
            pts: None,
            dts: None,
            duration: flags.into(),
            keyframe: true,
            pos: 0,
            trim_start_samples: start.into(),
            trim_end_samples: end.into(),
            side_data,
            data: PacketBuf::from_vec(take(&mut data, u16::from_le_bytes([lo, hi]).into())),
        };
        match decoder.decode(&packet, &mut out) {
            Ok(v) => {
                assert_eq!(out.len(), v.frames * decoder.format().channels as usize);
                assert!(out.iter().all(|x| x.is_finite()));
            }
            Err(_) => assert!(out.is_empty()),
        }
    }
});
