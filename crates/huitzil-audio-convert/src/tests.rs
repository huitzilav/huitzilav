// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::f64::consts::PI;

const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
const EXACT: Settings = Settings {
    bass: 0.0,
    may_exceed: true,
};

fn format(sample_rate: u32, layout: u32) -> AudioFormat {
    AudioFormat {
        sample_rate,
        channels: layout.count_ones() as u16,
        layout,
    }
}
/// The rows of the table between two masks.
fn rows(from: u32, to: u32, settings: Settings) -> Vec<Vec<f32>> {
    let mut c = Converter::with_settings(format(48000, to), settings).unwrap();
    let silence = vec![0.0; from.count_ones() as usize];
    let input = Input::Interleaved(Block::F32(&silence));
    c.convert(format(48000, from), input, &mut vec![]).unwrap();
    let rows = c.matrix().chunks_exact(silence.len());
    rows.map(<[f32]>::to_vec).collect()
}
/// Everything that comes out if the sound goes in in packets of these lengths.
fn convert(from: AudioFormat, to: AudioFormat, sound: &[f32], packets: &[usize]) -> Vec<f32> {
    feed(&mut Converter::new(to).unwrap(), from, to, sound, packets)
}
fn feed(
    c: &mut Converter,
    from: AudioFormat,
    to: AudioFormat,
    mut sound: &[f32],
    packets: &[usize],
) -> Vec<f32> {
    let (mut all, mut out) = (vec![], vec![]);
    let channels = usize::from(from.channels);
    let mut taken = 0;
    let check = |taken: usize, given: usize, converted: Converted, out: &[f32]| {
        assert_eq!(converted.frames, out.len() / usize::from(to.channels));
        if converted.frames > 0 {
            let place = given as f64 / f64::from(to.sample_rate);
            let early = taken as f64 / f64::from(from.sample_rate) - place;
            assert!((converted.early.as_secs_f64() - early.max(0.0)).abs() < 2e-9);
        }
    };
    for &n in packets.iter().cycle() {
        if sound.is_empty() {
            break;
        }
        let packet = sound.split_off(..(n * channels).min(sound.len())).unwrap();
        let input = Input::Interleaved(Block::F32(packet));
        let converted = c.convert(from, input, &mut out).unwrap();
        check(taken, all.len() / usize::from(to.channels), converted, &out);
        taken += packet.len() / channels;
        all.extend_from_slice(&out);
    }
    let converted = c.finish(&mut out).unwrap();
    check(taken, all.len() / usize::from(to.channels), converted, &out);
    all.extend_from_slice(&out);
    all
}
fn tone(rate: u32, frequency: f64, frames: usize) -> Vec<f32> {
    let step = 2.0 * PI * frequency / f64::from(rate);
    (0..frames)
        .map(|i| (step * i as f64).sin() as f32 * 0.5)
        .collect()
}
/// Something without a pattern.
fn noise(count: usize) -> Vec<f32> {
    let mut x = 1u32;
    (0..count)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 8) as f32 / (1 << 24) as f32 - 0.5
        })
        .collect()
}

#[test]
fn tables_of_the_standards() {
    // BS.775-4, table 2. L, R, C, the bass channel, LS, RS.
    let table: [(u32, &[[f32; 6]]); 6] = [
        (0x4, &[[H, H, 1., 0., 0.5, 0.5]]),
        (0x3, &[[1., 0., H, 0., H, 0.], [0., 1., H, 0., 0., H]]),
        (
            0x7,
            &[
                [1., 0., 0., 0., H, 0.],
                [0., 1., 0., 0., 0., H],
                [0., 0., 1., 0., 0., 0.],
            ],
        ),
        (
            0x103,
            &[
                [1., 0., H, 0., 0., 0.],
                [0., 1., H, 0., 0., 0.],
                [0., 0., 0., 0., H, H],
            ],
        ),
        (
            0x107,
            &[
                [1., 0., 0., 0., 0., 0.],
                [0., 1., 0., 0., 0., 0.],
                [0., 0., 1., 0., 0., 0.],
                [0., 0., 0., 0., H, H],
            ],
        ),
        (
            0x33,
            &[
                [1., 0., H, 0., 0., 0.],
                [0., 1., H, 0., 0., 0.],
                [0., 0., 0., 0., 1., 0.],
                [0., 0., 0., 0., 0., 1.],
            ],
        ),
    ];
    for (to, table) in table {
        assert_eq!(rows(0x3f, to, EXACT), table, "{to:x}");
        assert_eq!(rows(0x60f, to, EXACT), table, "side {to:x}");
    }

    // TS 103 190-1, table 219: what goes to L and to LS of 5.1.
    let seven = |from, left: [f32; 8], surround: [f32; 8]| {
        let rows = rows(from, 0x3f, EXACT);
        assert_eq!((&rows[0][..], &rows[4][..]), (&left[..], &surround[..]));
    };
    let left = [1., 0., 0., 0., 0., 0., 0., 0.];
    seven(0x63f, left, [0., 0., 0., 0., H, 0., H, 0.]);
    assert_eq!(rows(0x63f, 0x60f, EXACT), rows(0x63f, 0x3f, EXACT));
    let surround = [0., 0., 0., 0., 1., 0., 0., 0.];
    seven(0xff, [1., 0., 0., 0., 0., 0., H, 0.], surround);
    seven(0x503f, [1., 0., 0., 0., 0., 0., H, 0.], surround);

    // One step after the other, and one surround channel (A/52 7.8.1).
    let left = [1., 0., H, 0., 0.5, 0., 0.5, 0.];
    assert_eq!(rows(0x63f, 0x3, EXACT)[0], left);
    assert_eq!(rows(0x107, 0x3, EXACT)[1], [0., 1., H, 0.5]);
    assert_eq!(rows(0x4, 0x3, Settings::default()), [[H], [H]]);
}

#[test]
fn never_beyond_full_scale() {
    // A/52 7.8.2.
    let sum = 1.0 + 2.0 * std::f64::consts::FRAC_1_SQRT_2;
    let (one, less) = (
        (1.0 / sum) as f32,
        (std::f64::consts::FRAC_1_SQRT_2 / sum) as f32,
    );
    assert!((one - 0.4142).abs() < 1e-4 && (less - 0.2929).abs() < 1e-4);
    assert_eq!(
        rows(0x3f, 0x3, Settings::default()),
        [[one, 0., less, 0., less, 0.], [0., one, less, 0., 0., less]]
    );
    let bass = Settings {
        bass: -1.0,
        ..Settings::default()
    };
    for from in 1..=8 {
        for to in 1..=8 {
            let (from, to) = (AudioFormat::new(1, from), AudioFormat::new(1, to));
            for row in rows(from.layout, to.layout, bass) {
                assert!(row.iter().map(|f| f.abs()).sum::<f32>() < 1.000_001);
            }
        }
    }
}

#[test]
fn every_speaker_has_its_place() {
    // Where each speaker is heard and how loud: in stereo, in 5.1 and in 7.1.
    type Place = (u32, f32);
    let places: [(u32, Place, Place, Place); 18] = [
        (0x1, (0x1, 1.0), (0x1, 1.0), (0x1, 1.0)),
        (0x2, (0x2, 1.0), (0x2, 1.0), (0x2, 1.0)),
        (0x4, (0x3, H), (0x4, 1.0), (0x4, 1.0)),
        (0x8, (0x3, 0.25), (0x8, 1.0), (0x8, 1.0)),
        (0x10, (0x1, H), (0x10, 1.0), (0x200, 1.0)),
        (0x20, (0x2, H), (0x20, 1.0), (0x400, 1.0)),
        (0x40, (0x1, H), (0x1, H), (0x1, H)),
        (0x80, (0x2, H), (0x2, H), (0x2, H)),
        (0x100, (0x3, 0.5), (0x30, H), (0x30, H)),
        (0x200, (0x1, H), (0x10, 1.0), (0x200, 1.0)),
        (0x400, (0x2, H), (0x20, 1.0), (0x400, 1.0)),
        (0x800, (0x3, 0.5), (0x3, 0.5), (0x3, 0.5)),
        (0x1000, (0x1, H), (0x1, H), (0x1, H)),
        (0x2000, (0x3, 0.5), (0x4, H), (0x4, H)),
        (0x4000, (0x2, H), (0x2, H), (0x2, H)),
        (0x8000, (0x1, 0.5), (0x10, H), (0x200, H)),
        (0x10000, (0x3, 0.5 * H), (0x30, 0.5), (0x30, 0.5)),
        (0x20000, (0x2, 0.5), (0x20, H), (0x400, H)),
    ];
    let settings = Settings {
        bass: 0.25,
        ..EXACT
    };
    let place = |from: u32, to: u32, speaker: u32| {
        let channel = (from & (speaker - 1)).count_ones() as usize;
        let on = rows(from, to, settings);
        let speakers = (0..18).map(|i| 1 << i).filter(|s| to & s != 0);
        let heard = speakers.zip(on).filter(|(_, row)| row[channel] != 0.0);
        heard.fold((0, 0.0), |(mask, gain), (speaker, row)| {
            assert!(mask == 0 || gain == row[channel], "{from:x} {to:x}");
            (mask | speaker, row[channel])
        })
    };
    for (speaker, stereo, five, seven) in places {
        // With another one, because a single channel is always the centre.
        let from = speaker | if speaker == 0x1 { 0x2 } else { 0x1 };
        assert_eq!(place(from, 0x3, speaker), stereo, "{speaker:x}");
        assert_eq!(place(from, 0x3f, speaker), five, "{speaker:x}");
        assert_eq!(place(from, 0x63f, speaker), seven, "{speaker:x}");
        // The name of the only pair makes no difference.
        let side = match five {
            (pair @ 0x10..0x40, gain) => (pair << 5, gain),
            other => other,
        };
        assert_eq!(place(from, 0x60f, speaker), side, "{speaker:x}");
        assert_eq!(place(from, 0x4, speaker).0, 0x4, "{speaker:x}");
    }
    // Every channel of the usual layouts, in every other one that has the same speaker.
    for from in (2..=8).map(|n| AudioFormat::new(1, n).layout) {
        for to in (1..=8).map(|n| AudioFormat::new(1, n).layout) {
            for speaker in (0..11).map(|i| 1 << i).filter(|s| from & s != 0) {
                let (heard, _) = place(from, to, speaker);
                assert_ne!(heard, 0);
                if to & speaker != 0 && speaker & 0x630 == 0 {
                    assert_eq!(heard, speaker);
                }
            }
        }
    }
    // Both pairs stay apart if the target has both.
    assert_eq!(place(0x63f, 0x63f, 0x10), (0x10, 1.0));
    // Steps multiply.
    let rows = rows(0x8003, 0x3, EXACT);
    assert_eq!(rows, [[1., 0., 0.5], [0., 1., 0.]]);
}

#[test]
fn speakers_that_are_meant() {
    let stereo = AudioFormat::new(48000, 2);
    let mut out = vec![];
    let mut table = |channels, layout| {
        let from = AudioFormat {
            sample_rate: 48000,
            channels,
            layout,
        };
        let sound = vec![0.0; channels.into()];
        let mut c = Converter::with_settings(stereo, EXACT).unwrap();
        c.convert(from, Input::Interleaved(Block::F32(&sound)), &mut out)?;
        Ok(c.matrix().to_vec())
    };
    // One channel is the centre. No mask or one that doesn't fit is the usual one.
    assert_eq!(table(1, 0x1), Ok(vec![H, H]));
    assert_eq!(table(1, 0x8000_0000), Ok(vec![H, H]));
    assert_eq!(table(6, 0), table(6, 0x3f));
    assert_eq!(table(6, 0x3), table(6, 0x3f));
    assert_eq!(table(2, 0x4_0001), Err(Error::Unsupported));
}

#[test]
fn bass_only_if_wanted() {
    let with = |bass| Settings { bass, ..EXACT };
    assert_eq!(rows(0xb, 0x3, with(0.0)), [[1., 0., 0.], [0., 1., 0.]]);
    assert_eq!(rows(0xb, 0x3, with(0.25)), [[1., 0., 0.25], [0., 1., 0.25]]);
    assert_eq!(rows(0xb, 0x4, with(0.25)), [[H, H, 0.25]]);
    assert_eq!(rows(0xb, 0xb, with(0.25))[2], [0., 0., 1.]);
}

#[test]
fn forms_of_samples() {
    let stereo = AudioFormat::new(48000, 2);
    let blocks = [
        (Block::U8(&[0, 128, 192, 255]), 127.0 / 128.0),
        (Block::S16(&[-32768, 0, 16384, i16::MAX]), 32767.0 / 32768.0),
        (Block::S32(&[i32::MIN, 0, 1 << 30, i32::MAX]), 1.0),
        (Block::F32(&[-1.0, 0.0, 0.5, f32::NAN]), 0.0),
        (Block::F32(&[-1.0, 0.0, 0.5, f32::MAX]), f32::MAX),
        (Block::F64(&[-1.0, 0.0, 0.5, 1e300]), 0.0),
        (
            Block::F64(&[-1.0, 0.0, 0.5, 0.1]),
            0.1, // rounded
        ),
    ];
    let mut out = vec![];
    for (block, last) in blocks {
        let mut c = Converter::new(stereo).unwrap();
        let input = Input::Interleaved(block);
        c.convert(stereo, input, &mut out).unwrap();
        assert_eq!(out, [-1.0, 0.0, 0.5, last]);
        // Also where they are mixed.
        c.convert(AudioFormat::new(48000, 4), input, &mut out)
            .unwrap();
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|x| x.is_finite()));
    }
    let long: Vec<f32> = noise(4000);
    let mut bad = long.clone();
    bad[700] = f32::INFINITY;
    let mut c = Converter::new(stereo).unwrap();
    c.convert(stereo, Input::Interleaved(Block::F32(&bad)), &mut out)
        .unwrap();
    bad[700] = 0.0;
    assert_eq!(out, bad);
    // One block per channel.
    let [left, right] = [0, 1].map(|c| long.iter().skip(c).step_by(2).copied().collect::<Vec<_>>());
    let planes = [Block::F32(&left), Block::F32(&right)];
    let converted = c.convert(stereo, Input::Planar(&planes), &mut out).unwrap();
    assert_eq!((converted.frames, &out), (2000, &long));
    c.convert(format(48000, 0x4), Input::Planar(&planes[..1]), &mut out)
        .unwrap();
    let both: Vec<f32> = left.iter().flat_map(|&x| [x * H, x * H]).collect();
    assert!(out == both);
}

#[test]
fn damage_does_not_reach_the_library() {
    let to = format(48000, 0x3);
    for from in [format(44100, 0x3), format(44101, 0x3f)] {
        let channels = usize::from(from.channels);
        let good = noise(3000 * channels);
        let (mut bad, mut silenced) = (good.clone(), good);
        for (i, x) in [(700, f32::MAX), (701, f32::NAN), (900, -1e30)] {
            // The whole frame, so that nothing else is mixed with it.
            bad[i * channels..][..channels].fill(x);
            silenced[i * channels..][..channels].fill(0.0);
        }
        assert!(convert(from, to, &bad, &[1000]) == convert(from, to, &silenced, &[1000]));
        let loud = convert(from, to, &vec![1e19; 3000 * channels], &[1000]);
        assert!(
            loud[2000..4000]
                .iter()
                .all(|x| (x / 1e19 - 1.0).abs() < 1e-3)
        );
        let mut c = Converter::new(to).unwrap();
        c.set_matrix(from, &vec![f32::MAX; 2 * channels]).unwrap();
        let out = feed(&mut c, from, to, &bad, &[1000]);
        assert!(out.iter().all(|x| x.is_finite()));
    }
}

#[test]
fn tones_stay_clean() {
    // Rates, the tone, and the worst rest against it in dB.
    for (from, to, frequency, rest) in [
        (44100, 48000, 1000.0, -120.0),
        (44100, 48000, 13000.0, -120.0),
        (44100, 48000, 20000.0, -120.0),
        (48000, 44100, 1000.0, -120.0),
        (48000, 44100, 20000.0, -120.0),
        (96000, 48000, 1000.0, -120.0),
        (96000, 48000, 20000.0, -120.0),
        (44101, 48000, 1000.0, -100.0),
        (44101, 48000, 20000.0, -100.0),
        (96001, 48000, 20000.0, -100.0),
    ] {
        let sound = tone(from, frequency, from as usize / 4);
        let (from, to) = (AudioFormat::new(from, 1), AudioFormat::new(to, 1));
        let out = convert(from, to, &sound, &[1024]);
        // Not the edges, where the sound starts and ends suddenly.
        let middle = &out[out.len() / 4..out.len() / 4 * 3];
        // Take away the sine and cosine that fit best.
        let step = 2.0 * PI * frequency / f64::from(to.sample_rate);
        let waves = |i: usize| (step * i as f64).sin_cos();
        let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, &y) in middle.iter().enumerate() {
            let ((s, c), y) = (waves(i), f64::from(y));
            (ss, cc, sc) = (ss + s * s, cc + c * c, sc + s * c);
            (ys, yc) = (ys + y * s, yc + y * c);
        }
        let d = ss * cc - sc * sc;
        let (a, b) = ((ys * cc - yc * sc) / d, (yc * ss - ys * sc) / d);
        let wrong = |(i, &y): (usize, &f32)| {
            let (s, c) = waves(i);
            (f64::from(y) - a * s - b * c).powi(2)
        };
        let wrong = middle.iter().enumerate().map(wrong).sum::<f64>() / middle.len() as f64;
        let level = 10.0 * ((a * a + b * b) * 4.0).log10();
        let wrong = 10.0 * (wrong * 8.0).log10();
        assert!(level.abs() < 0.01, "{from:?} {frequency}: {level} dB");
        assert!(wrong < rest, "{from:?} {frequency}: {wrong} dB");
    }
    // What the lower rate can't have is gone.
    let sound = tone(96000, 30000.0, 24000);
    let out = convert(
        AudioFormat::new(96000, 1),
        AudioFormat::new(48000, 1),
        &sound,
        &[1024],
    );
    let loudest = out[3000..9000].iter().fold(0.0f32, |a, x| a.max(x.abs()));
    assert!(loudest < 0.5e-5);
}

#[test]
fn packets_make_no_difference() {
    let random: Vec<usize> = noise(50)
        .iter()
        .map(|x| ((x + 0.5) * 3000.0) as usize)
        .collect();
    for (from, to) in [
        (format(44100, 0x3), format(48000, 0x3)),
        (format(44100, 0x3f), format(48000, 0x3)),
        (format(48000, 0x3), format(44100, 0x63f)),
        (format(44101, 0x3), format(48000, 0x3)),
        (format(48000, 0x3), format(44101, 0x3)),
        (format(48000, 0x3f), format(48000, 0x3)),
        (format(48000, 0x3), format(48000, 0x3)),
    ] {
        let sound = noise(5000 * usize::from(from.channels));
        let whole = convert(from, to, &sound, &[5000]);
        for packets in [&[1][..], &[40], &[960], &[1024], &random] {
            assert!(convert(from, to, &sound, packets) == whole);
        }
        assert!(whole.iter().any(|&x| x != 0.0));
    }
}

#[test]
fn as_many_samples_as_there_should_be() {
    for to in [44100, 48000] {
        for from in [
            8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000, 88200, 96000, 176_400, 192_000,
            44101, 1000,
        ] {
            for frames in [1, 1777] {
                let sound = noise(frames);
                let (from, to) = (AudioFormat::new(from, 1), AudioFormat::new(to, 1));
                let out = convert(from, to, &sound, &[1000]);
                let right =
                    (frames as u64 * u64::from(to.sample_rate)).div_ceil(from.sample_rate.into());
                assert_eq!(out.len() as u64, right, "{from:?}, {to:?}");
            }
        }
    }
}

#[test]
fn an_impulse_stays_at_its_time() {
    for (from, to) in [
        (8000, 48000),
        (44100, 48000),
        (48000, 44100),
        (192_000, 48000),
        (44101, 48000),
        (48000, 44101),
        (96001, 44100),
    ] {
        for place in [0, 3000] {
            let mut sound = vec![0.0; 6000];
            sound[place] = 1.0;
            let to = AudioFormat::new(to, 1);
            let out = convert(AudioFormat::new(from, 1), to, &sound, &[1024]);
            let loudest = (0..out.len())
                .max_by(|&a, &b| out[a].total_cmp(&out[b]))
                .unwrap();
            let right = place as f64 * f64::from(to.sample_rate) / f64::from(from);
            assert!((loudest as f64 - right).abs() <= 1.0, "{from}: {loudest}");
        }
    }
}

#[test]
fn like_new_after_an_end_or_a_reset() {
    for rate in [44100, 44101] {
        let (from, to) = (format(rate, 0x3f), format(48000, 0x3));
        let sound = noise(6 * 4000);
        let whole = convert(from, to, &sound, &[700]);
        let mut c = Converter::new(to).unwrap();
        for _ in 0..2 {
            // `feed` ends with `finish`.
            assert!(feed(&mut c, from, to, &sound, &[700]) == whole);
        }
        let mut out = vec![];
        assert_eq!(c.finish(&mut out).unwrap(), Converted::default());
        let input = Input::Interleaved(Block::F32(&sound));
        c.convert(from, input, &mut out).unwrap();
        c.reset();
        assert!(feed(&mut c, from, to, &sound, &[700]) == whole);
    }
}

#[test]
fn a_new_format_after_the_rest_of_the_old() {
    let to = format(48000, 0x3);
    let (old, new) = (format(44100, 0x3f), format(32000, 0x3));
    let (before, after) = (noise(6 * 1000), noise(2 * 1000));
    let mut c = Converter::new(to).unwrap();
    let (mut all, mut out) = (vec![], vec![]);
    c.convert(old, Input::Interleaved(Block::F32(&before)), &mut out)
        .unwrap();
    let given = out.len() / 2;
    all.extend_from_slice(&out);
    let converted = c
        .convert(new, Input::Interleaved(Block::F32(&after)), &mut out)
        .unwrap();
    assert_eq!(converted.frames, out.len() / 2);
    let early = 1000.0 / 44100.0 - given as f64 / 48000.0;
    assert!((converted.early.as_secs_f64() - early).abs() < 2e-9);
    all.extend_from_slice(&out);
    c.finish(&mut out).unwrap();
    all.extend_from_slice(&out);
    let mut right = convert(old, to, &before, &[1000]);
    right.extend(convert(new, to, &after, &[1000]));
    assert!(all == right);
}

#[test]
fn a_day_without_drift() {
    let day = 24 * 3600;
    let at =
        |seconds: u64, less: u64| behind((seconds * 44101, 44101), (seconds * 48000 - less, 48000));
    assert_eq!(at(day, 0), Duration::ZERO);
    assert_eq!(at(day, 480), Duration::from_millis(10));
    assert_eq!(at(1000 * day, 1), Duration::from_nanos(20833));
    // More out than in isn't early.
    assert_eq!(behind((1, 48000), (2, 48000)), Duration::ZERO);
}

#[test]
fn a_table_of_the_app() {
    let (from, to) = (format(48000, 0x7), format(48000, 0x3));
    let table = [1.0, 0.0, 0.5, 0.0, 1.0, -2.0];
    let sound = [0.25, 0.5, 1.0];
    let input = Input::Interleaved(Block::F32(&sound));
    let mut out = vec![];
    let mut c = Converter::new(to).unwrap();
    assert!(c.matrix().is_empty());
    c.set_matrix(from, &table).unwrap();
    c.convert(from, input, &mut out).unwrap();
    assert_eq!((c.matrix(), &out[..]), (&table[..], &[0.75, -1.5][..]));
    c.reset();
    // It is for this format only, and a new one counts from the next sample on.
    c.convert(format(48000, 0xb), input, &mut out).unwrap();
    assert_eq!(out, [0.25, 0.5]);
    c.convert(from, input, &mut out).unwrap();
    c.set_matrix(from, &[0.0, 1.0, 0.0, 1.0, 0.0, 0.0]).unwrap();
    c.convert(from, input, &mut out).unwrap();
    assert_eq!(out, [0.5, 0.25]);
    assert_eq!(c.set_matrix(from, &table[..5]), Err(Error::Mismatch));
    assert_eq!(c.set_matrix(from, &[f32::NAN; 6]), Err(Error::Mismatch));
    // One for another format counts from the first sound in that format on. Then the one before is gone.
    let swap = [0.0, 1.0, 1.0, 0.0];
    c.set_matrix(to, &swap).unwrap();
    c.convert(from, input, &mut out).unwrap();
    assert_eq!(out, [0.5, 0.25]);
    let two = Input::Interleaved(Block::F32(&sound[..2]));
    c.convert(to, two, &mut out).unwrap();
    assert_eq!((c.matrix(), &out[..]), (&swap[..], &[0.5, 0.25][..]));
    c.convert(from, input, &mut out).unwrap();
    assert_eq!(c.matrix()[0], (1.0 / (1.0 + f64::from(H))) as f32);
}

/// The rest of the old sound keeps its own factors when the app already has those of the next.
#[test]
fn a_table_for_the_next_sound() {
    let (old, new, to) = (format(44100, 0x3), format(48000, 0x7), format(48000, 0x3));
    let quiet = [0.25, 0.0, 0.0, 0.25];
    let sound = noise(2 * 3000);
    let mut c = Converter::new(to).unwrap();
    c.set_matrix(old, &quiet).unwrap();
    let right = feed(&mut c, old, to, &sound, &[1000]);
    let (mut all, mut out) = (vec![], vec![]);
    c.convert(old, Input::Interleaved(Block::F32(&sound)), &mut out)
        .unwrap();
    all.extend_from_slice(&out);
    c.set_matrix(new, &[0.0; 6]).unwrap();
    c.convert(new, Input::Interleaved(Block::F32(&[1.0; 3])), &mut out)
        .unwrap();
    all.extend_from_slice(&out);
    assert_eq!(all.split_off(right.len()), [0.0, 0.0]);
    assert!(all == right);
}

#[test]
fn what_cannot_be_converted() {
    let good = AudioFormat::new(48000, 2);
    for (rate, channels, layout) in [
        (0, 2, 3),
        (768_001, 2, 3),
        (48000, 0, 0),
        (48000, 9, 0),
        (48000, 2, 0x4_0001),
        // No place for the right side.
        (48000, 2, 0x9),
    ] {
        let to = AudioFormat {
            sample_rate: rate,
            channels,
            layout,
        };
        assert_eq!(Converter::new(to).err(), Some(Error::Unsupported));
    }
    let settings = Settings {
        bass: f32::NAN,
        ..EXACT
    };
    assert!(Converter::with_settings(good, settings).is_err());

    // An error changes nothing: the sound goes on as without it.
    let (from, sound) = (AudioFormat::new(44100, 2), noise(4000));
    let whole = convert(from, good, &sound, &[1000]);
    let mut c = Converter::new(good).unwrap();
    let (mut all, mut out) = (vec![], vec![]);
    let (one, two) = (Block::F32(&sound[..1]), Block::F32(&sound[..2]));
    for packet in sound.chunks(2000) {
        c.convert(from, Input::Interleaved(Block::F32(packet)), &mut out)
            .unwrap();
        all.extend_from_slice(&out);
        for (format, input, error) in [
            (from, Input::Interleaved(one), Error::Mismatch),
            (from, Input::Planar(&[two, one]), Error::Mismatch),
            (from, Input::Planar(&[one]), Error::Mismatch),
            (from, Input::Planar(&[]), Error::Mismatch),
            (
                AudioFormat::new(0, 2),
                Input::Interleaved(two),
                Error::Unsupported,
            ),
            (
                AudioFormat::new(100, 2),
                Input::Interleaved(two),
                Error::Unsupported,
            ),
        ] {
            assert_eq!(c.convert(format, input, &mut out), Err(error));
            assert!(out.is_empty());
        }
        // Nothing in, nothing out, even with another format.
        let nothing = Input::Interleaved(Block::S16(&[]));
        let converted = c.convert(AudioFormat::new(8000, 1), nothing, &mut out);
        assert_eq!(converted, Ok(Converted::default()));
    }
    c.finish(&mut out).unwrap();
    all.extend_from_slice(&out);
    assert!(all == whole);
}

#[test]
fn memory_is_used_again() {
    for (from, to) in [
        (format(44100, 0x3f), format(48000, 0x3)),
        (format(44101, 0x3), format(48000, 0x3)),
        (format(48000, 0x3f), format(48000, 0x3)),
        (format(48000, 0x3), format(48000, 0x3)),
    ] {
        let sound = noise(1000 * usize::from(from.channels));
        let mut c = Converter::new(to).unwrap();
        let mut out = vec![];
        let mut storage = None;
        for i in 0..100 {
            let input = Input::Interleaved(Block::F32(&sound));
            c.convert(from, input, &mut out).unwrap();
            if i == 3 {
                storage = Some((out.as_ptr(), out.capacity()));
            } else if i > 3 {
                assert_eq!(storage, Some((out.as_ptr(), out.capacity())));
            }
        }
    }
}
