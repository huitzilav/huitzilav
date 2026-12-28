// SPDX-License-Identifier: MPL-2.0
#![no_main]
use huitzil_core::*;
use huitzil_subtitles::{
    CaptionChannel, Error, Image, Pixels, Subtitles, TextRenderer, TextStyle, caption_channels,
};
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
        assert!((1..=128).contains(&lines));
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

// Format, then packets: flags, length and either raw packets or pairs.
fuzz_target!(|input: &[u8]| {
    let &[format, ref rest @ ..] = input else {
        return;
    };
    let mut data = rest;
    let track = Track {
        id: 1,
        kind: TrackKind::Video,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec: if format == 255 {
                CodecId::Cea608
            } else {
                [CodecId::H264, CodecId::Hevc, CodecId::Mpeg2Video][usize::from(format % 3)]
            },
            extradata: vec![],
            audio: None,
            video: None,
            nal_format: Some(if format & 4 == 0 {
                NalFormat::AnnexB
            } else {
                NalFormat::LengthPrefixed(1 + (format >> 3 & 3))
            }),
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
    let mut subtitles = Subtitles::captions(
        &track,
        [
            CaptionChannel::Cc1,
            CaptionChannel::Cc2,
            CaptionChannel::Cc3,
            CaptionChannel::Cc4,
        ][usize::from(format >> 5 & 3)],
        Box::new(Reader(drawn.clone())),
        style,
    )
    .unwrap();
    let mut time = 0;
    for _ in 0..100 {
        let &[flags, length, ref rest @ ..] = data else {
            break;
        };
        data = rest;
        time += i64::from(flags >> 4) * 20;
        let raw = take(&mut data, length.into());
        let payload = if flags & 1 == 0 {
            wrap(&track, flags, &raw)
        } else {
            raw
        };
        let packet = Packet {
            track_id: 1,
            pts: (flags & 8 == 0).then_some(time + i64::from(flags >> 4 & 3) * 20),
            dts: (format & 128 == 0).then_some(time),
            duration: i64::from(flags >> 1) * 8,
            keyframe: true,
            pos: 0,
            data: PacketBuf::Vec(payload),
            side_data: vec![],
            trim_start_samples: 0,
            trim_end_samples: 0,
        };
        if flags & 4 != 0 {
            subtitles.reset()
        }
        let _ = caption_channels(&track, &packet).count();
        subtitles.push(&packet).unwrap();
        let now = time * 1000;
        subtitles.draw(now, size).unwrap();
        drawn.store(0, Relaxed);
        assert!(!subtitles.draw(now, size).unwrap().changed);
        assert_eq!(drawn.load(Relaxed), 0);
        assert!(subtitles.next_change().is_none_or(|t| t > now));
    }
    subtitles.draw(i64::MAX, size).unwrap();
    assert_eq!(subtitles.next_change(), None);
});

// Give the screen decoder a chance without having to discover all the headers.
fn wrap(t: &Track, flags: u8, data: &[u8]) -> Vec<u8> {
    let odd = |&b: &u8| if b.count_ones() % 2 == 0 { b ^ 128 } else { b };
    if t.codec.codec == CodecId::Cea608 {
        let mut sample = (data.len() as u32 + 8).to_be_bytes().to_vec();
        sample.extend(if flags & 2 == 0 { b"cdat" } else { b"cdt2" });
        sample.extend(data.iter().map(odd));
        return sample;
    }
    let n = (data.len() / 2).min(31);
    let mut body = b"GA94\x03".to_vec();
    body.extend([0xc0 | n as u8, 255]);
    for pair in data.chunks_exact(2).take(n) {
        body.push(0xfc | (flags >> 1 & 1));
        body.extend(pair.iter().map(odd));
    }
    body.push(255);
    let mut prefix = vec![0, 0, 1];
    if t.codec.codec == CodecId::Mpeg2Video {
        prefix.push(0xb2);
        prefix.extend(body);
        return prefix;
    }
    let mut unit = if t.codec.codec == CodecId::H264 {
        vec![6]
    } else {
        vec![78, 1]
    };
    unit.extend([4, body.len() as u8 + 3, 181, 0, 49]);
    unit.extend(body);
    unit.push(128);
    if let Some(NalFormat::LengthPrefixed(n)) = t.codec.nal_format {
        prefix = (unit.len() as u32).to_be_bytes()[4 - n as usize..].to_vec();
    }
    prefix.extend(unit);
    prefix
}
