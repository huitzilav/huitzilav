// SPDX-License-Identifier: MPL-2.0
#![no_main]

//! Opus settings and packets.
//!
//! `sound` says what an input means. The good streams are those of the decoder's own tests.

use huitzil_core::{AudioParams, CodecConfig, CodecId, Rational, Track, TrackKind};
use huitzil_fuzz::sound::{self, Fixture};
use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

static FIXTURES: LazyLock<Vec<Fixture>> = LazyLock::new(|| {
    let mut file =
        &include_bytes!("../../crates/huitzil-audio/tests/fixtures/opus/streams.bin")[..];
    let mut fixtures = Vec::new();
    while !file.is_empty() {
        let settings = take(&mut file, 1)[0];
        let track = track(take(&mut file, settings.into()).to_vec());
        let count = take(&mut file, 1)[0];
        let mut packets = Vec::new();
        for _ in 0..count {
            let length = u16::from_le_bytes([take(&mut file, 1)[0], take(&mut file, 1)[0]]);
            if length != u16::MAX {
                packets.push(take(&mut file, length.into()).to_vec());
                // The samples that should come out.
                take(&mut file, 18);
            }
        }
        fixtures.push(Fixture { track, packets });
    }
    fixtures
});

fn take(from: &mut &'static [u8], n: usize) -> &'static [u8] {
    from.split_off(..n).expect("a good file")
}

fn track(extradata: Vec<u8>) -> Track {
    Track {
        id: 1,
        kind: TrackKind::Audio,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec: CodecId::Opus,
            extradata,
            audio: Some(AudioParams {
                sample_rate: 48000,
                channels: 2,
                bits_per_sample: None,
                profile: None,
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
    }
}

fuzz_target!(|data: &[u8]| {
    sound::run(&FIXTURES, 5760, data);
});
