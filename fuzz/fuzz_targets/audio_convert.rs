// SPDX-License-Identifier: MPL-2.0
#![no_main]

//! Changes of speakers and rate.
//!
//! The target format comes first (seven bytes, see `format`), then a byte for the settings, then up to 8 steps.

use huitzil_audio_convert::{AudioFormat, Block, Converter, Input, Settings};
use libfuzzer_sys::fuzz_target;

const RATES: [u32; 15] = [
    8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000, 88200, 96000, 176_400, 192_000, 44101,
    47999, 768_000,
];

fn take<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
    let (bytes, rest) = input.split_first_chunk()?;
    *input = rest;
    Some(*bytes)
}
/// The rate, or the number of a usual one, then the channels, then the speakers.
fn format(input: &mut &[u8]) -> Option<AudioFormat> {
    let [a, b, c, channels, x, y, z] = take(input)?;
    let rate = RATES.get(usize::from(a)).copied();
    let rate = rate.unwrap_or(u32::from_le_bytes([a, b, c, 0]));
    let mut format = AudioFormat::new(rate, u16::from(channels % 10));
    let layout = u32::from_le_bytes([x, y, z, 0]);
    if format.channels != 1 && layout.count_ones() == u32::from(format.channels) {
        format.layout = layout;
    }
    Some(format)
}

fuzz_target!(|input: &[u8]| {
    let mut input = input;
    run(&mut input);
});

fn run(input: &mut &[u8]) -> Option<()> {
    let to = format(input)?;
    let [settings] = take(input)?;
    let settings = Settings {
        bass: f32::from(settings >> 1) / 64.0,
        may_exceed: settings & 1 != 0,
    };
    let mut converter = Converter::with_settings(to, settings).ok()?;
    let channels = usize::from(to.channels);
    let mut from = AudioFormat::new(48000, 2);
    let mut out = vec![];
    // What went in of the present sound, what should have come out of those before, and what did.
    let (mut now, mut taken, mut right, mut given) = (from, 0u64, 0u64, 0u64);
    let whole = |format: AudioFormat, taken: u64| {
        (taken * u64::from(to.sample_rate)).div_ceil(format.sample_rate.into())
    };
    for _ in 0..8 {
        let [step] = take(input)?;
        match step & 7 {
            0 => from = format(input)?,
            1 => {
                converter.reset();
                (taken, right, given) = (0, 0, 0);
            }
            2 => {
                let converted = converter.finish(&mut out).expect("enough memory");
                given += converted.frames as u64;
                assert_eq!(given, right + whole(now, taken));
                (taken, right, given) = (0, 0, 0);
            }
            3 => {
                let count = usize::from(from.channels) * channels;
                let factors: Vec<f32> = (0..count)
                    .map(|i| f32::from(input.get(i).map_or(0, |&b| b as i8)) / 64.0)
                    .collect();
                let _ = converter.set_matrix(from, &factors);
            }
            _ => {
                let [frames] = take(input)?;
                let count = usize::from(frames) * usize::from(from.channels);
                // One sample too many now and then. With one channel that is a frame.
                let count = count + usize::from(step >> 3 == 31 && from.channels != 1);
                let bytes = |i: usize| input.get(i % input.len().max(1)).copied().unwrap_or(0);
                let words = |i: usize| u32::from_le_bytes([0, 1, 2, 3].map(|n| bytes(4 * i + n)));
                let eights: Vec<u8> = (0..count).map(bytes).collect();
                let sixteens: Vec<i16> = (0..count).map(|i| words(i) as i16).collect();
                let integers: Vec<i32> = (0..count).map(|i| words(i) as i32).collect();
                let floats: Vec<f32> = (0..count).map(|i| f32::from_bits(words(i))).collect();
                let doubles: Vec<f64> = (0..count)
                    .map(|i| f64::from_bits(u64::from(words(i)) << 32))
                    .collect();
                let block = match (step >> 3) % 5 {
                    0 => Block::U8(&eights),
                    1 => Block::S16(&sixteens),
                    2 => Block::S32(&integers),
                    3 => Block::F32(&floats),
                    _ => Block::F64(&doubles),
                };
                let planes = vec![
                    Block::F32(&floats[..usize::from(frames).min(count)]);
                    from.channels.into()
                ];
                let sound = match step & 7 {
                    4 if from.channels > 0 => Input::Planar(&planes),
                    _ => Input::Interleaved(block),
                };
                match converter.convert(from, sound, &mut out) {
                    Ok(converted) => {
                        assert_eq!(out.len(), converted.frames * channels);
                        if frames > 0 {
                            if from != now {
                                right += whole(now, taken);
                                (now, taken) = (from, 0);
                            }
                            taken += u64::from(frames);
                            given += converted.frames as u64;
                        }
                    }
                    Err(_) => assert!(out.is_empty()),
                }
            }
        }
        assert!(out.iter().all(|x| x.is_finite()));
    }
    Some(())
}
