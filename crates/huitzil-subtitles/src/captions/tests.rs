// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::Image;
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

use cea608::Decoder;
use std::sync::{Arc, Mutex};

fn feed(d: &mut Decoder, pairs: &[[u8; 2]]) {
    for &p in pairs {
        d.pair(p.map(parity), 0, 0, false)
    }
}

fn line(d: &Decoder, row: usize) -> String {
    d.screen.rows[row - 1]
        .iter()
        .map(|c| c.ch)
        .collect::<String>()
        .trim_end_matches('\0')
        .to_owned()
}

#[test]
fn parity_and_repeats() {
    let mut d = Decoder::new();
    feed(&mut d, &[[20, 41], *b"AB", [20, 33], [20, 33], [20, 33]]);
    assert_eq!(line(&d, 15), "");
    d.pair([0, parity(33)], 0, 0, false);
    d.pair([0, parity(b'Z')], 0, 0, false);
    d.pair([parity(20), 0], 0, 0, false);
    d.pair([parity(0), parity(b'Y')], 0, 0, false);
    d.pair([parity(b'X'), 0], 0, 0, false);
    assert_eq!(line(&d, 15), "■ZYX■");
    feed(&mut d, &[[20, 33]]);
    d.pair([20, 33].map(parity), 100_001, 0, false);
    assert_eq!(line(&d, 15), "■ZY");
}

#[test]
fn services_and_text() {
    for (channel, field, code) in [(Cc1, 0, 20), (Cc2, 0, 28), (Cc3, 1, 21), (Cc4, 1, 29)] {
        let (mut sub, log) = decoder(channel, 0.05);
        sub.push(&video(&[
            [field, code, 41],
            [field, 65, 66],
            [field, code ^ 8, 41],
            [field, 88, 88],
            [field, code, 42],
            [field, 88, 88],
            [field, code, 43],
            [field, 88, 88],
            [field, code, 41],
            [field, 67, 68],
        ]))
        .unwrap();
        sub.draw(0, (320, 240)).unwrap();
        assert!(log.lock().unwrap()[0].contains("ABCD"));
    }
    let mut d = Decoder::new();
    for p in [
        [21, 41],
        [1, 2],
        *b"no",
        [15, 99],
        *b"OK",
        [14, 1],
        *b"no",
        [20, 41],
        *b"!!",
    ] {
        d.pair(p.map(parity), 0, 1, false);
    }
    assert_eq!(line(&d, 15), "OK!!");
}

#[test]
fn memories_and_edits() {
    let mut d = Decoder::new();
    feed(
        &mut d,
        &[[20, 32], [20, 33], *b"AB", [20, 45], *b"CD", [20, 47]],
    );
    assert_eq!(line(&d, 15), "ABCD");
    feed(
        &mut d,
        &[[20, 41], [20, 45], [20, 34], [20, 35], [23, 34], [20, 36]],
    );
    assert_eq!(line(&d, 15), "AB");
    feed(&mut d, &[[20, 47], [20, 47], [20, 47]]);
    assert_eq!(line(&d, 15), "AB");
    feed(&mut d, &[[20, 32], *b"NO", [20, 46], [20, 47]]);
    assert_eq!(line(&d, 15), "");
    feed(&mut d, &[[20, 41], [20, 126], [23, 35], *b"XY"]);
    assert_eq!(line(&d, 15), format!("{}Y", "\0".repeat(31)));
    feed(&mut d, &[[20, 44]]);
    assert_eq!(line(&d, 15), "");
    for a in [17, 18, 21, 22, 23] {
        feed(&mut d, &[[a, 64], *b"OK"])
    }
    for row in [1, 3, 5, 7, 9] {
        assert_eq!(line(&d, row), "OK");
    }
}

#[test]
fn roll_window() {
    let mut d = Decoder::new();
    feed(
        &mut d,
        &[
            [20, 41],
            *b"NO",
            [20, 32],
            *b"no",
            [20, 39],
            *b"AA",
            [20, 45],
            *b"BB",
            [20, 45],
            *b"CC",
            [20, 45],
            *b"DD",
            [19, 64],
        ],
    );
    assert_eq!(line(&d, 9), "AA");
    assert_eq!(line(&d, 12), "DD");
    assert_eq!(line(&d, 15), "");
    feed(&mut d, &[[20, 38], [20, 37], [20, 39], [20, 45]]);
    assert_eq!(line(&d, 8), "");
    assert_eq!(line(&d, 9), "");
    assert_eq!(line(&d, 10), "CC");
    assert_eq!(line(&d, 11), "DD");
    feed(&mut d, &[*b"Hi", [28, 41], *b"no", [20, 39], *b"!!"]);
    assert_eq!(line(&d, 12), "Hi!!");
    feed(&mut d, &[[20, 47]]);
    assert_eq!(line(&d, 12), "");
}

#[test]
fn letters() {
    let mut d = Decoder::new();
    feed(
        &mut d,
        &[
            [20, 41],
            [42, 92],
            [94, 95],
            [96, 123],
            [124, 125],
            [126, 127],
            [17, 55],
            [17, 57],
            *b"Ax",
            [18, 32],
            *b"Bx",
            [19, 63],
        ],
    );
    assert_eq!(line(&d, 15), "áéíóúç÷Ññ■♪\0AÁB┘");
    for a in [18, 19] {
        for b in 32..64 {
            assert_ne!(chars::double(a, b), '\0')
        }
    }
}

#[test]
fn addresses_and_attributes() {
    let mut d = Decoder::new();
    feed(&mut d, &[[20, 41]]);
    for (i, a) in [17, 17, 18, 18, 21, 21, 22, 22, 23, 23, 16, 19, 19, 20, 20]
        .into_iter()
        .enumerate()
    {
        let high = matches!(i, 1 | 3 | 5 | 7 | 9 | 12 | 14);
        feed(
            &mut d,
            &[
                [20, 44],
                [a, if high { 105 } else { 73 }],
                [17, 47],
                [20, 40],
                *b"AB",
                [17, 34],
                *b"CD",
            ],
        );
        let r = &d.screen.rows[i];
        assert_eq!(r[2].ch, 'A');
        assert_eq!(r[2].style.color, Some([255, 0, 0]));
        assert!(r[2].style.italic && r[2].flash && r[2].style.underline);
        assert_eq!(r[5].style.color, Some([0, 255, 0]));
        assert!(!r[5].style.italic && !r[5].flash && !r[5].style.underline);
    }
    feed(
        &mut d,
        &[
            [20, 44],
            [20, 115],
            [23, 33],
            *b"A ",
            [16, 36],
            *b"B ",
            [23, 46],
            *b"C ",
            [23, 47],
            *b"D ",
            [23, 45],
            *b"E ",
            [16, 37],
            *b"F ",
        ],
    );
    let r = &d.screen.rows[14];
    assert!(r[5].style.underline && r[5].style.color.is_none());
    assert_eq!(r[7].style.background, Some([0, 0, 255, 255]));
    assert_eq!(r[9].style.color, Some([0; 3]));
    assert!(r[11].style.underline);
    assert_eq!(r[13].style.background, None);
    assert_eq!(r[15].style.background, Some([0, 0, 255, 128]));
}

type Log = Arc<Mutex<Vec<String>>>;
struct Recorder(Log);
impl TextRenderer for Recorder {
    fn draw(&mut self, script: &str, _: (u32, u32)) -> Result<Vec<Image>, Error> {
        self.0.lock().unwrap().push(script.into());
        Ok(vec![Image {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            pixels: crate::Pixels::Rgba(Arc::new(vec![255; 4])),
            forced: false,
        }])
    }
}

fn decoder(channel: CaptionChannel, size: f32) -> (Subtitles, Log) {
    let log = Log::default();
    let sub = Subtitles::captions(
        &track(CodecId::Mpeg2Video, None),
        channel,
        Box::new(Recorder(log.clone())),
        TextStyle {
            size,
            ..TextStyle::default()
        },
    )
    .unwrap();
    (sub, log)
}

#[test]
fn order_and_storage() {
    for dts in [true, false] {
        let (mut sub, log) = decoder(Cc1, 0.05);
        for (i, (pts, pairs)) in [
            (
                Some(0),
                vec![[0, 20, 41], [0, 65, 65], [1, 88, 88], [0, 0, 0]],
            ),
            (Some(3), vec![[0, 68, 68]]),
            (Some(1), vec![[0, 66, 66]]),
            (None, vec![[0, 67, 67]]),
            (Some(4), vec![]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut p = video(&pairs);
            p.pts = pts;
            p.dts = dts.then_some(i as i64 - 2);
            sub.push(&p).unwrap();
            if i == 0 {
                assert_eq!(sub.timeline.waiting.bytes, 4);
                assert_eq!(sub.next_change(), None)
            }
            if i == 1 {
                sub.draw(0, (100, 100)).unwrap();
                assert_eq!(sub.next_change(), None)
            }
        }
        assert_eq!(sub.timeline.waiting.bytes, 6);
        assert_eq!(sub.next_change(), Some(1));
        sub.draw(1, (100, 100)).unwrap();
        assert_eq!(sub.next_change(), if dts { None } else { Some(3) });
        sub.end();
        assert_eq!(sub.next_change(), Some(3));
        sub.draw(3, (100, 100)).unwrap();
        assert!(log.lock().unwrap().last().unwrap().contains("AABBCCDD"));
        sub.reset();
        sub.push(&video(&[[0, 20, 41]])).unwrap();
        assert_eq!(sub.next_change(), None);
    }
    let (mut sub, _) = decoder(Cc1, 0.05);
    sub.push(&packet(video(&[[0, 65, 65]]).data.as_slice().repeat(5000)))
        .unwrap();
    assert_eq!(sub.timeline.waiting.bytes, 8192);
    assert!(matches!(
        Subtitles::captions(
            &track(CodecId::Ass, None),
            Cc1,
            Box::new(Recorder(Log::default())),
            TextStyle::default()
        ),
        Err(Error::Unsupported)
    ));
}

#[test]
fn grid_and_spacing() {
    let (mut sub, log) = decoder(Cc1, 0.12);
    let size = (1000, 1000);
    sub.push(&video(&[
        [0, 20, 32],
        [0, 17, 86],
        [0, 65, 66],
        [0, 67, 68],
        [0, 69, 70],
        [0, 71, 72],
        [0, 17, 118],
        [0, 65, 66],
        [0, 67, 68],
        [0, 69, 70],
        [0, 71, 72],
        [0, 20, 47],
    ]))
    .unwrap();
    sub.draw(0, size).unwrap();
    sub.push(&video(&[
        [0, 20, 46],
        [0, 20, 118],
        [0, 32, 65],
        [0, 66, 67],
        [0, 68, 69],
        [0, 70, 32],
        [0, 20, 47],
    ]))
    .unwrap();
    sub.draw(1, size).unwrap();
    sub.push(&video(&[
        [0, 20, 41],
        [0, 20, 112],
        [0, 32, 65],
        [0, 17, 57],
        [0, 66, 32],
    ]))
    .unwrap();
    sub.draw(2, size).unwrap();
    let l = log.lock().unwrap();
    assert!(l[0].contains(r"\an2\pos(500,170)\q2"));
    assert!(l[0].contains(r"\an2\pos(500,290)"));
    assert!(l[1].contains(r"\an2\pos(500,900)\q2}ABCDEF"));
    assert!(l[2].contains(r"\an1\pos(125,900)\q2}A"));
    assert!(l[2].contains(r"\an1\pos(175,900)\q2}B"));
}

#[test]
fn flash_and_cache() {
    let (mut sub, log) = decoder(Cc1, 0.05);
    let size = (800, 600);
    let mut p = video(&[
        [0, 20, 32],
        [0, 20, 104],
        [0, 17, 47],
        [0, 65, 66],
        [0, 20, 40],
        [0, 67, 68],
    ]);
    sub.push(&p).unwrap();
    sub.draw(0, size).unwrap();
    assert!(log.lock().unwrap().is_empty());
    p = video(&[[0, 20, 47]]);
    sub.push(&p).unwrap();
    sub.draw(1, size).unwrap();
    sub.push(&video(&[[0, 20, 32], [0, 88, 88]])).unwrap();
    sub.draw(2, size).unwrap();
    assert_eq!(log.lock().unwrap().len(), 1);
    p = video(&[]);
    p.dts = Some(2_000_000);
    sub.push(&p).unwrap();
    assert_eq!(sub.next_change(), Some(500_000));
    sub.draw(500_000, size).unwrap();
    assert_eq!(sub.next_change(), Some(1_000_000));
    sub.draw(1_000_000, size).unwrap();
    sub.draw(17_000_000, size).unwrap();
    sub.draw(17_000_001, (400, 300)).unwrap();
    let l = log.lock().unwrap();
    assert_eq!(l.len(), 4);
    assert!(l[0].contains(r"\i1\u1\1c&H0000FF&"));
    assert!(l[1].contains(r"\alpha&HFF&"));
    assert_eq!(l[0], l[2]);
}

#[test]
fn backspace_keeps_preamble() {
    let mut d = Decoder::new();
    feed(&mut d, &[[20, 41], [20, 104], [65, 0], [20, 33], *b"BC"]);
    assert_eq!(d.screen.rows[14][0].style.color, Some([255, 0, 0]));
}

#[test]
fn reserved_pairs_do_not_switch_services() {
    let mut d = Decoder::new();
    feed(
        &mut d,
        &[[20, 41], *b"AA", [28, 34], *b"BB", [28, 35], *b"CC"],
    );
    assert_eq!(line(&d, 15), "AABBCC");
    for p in [[1, 2], [22, 32], *b"no", [15, 99]] {
        d.pair(p.map(parity), 0, 1, false);
    }
    assert_eq!(line(&d, 15), "AABBCC");
}

#[test]
fn silence_ends_what_types_along() {
    let size = (800, 600);
    let second = 1_000_000;
    for (codes, stays) in [
        ([[0, 20, 37], [0, 65, 66]], false),
        ([[0, 20, 41], [0, 65, 66]], false),
        ([[0, 20, 41], [0, 20, 47]], true),
    ] {
        let (mut sub, _) = decoder(Cc1, 0.05);
        sub.push(&video(&[[0, 20, 32], [0, 67, 68]])).unwrap();
        sub.push(&video(&codes)).unwrap();
        // The other channel says nothing about this one.
        for (time, pair) in [(10, [0, 69, 70]), (20, [0, 28, 41])] {
            let mut p = video(&[pair]);
            p.pts = Some(time * second);
            sub.push(&p).unwrap();
        }
        let mut p = video(&[]);
        p.dts = Some(60 * second);
        sub.push(&p).unwrap();
        for (time, there) in [
            (0, true),
            (10, true),
            (20, true),
            (25, true),
            (26, stays),
            (59, stays),
        ] {
            let images = sub.draw(time * second, size).unwrap().images;
            assert_eq!(!images.is_empty(), there, "{codes:?} {time}");
            if time == 25 {
                assert_eq!(sub.next_change(), (!stays).then_some(26 * second));
            }
        }
    }
}

#[test]
fn start_codes() {
    // Every way in which up to seven zeros, ones and other bytes can follow each other.
    for mut n in 0..3u32.pow(7) {
        let data = [(); 7].map(|()| {
            let digit = (n % 3) as u8;
            n /= 3;
            digit
        });
        for data in [&data[..], &data[..2]] {
            let first = data.windows(3).position(|w| w == [0, 0, 1]);
            assert_eq!(find::start_code(data), first, "{data:?}");
        }
    }
}

/// CC-D15. Pairs follow each other picture by picture, empty ones too, and need no later packet if the length is known.
#[test]
fn quicktime_samples() {
    let sample = |boxes: &[(&[u8; 4], &[[u8; 2]])]| {
        let mut data = vec![];
        for (kind, pairs) in boxes {
            data.extend((8 + 2 * pairs.len() as u32).to_be_bytes());
            data.extend(*kind);
            data.extend(pairs.as_flattened().iter().map(|&b| parity(b)));
        }
        data
    };
    let track = track(CodecId::Cea608, None);
    let first = [[20, 41], *b"Hi", [0, 0], *b"Yo"];
    let data = sample(&[
        (b"cdat", &first),
        (b"free", &[[20, 41]]),
        (b"cdt2", &[[21, 41], *b"Si"]),
    ]);
    // The length, and when the second and the fourth pair of the first field come.
    for (duration, hi, yo) in [
        (160_000, 40_000, 120_000),
        (5_000_000, 33_367, 100_101),
        (0, 33_367, 100_101),
    ] {
        for (channel, times, words) in [(Cc1, &[hi, yo][..], "HiYo"), (Cc3, &[hi], "Si")] {
            let log = Log::default();
            let mut sub = Subtitles::captions(
                &track,
                channel,
                Box::new(Recorder(log.clone())),
                TextStyle::default(),
            )
            .unwrap();
            let mut p = packet(data.clone());
            p.duration = duration;
            assert_eq!(caption_channels(&track, &p).collect::<Vec<_>>(), [Cc1, Cc3]);
            sub.push(&p).unwrap();
            if duration == 0 {
                assert_eq!(sub.next_change(), None);
                sub.end();
            }
            assert_eq!(sub.next_change(), Some(0));
            for &time in times {
                assert!(!sub.draw(time - 1, (100, 100)).unwrap().changed);
                assert_eq!(sub.next_change(), Some(time));
                assert!(sub.draw(time, (100, 100)).unwrap().changed);
            }
            assert!(log.lock().unwrap().last().unwrap().contains(words));
            // They go after 16 seconds, but the next sample can come before that.
            assert_eq!(sub.next_change().is_some(), duration == 0);
        }
    }
    for cut in 0..data.len() {
        let p = packet(data[..cut].to_vec());
        assert!(
            caption_channels(&track, &p).count() < 2,
            "a box that was cut off"
        );
    }
    let zero = packet(vec![0, 0, 0, 0, b'c', b'd', b'a', b't', 148, 41]);
    assert_eq!(caption_channels(&track, &zero).count(), 0);
}

/// CC-D10, IMG-D07. How far the captions are complete doesn't depend on the clock.
#[test]
fn changes_are_known_after_the_clock_goes_back() {
    let (mut sub, _) = decoder(Cc1, 0.05);
    for (i, pair) in [[0, 20, 41], [0, 65, 65], [0, 66, 66], [0, 67, 67]]
        .into_iter()
        .enumerate()
    {
        let mut p = video(&[pair]);
        p.pts = Some(i as i64 * 1_000_000);
        sub.push(&p).unwrap();
    }
    sub.end();
    sub.draw(1_500_000, (100, 100)).unwrap();
    assert_eq!(sub.next_change(), Some(2_000_000));
    sub.draw(500_000, (100, 100)).unwrap();
    assert_eq!(sub.next_change(), Some(1_000_000));
}

/// IMG-D07. Every picture has a packet here, and what was dropped long ago still counts for what is shown.
#[test]
fn small_steps_back_cost_nothing() {
    let (mut sub, log) = decoder(Cc1, 0.05);
    let time = |i: i64| i * 33_000;
    for i in 0..6000 {
        let mut p = video(&match i {
            0 => vec![[0, 20, 37]],
            1 => vec![[0, 72, 105]],
            // Now and then a new line. In between only a colour is chosen.
            _ if i % 400 == 0 => vec![[0, 20, 45], [0, 65 + (i / 400) as u8, 66]],
            _ => vec![[0, 23, 33]],
        });
        p.pts = Some(time(i));
        sub.push(&p).unwrap();
        sub.draw(time(i), (100, 100)).unwrap();
    }
    assert!(log.lock().unwrap().last().unwrap().contains("OB"));
    let drawn = log.lock().unwrap().len();
    for i in 0..50 {
        assert!(
            !sub.draw(time(5990 - i), (100, 100)).unwrap().changed,
            "{i}"
        );
        assert!(!sub.draw(time(5999), (100, 100)).unwrap().changed, "{i}");
    }
    assert_eq!(log.lock().unwrap().len(), drawn);
    sub.draw(time(5500), (100, 100)).unwrap();
    let script = log.lock().unwrap().last().unwrap().clone();
    assert!(script.contains("NB") && script.contains("MB") && !script.contains("OB"));
}

/// IMG-D07. After any steps in time the picture is the one that playing up to there gives.
#[test]
fn any_way_leads_to_the_same_picture() {
    let load = || {
        let (mut sub, log) = decoder(Cc1, 0.05);
        for i in 0..1500 {
            let letter = 65 + (i * 7 % 26) as u8;
            let mut p = video(&match i % 50 {
                0 => vec![[0, 20, 37 + (i / 50 % 3) as u8], [0, 20, 45]],
                20 => vec![[0, 20, 40]],
                30 => vec![[0, 20, 32]],
                49 => vec![[0, 20, 47]],
                _ => vec![[0, letter, 32]],
            });
            p.pts = Some(i * 100_000 + i / 700 * 20_000_000);
            sub.push(&p).unwrap();
        }
        (sub, log)
    };
    let (mut sub, log) = load();
    let mut time = 0;
    for i in 0..60i64 {
        time = (time + i * i * 7_654_321) % 200_000_000;
        let there = !sub.draw(time, (100, 100)).unwrap().images.is_empty();
        let next = sub.next_change();
        let (mut straight, other) = load();
        for t in (0..time).step_by(3_000_000) {
            straight.draw(t, (100, 100)).unwrap();
        }
        let shown = !straight.draw(time, (100, 100)).unwrap().images.is_empty();
        assert_eq!((there, next), (shown, straight.next_change()), "{time}");
        if there {
            assert_eq!(log.lock().unwrap().last(), other.lock().unwrap().last());
        }
    }
}

/// Draws CEA-708 commands of service 1, given with their times in seconds. Returns the scripts, empty for no picture.
fn dtvcc(blocks: &[(i64, &[u8])], times: &[i64], size: (u32, u32)) -> Vec<String> {
    let log = Log::default();
    let mut sub = Subtitles::captions_708(
        &track(CodecId::Mpeg2Video, None),
        1,
        Box::new(Recorder(log.clone())),
        TextStyle::default(),
    )
    .unwrap();
    for (i, (time, block)) in blocks.iter().enumerate() {
        let mut bytes = vec![0, 1 << 5 | block.len() as u8];
        bytes.extend(*block);
        bytes.resize(bytes.len().next_multiple_of(2), 0);
        bytes[0] = (i as u8) << 6 | (bytes.len() / 2) as u8;
        let mut data = b"\0\0\x01\xb2GA94\x03".to_vec();
        data.extend([0xc0 | (bytes.len() / 2) as u8, 255]);
        for (n, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            data.extend([if n == 0 { 0xff } else { 0xfe }, pair[0], pair[1]]);
        }
        let mut p = packet(data);
        p.pts = Some(time * 1_000_000);
        sub.push(&p).unwrap();
    }
    let mut draw = |&time: &i64| {
        let there = !sub.draw(time * 1_000_000, size).unwrap().images.is_empty();
        let script = log.lock().unwrap().last().cloned();
        script.filter(|_| there).unwrap_or_default()
    };
    times.iter().map(&mut draw).collect()
}
/// Window 0, visible, with one row more than `rows` says and its upper left corner at 0, 0.
const fn window(rows: u8) -> [u8; 7] {
    [0x98, 0x20, 0, 0, rows, 31, 0]
}
fn dtvcc_words(commands: &[u8]) -> String {
    let block = [&window(1), commands].concat();
    let script = dtvcc(&[(0, &block)], &[0], (1600, 900)).remove(0);
    let lines = script.lines().filter_map(|l| l.strip_prefix("Dialogue: "));
    let words = lines.map(|l| {
        let mut text = l.splitn(10, ',').nth(9).unwrap().to_owned();
        while let (Some(a), Some(b)) = (text.find('{'), text.find('}')) {
            text.replace_range(a..=b, "");
        }
        text
    });
    words.collect::<Vec<_>>().join("/")
}

/// CC-D16. A window that is defined again gets its new number of rows.
#[test]
fn dtvcc_window_grows_and_shrinks() {
    let grown = [&window(0)[..], b"A", &window(2), b"\rB\rC"].concat();
    let small = [&grown[..], &window(1), b"\rD"].concat();
    let shown = dtvcc(&[(0, &grown), (1, &small)], &[0, 1], (1600, 900));
    assert!(
        ["A", "B", "C"]
            .iter()
            .all(|c| shown[0].contains(&format!("}}{c}\n"))),
        "{}",
        shown[0]
    );
    let there = |c: &&str| shown[1].contains(&format!("}}{c}\n"));
    assert_eq!(
        ["A", "B", "C", "D"]
            .iter()
            .filter(|c| there(c))
            .collect::<Vec<_>>(),
        [&"C", &"D"]
    );
}

/// CC-D16. Clearing takes away letters, not the choice of italics and colour.
#[test]
fn dtvcc_clear_keeps_the_pen() {
    for clear in [&[0x0c][..], &[0x88, 1]] {
        let block = [
            &window(1),
            &[0x90, 5, 0x80, 0x91, 0x30, 0xc0, 0][..],
            b"A",
            clear,
            b"B",
        ]
        .concat();
        let shown = dtvcc(&[(0, &block)], &[0], (1600, 900)).remove(0);
        assert!(shown.contains(r"\i1\1c&H0000FF&"), "{shown}");
        assert!(shown.contains("}B\n") && !shown.contains("AB"));
    }
}

/// CC-D16.
#[test]
fn dtvcc_carriage_return_erases_the_row() {
    assert_eq!(dtvcc_words(b"One\rLong row\x0eTwo"), "One/Two");
}

/// CC-D16. Commands of the extended sets are skipped with what follows them.
#[test]
fn dtvcc_extended_commands() {
    for (code, length) in [
        (0x00, 0),
        (0x07, 0),
        (0x08, 1),
        (0x0f, 1),
        (0x10, 2),
        (0x17, 2),
        (0x18, 3),
        (0x1f, 3),
        (0x80, 4),
        (0x87, 4),
        (0x88, 5),
        (0x8f, 5),
    ] {
        let skipped = [b"A\x10", &[code][..], &b"xxxxx"[..length], b"B"].concat();
        assert_eq!(dtvcc_words(&skipped), "AB", "{code:x}");
    }
}

/// CC-D17.
#[test]
fn dtvcc_letters() {
    assert_eq!(
        dtvcc_words(b"\x10\x7a\x10\x7b\x10\x7c\x10\x7d\x10\x7e\x10\x7f"),
        "│┐└─┘┌"
    );
    assert_eq!(dtvcc_words(b"A\x10\xa0\x10\xb0B"), "A__B");
}

/// CC-D18. What was written into a visible window goes when nothing follows. A window that was shown whole stays.
#[test]
fn dtvcc_silence() {
    let mut hidden = window(1);
    hidden[1] = 0;
    let typed = [&window(1), &b"Hi"[..]].concat();
    let whole = [&hidden, &b"Hi\x89\x01"[..]].concat();
    for (block, stays) in [(typed, false), (whole, true)] {
        let blocks: [(i64, &[u8]); 2] = [(0, &block), (10, &[3])];
        let shown = dtvcc(&blocks, &[9, 25, 26, 60, 25, 5], (1600, 900));
        let there = shown.iter().map(|s| s.contains("Hi")).collect::<Vec<_>>();
        assert_eq!(there, [true, true, stays, stays, true, true]);
    }
}

/// CC-D19. Windows stand at their anchor within the middle 80% of the picture.
#[test]
fn dtvcc_places_windows() {
    let define = |anchor_v, anchor_h, id: u8, style: u8| {
        [0x98, 0x20, anchor_v, anchor_h, id << 4 | 1, 20, style << 3]
    };
    // A row has 1/15 of 720 pixels, a column 1/42 of 1280 (1/32 of 960 in a 4:3 picture).
    for (window, size, first, second) in [
        (
            define(0, 0, 0, 0),
            (1600, 900),
            r"\an1\pos(160,138)",
            r"\an1\pos(160,186)",
        ),
        (
            define(75, 105, 7, 0),
            (1600, 900),
            r"\an1\pos(480,762)",
            r"\an1\pos(480,810)",
        ),
        (
            define(75, 105, 7, 3),
            (1600, 900),
            r"\an2\pos(800,762)",
            r"\an2\pos(800,810)",
        ),
        (
            define(0x80 | 50, 50, 4, 0),
            (1600, 900),
            r"\an1\pos(480,450)",
            r"\an1\pos(480,498)",
        ),
        (
            define(0, 80, 1, 0),
            (1200, 900),
            r"\an1\pos(285,138)",
            r"\an1\pos(285,186)",
        ),
        // Beyond the edge.
        (
            define(75, 209, 0, 0),
            (1600, 900),
            r"\an1\pos(800,762)",
            r"\an1\pos(800,810)",
        ),
    ] {
        let block = [&window[..], b"One\rTwo"].concat();
        let shown = dtvcc(&[(0, &block)], &[0], size).remove(0);
        assert!(
            shown.contains(&format!(r"{first}\q2}}One")),
            "{first}: {shown}"
        );
        assert!(
            shown.contains(&format!(r"{second}\q2}}Two")),
            "{second}: {shown}"
        );
    }
    // Justification, set by command: right and centre. A pen location moves the first letter.
    let set = |justify| [0x97, 0, 0, justify, 0];
    let block = [&define(0, 0, 0, 0)[..], &set(1), b"One", &set(2), b"Two"].concat();
    let shown = dtvcc(&[(0, &block)], &[0], (1600, 900)).remove(0);
    assert!(
        shown.contains(r"\an2\pos(480,138)\q2}Two") && !shown.contains("One"),
        "{shown}"
    );
    let block = [&define(0, 0, 0, 0)[..], &[0x92, 1, 21], b"Far"].concat();
    let shown = dtvcc(&[(0, &block)], &[0], (1600, 900)).remove(0);
    assert!(shown.contains(r"\an1\pos(800,186)\q2}Far"), "{shown}");
}
