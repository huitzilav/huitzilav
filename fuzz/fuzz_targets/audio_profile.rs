// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_container::{audio_profile, dts_profile, eac3_profile, truehd_profile};
use huitzil_core::CodecId;
use libfuzzer_sys::fuzz_target;

/// Codecs the first input byte chooses for `audio_profile`; the last has no classifier.
const CODECS: [CodecId; 5] = [
    CodecId::Dts,
    CodecId::TrueHd,
    CodecId::Eac3,
    CodecId::Ac3,
    CodecId::Mlp,
];

fuzz_target!(|data: &[u8]| {
    let dts = dts_profile(data);
    let truehd = truehd_profile(data);
    let eac3 = eac3_profile(data);
    // `audio_profile` dispatches to the per-codec classifiers and answers `None` for the rest.
    assert_eq!(audio_profile(CodecId::Dts, data), dts);
    assert_eq!(audio_profile(CodecId::TrueHd, data), truehd);
    assert_eq!(audio_profile(CodecId::Eac3, data), eac3);

    if let Some((&selector, frame)) = data.split_first() {
        let codec = CODECS[usize::from(selector) % CODECS.len()];
        let profile = audio_profile(codec, frame);
        if matches!(codec, CodecId::Ac3 | CodecId::Mlp) {
            assert_eq!(profile, None);
        }
    }
});
