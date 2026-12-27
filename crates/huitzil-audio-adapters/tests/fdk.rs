// SPDX-License-Identifier: MPL-2.0
//! The kinds of AAC that only the Fraunhofer library plays, and those that both know.
#![forbid(unsafe_code)]
#![cfg(all(feature = "aac", feature = "fdk-aac"))]
use huitzil_audio::{Codecs, Error};
use huitzil_audio_adapters::{FdkAac, Ruaac};
use huitzil_core::CodecId;

#[path = "common/mod.rs"]
mod common;
use common::*;

fn codecs() -> Codecs {
    Codecs::empty().fall_back(FdkAac)
}
fn other() -> Codecs {
    Codecs::empty().fall_back(Ruaac)
}

/// ADA-D21, ADA-D22. The same channels in the same places at the same time, and nearly the same samples.
#[test]
fn agrees_with_the_other_library() {
    for (name, data, ..) in files! {
        "aac-1.mkv" 1 0 0, "aac-2.mp4" 2 0 0, "aac-2.ts" 2 0 0, "aac-3.mkv" 3 0 0, "aac-4.mp4" 4 0 0, "aac-5.mkv" 5 0 0,
        "aac-6.mp4" 6 0 0, "aac-6.ts" 6 0 0, "aac-7.mkv" 7 0 0, "aac-8.mkv" 8 0 0, "aac-8-side.mkv" 8 0 0,
        "he-2.mkv" 2 0 0, "he-2.mp4" 2 0 0, "he-2-unsaid.mp4" 2 0 0, "he-2.ts" 2 0 0, "he-6.mkv" 6 0 0,
        "he2-2.mkv" 2 0 0, "he2-2.ts" 2 0 0,
    } {
        let (track, packets) = read(data);
        let (format, ours) = decode_with(&codecs(), &track, &packets);
        let (expected, theirs) = decode_with(&other(), &track, &packets);
        assert_eq!(format, expected, "{name}");
        assert_eq!(ours.len(), theirs.len(), "{name}");
        let differences = ours.iter().zip(&theirs).map(|(a, b)| (a - b).abs());
        let worst = differences.fold(0.0, f32::max);
        assert!(worst < 0.01, "{name}: {worst}");
    }
}

/// LATM as European television sends it, and two kinds with low delay.
#[test]
fn what_the_other_cannot() {
    for (name, data, channels, layout, frames) in files! {
        "latm-2.ts" 2 0x3 20480,
        "latm-6.ts" 6 0x3f 20480,
        "ld-2.mkv" 2 0x3 19200,
        "eld-2.mkv" 2 0x3 19200,
    } {
        let (track, packets) = read(data);
        assert_eq!(other().open(&track).err(), Some(Error::Unsupported));
        let (format, samples) = decode_with(&codecs(), &track, &packets);
        let found = (format.sample_rate, format.channels, format.layout);
        assert_eq!(found, (48000, channels, layout), "{name}");
        assert_eq!(samples.len() / usize::from(channels), frames, "{name}");
        for channel in 0..channels.into() {
            for tone in 0..usize::from(channels) {
                let bass = channels == 6 && tone == 3;
                let hz = if bass { 60 } else { 300 + 170 * tone };
                let found = strength(&samples, format, channel, hz);
                let wanted = if channel == tone { 0.3 } else { 0.0 };
                assert!(
                    (found - wanted).abs() < 0.02,
                    "{name}: {tone} in {channel} is {found}"
                );
            }
        }
    }
}

/// ADA-D23.
#[test]
fn a_reset_starts_afresh() {
    for (name, data, ..) in files! {
        "aac-6.mp4" 6 0 0, "aac-2.ts" 2 0 0, "he-6.mkv" 6 0 0, "latm-2.ts" 2 0 0, "latm-6.ts" 6 0 0, "eld-2.mkv" 2 0 0,
    } {
        // The library keeps its random numbers for noise in LATM.
        let limit = if name.starts_with("latm") { 0.005 } else { 0.0 };
        let change = change_after_reset(&codecs(), data);
        assert!(change <= limit, "{name}: {change}");
    }
}

/// ADA-D20, ADA-D24.
#[test]
fn damaged_packets_do_no_harm() {
    for (name, data, ..) in files! {
        "aac-6.mp4" 6 0 0, "aac-2.ts" 2 0 0, "he-6.mkv" 6 0 0, "he2-2.ts" 2 0 0, "latm-6.ts" 6 0 0, "ld-2.mkv" 2 0 0,
        "eld-2.mkv" 2 0 0,
    } {
        assert!(damage(&codecs(), data) > 20, "{name}");
    }
}

#[test]
fn what_is_refused() {
    let (mut track, _) = read(include_bytes!("fixtures/aac-2.mp4"));
    for settings in [
        &[0x11][..],               // too short
        &[0x17, 0x80, 0, 0, 0x10], // a rate of 0
        &[0x16, 0x90],             // reserved rate
        &[0x19, 0x90],             // scalable
    ] {
        track.codec.extradata = settings.to_vec();
        let found = codecs().open(&track).err();
        assert_eq!(found, Some(Error::Unsupported), "{settings:02x?}");
    }
    track.codec.codec = CodecId::Mp3;
    assert_eq!(codecs().open(&track).err(), Some(Error::Unsupported));
}
