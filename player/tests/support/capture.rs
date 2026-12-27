// SPDX-License-Identifier: MPL-2.0
use crate::{Options, controls, play};

#[test]
fn first_sample_after_seek() {
    // The repository's 16-bit tone is also the reference for the exact frame.
    let data = include_bytes!("../../../test-media/open/pcm.wav");
    let offset = data.windows(4).position(|b| b == b"data").unwrap() + 8;
    let channels = u16::from_le_bytes(data[22..24].try_into().unwrap()) as usize;
    let rate = u32::from_le_bytes(data[24..28].try_into().unwrap());
    let frame = (0.12345 * f64::from(rate)).ceil() as usize;
    let sample = offset + frame * channels * 2;
    let expected = i16::from_le_bytes(data[sample..sample + 2].try_into().unwrap());
    let report = play(&Options {
        input: "../test-media/open/pcm.wav".into(),
        script: Some(controls::parse("go 0.12345; wait 0.05").unwrap()),
        hidden: true,
        ..Options::default()
    })
    .unwrap();
    assert_eq!(report.skips.len(), 1);
    assert_eq!(
        (report.submitted.unwrap() * 32768.).round() as i16,
        expected
    );
}
