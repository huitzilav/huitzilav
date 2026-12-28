// SPDX-License-Identifier: MPL-2.0
#![no_main]
use huitzil_core::*;
use huitzil_subtitles::{Pixels, Subtitles};
use libfuzzer_sys::fuzz_target;

fn take(input: &mut &[u8], size: usize) -> Vec<u8> {
    let (bytes, rest) = input.split_at(size.min(input.len()));
    *input = rest;
    bytes.to_vec()
}

// Format, length of the settings, settings, then packets: flags, two bytes of length, data.
fuzz_target!(|input: &[u8]| {
    let &[format, settings, ref rest @ ..] = input else {
        return;
    };
    let mut data = rest;
    let track = Track {
        id: 1,
        kind: TrackKind::Subtitle,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec: [CodecId::HdmvPgs, CodecId::DvdSubtitle, CodecId::DvbSubtitle]
                [usize::from(format % 3)],
            extradata: take(&mut data, settings.into()),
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
    };
    let Ok(mut subtitles) = Subtitles::new(&track) else {
        return;
    };
    let mut time = 0;
    for _ in 0..32 {
        let &[flags, low, high, ref rest @ ..] = data else {
            break;
        };
        data = rest;
        time += i64::from(flags >> 4) * 20;
        let packet = Packet {
            side_data: vec![],
            track_id: 1,
            pts: Some(time),
            dts: None,
            duration: i64::from(flags & 3) * 50,
            keyframe: true,
            pos: 0,
            data: PacketBuf::Vec(take(&mut data, u16::from_le_bytes([low, high]).into())),
            trim_start_samples: 0,
            trim_end_samples: 0,
        };
        if flags & 4 != 0 {
            subtitles.reset();
        }
        subtitles.push(&packet).unwrap();
        // What the pictures promise, now and at the next two changes.
        let mut now = time * 1000;
        for _ in 0..3 {
            if let Ok(picture) = subtitles.draw(now, (1920, 1080)) {
                for image in picture.images {
                    let Pixels::Rgba(pixels) = &image.pixels else {
                        panic!("a mask")
                    };
                    let size = image.width as usize * image.height as usize;
                    assert!(size > 0 && pixels.len() == size * 4);
                    assert!(
                        pixels
                            .as_chunks()
                            .0
                            .iter()
                            .all(|&[r, g, b, a]| r.max(g).max(b) <= a)
                    );
                }
                assert!(!subtitles.draw(now, (1920, 1080)).unwrap().changed);
            }
            let Some(next) = subtitles.next_change() else {
                break;
            };
            assert!(next > now);
            now = next;
        }
    }
});
