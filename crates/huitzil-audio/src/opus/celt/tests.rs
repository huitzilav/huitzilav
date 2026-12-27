// SPDX-License-Identifier: MPL-2.0
//! Frames from the encoder of libopus 1.6.1 with what its decoder makes of them.
use super::{Celt, LONGEST};
use crate::opus::range::RangeDecoder;
use std::ops::Range;

/// The samples may differ by this much from those of libopus, full scale is 1.
const ROUNDING: f32 = 2e-6;

struct Frame<'a> {
    size: usize,
    coded_channels: usize,
    add: bool,
    lost: bool,
    bands: Range<usize>,
    data: &'a [u8],
    /// The range decoder at the end of the frame.
    range: u32,
    tell: u16,
    /// Four samples each for one and for two output channels.
    samples: [[f32; 4]; 2],
}

/// All frame sizes, bandwidths, mono, stereo, hybrid bands, clicks and lost frames.
fn frames() -> Vec<Frame<'static>> {
    fn take<const N: usize>(from: &mut &[u8]) -> [u8; N] {
        let (first, rest) = from.split_first_chunk().unwrap();
        *from = rest;
        *first
    }
    let mut file: &[u8] = include_bytes!("../../../tests/fixtures/opus/celt.bin");
    let mut frames = Vec::new();
    while !file.is_empty() {
        let [flags, start, end] = take(&mut file);
        let len = u16::from_le_bytes(take(&mut file));
        let (data, rest) = file.split_at(len.into());
        file = rest;
        frames.push(Frame {
            size: 120 << (flags & 3),
            coded_channels: 1 + usize::from(flags >> 2 & 1),
            add: flags & 8 != 0,
            lost: flags & 16 != 0,
            bands: start.into()..end.into(),
            data,
            range: u32::from_le_bytes(take(&mut file)),
            tell: u16::from_le_bytes(take(&mut file)),
            samples: [(); 2].map(|_| [(); 4].map(|_| f32::from_le_bytes(take(&mut file)))),
        });
    }
    frames
}

fn play(celt: &mut Celt, channels: usize, frames: &[Frame]) {
    for (i, f) in frames.iter().enumerate() {
        let mut range = RangeDecoder::new(f.data);
        let mut out = vec![0.25; f.size * channels];
        let coded = (!f.lost).then_some(&mut range);
        let bands = f.bands.clone();
        let result = celt.decode(coded, bands, f.coded_channels, f.size, f.add, &mut out);
        assert_eq!(result, Some(()), "frame {i}");
        if !f.lost {
            assert_eq!((range.range(), range.tell()), (f.range, f.tell.into()));
        }
        for (k, expected) in f.samples[channels - 1].iter().enumerate() {
            let at = (k * out.len() / 4 + 37 * i) % out.len();
            let difference = (out[at] - expected).abs();
            assert!(difference <= ROUNDING, "frame {i}, sample {at}");
        }
    }
}

#[test]
fn sounds_like_libopus() {
    let frames = frames();
    assert_eq!(frames.len(), 70);
    for channels in [1, 2] {
        let mut celt = Celt::new(channels);
        play(&mut celt, channels, &frames);
        celt.reset();
        play(&mut celt, channels, &frames);
    }
}

#[test]
fn survives_damage() {
    let frames = frames();
    let mut state = 1u32;
    let mut next = |n: usize| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (state >> 16) as usize % n
    };
    let mut decoders = [Celt::new(1), Celt::new(2)];
    let mut out = [0.; 2 * LONGEST];
    for i in 0..600 {
        let f = &frames[next(frames.len())];
        let mut data = f.data.to_vec();
        for _ in 0..next(6) {
            if !data.is_empty() {
                let at = next(data.len());
                data[at] = next(256) as u8;
            }
        }
        data.truncate(if next(4) == 0 { next(200) } else { 1275 });
        let bands = [0..13, 0..17, 0..19, 0..21, 17..19, 17..21][next(6)].clone();
        let mut range = RangeDecoder::new(&data);
        let coded = (next(10) != 0).then_some(&mut range);
        let size = 120 << next(4);
        let _ = decoders[i / 30 % 2].decode(coded, bands, 1 + next(2), size, false, &mut out);
    }
}

#[test]
fn rejects_wrong_settings() {
    let mut celt = Celt::new(2);
    let mut out = [0.; 2 * LONGEST];
    let mut decode = |data: &[u8], bands, channels, size, len: usize| {
        let mut range = RangeDecoder::new(data);
        celt.decode(
            Some(&mut range),
            bands,
            channels,
            size,
            false,
            &mut out[..len],
        )
    };
    assert_eq!(decode(&[1; 50], 0..21, 2, 960, 1920), Some(()));
    assert_eq!(decode(&[1; 50], 0..21, 2, 100, 1920), None);
    assert_eq!(decode(&[1; 50], 0..21, 2, 960, 1919), None);
    assert_eq!(decode(&[1; 50], 0..22, 2, 960, 1920), None);
    assert_eq!(decode(&[1; 50], 0..21, 3, 960, 1920), None);
    assert_eq!(decode(&[1; 1276], 0..21, 2, 960, 1920), None);
}
