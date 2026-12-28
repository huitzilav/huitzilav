// SPDX-License-Identifier: MPL-2.0
#![no_main]
use huitzil_core::*;
use huitzil_subtitles::{Error, Image, Pixels, Subtitles, TextRenderer, TextStyle};
use libfuzzer_sys::fuzz_target;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

/// Whether a letter gets into places where only the script's own words belong.
struct Reader(Arc<AtomicUsize>);
impl TextRenderer for Reader {
    fn draw(&mut self, script: &str, _: (u32, u32)) -> Result<Vec<Image>, Error> {
        let (_, events) = script.split_once("[Events]\n").unwrap();
        let mut events = events.lines();
        assert!(events.next().unwrap().starts_with("Format: "));
        let mut lines = 0;
        for line in events {
            assert!(line.starts_with("Dialogue: 0,0:00:00.00,9:59:59.99,Default,,"));
            // Every block is closed, and holds nothing but short commands.
            let mut rest = line;
            while let Some((before, block)) = rest.split_once('{') {
                assert!(!before.contains('}'));
                let (block, after) = block.split_once('}').unwrap();
                assert!(block.starts_with('\\') && block.len() < 100 && block.is_ascii());
                rest = after;
            }
            assert!(!rest.contains('}'));
            lines += 1;
        }
        assert!((1..=64).contains(&lines));
        self.0.store(lines, Relaxed);
        Ok(vec![Image {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            pixels: Pixels::Mask {
                coverage: Arc::new(vec![255]),
                color: [255; 4],
            },
            forced: false,
        }])
    }
}

fn take(input: &mut &[u8], size: usize) -> Vec<u8> {
    let (bytes, rest) = input.split_at(size.min(input.len()));
    *input = rest;
    bytes.to_vec()
}

// Format, then packets: flags, length of the settings, two bytes of length, settings, data.
fuzz_target!(|input: &[u8]| {
    let &[format, ref rest @ ..] = input else {
        return;
    };
    let mut data = rest;
    let track = Track {
        id: 1,
        kind: TrackKind::Subtitle,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec: [CodecId::SubRip, CodecId::WebVtt, CodecId::Ass][usize::from(format % 3)],
            extradata: vec![],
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
    let drawn = Arc::new(AtomicUsize::new(0));
    let mut style = TextStyle::default();
    if format & 0x80 != 0 {
        style.background = Some([0, 0, 0, 128]);
    }
    let size = [(1920, 1080), (720, 480), (1, 1), (65535, 3)][usize::from(format >> 5 & 3)];
    let mut subtitles = Subtitles::text(&track, Box::new(Reader(drawn.clone())), style).unwrap();
    let mut time = 0;
    for _ in 0..100 {
        let &[flags, settings, low, high, ref rest @ ..] = data else {
            break;
        };
        data = rest;
        time += i64::from(flags >> 4) * 20;
        let settings = take(&mut data, settings.into());
        let packet = Packet {
            side_data: vec![SideData {
                kind: SideDataKind::BlockAdditional,
                mapping_type: 0,
                id: 1,
                data: settings,
            }],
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
        let mut now = time * 1000;
        for _ in 0..3 {
            drawn.store(0, Relaxed);
            let picture = subtitles.draw(now, size).unwrap();
            assert!(drawn.load(Relaxed) == 0 || picture.images.len() == 1);
            // The same moment again costs nothing.
            drawn.store(0, Relaxed);
            assert!(!subtitles.draw(now, size).unwrap().changed);
            assert_eq!(drawn.load(Relaxed), 0);
            let Some(next) = subtitles.next_change() else {
                break;
            };
            assert!(next > now);
            now = next;
        }
    }
});
