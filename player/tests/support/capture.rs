// SPDX-License-Identifier: MPL-2.0
use crate::{Options, controls, play};
pub(crate) static SDL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn first_sample_after_seek() {
    let _guard = SDL.lock().unwrap();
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

#[test]
fn change_rate_and_channels() {
    let _guard = SDL.lock().unwrap();
    use crate::{Session, output::Output, report::Report};
    use huitzil_audio::AudioFormat;
    use huitzil_transport_http::Interrupter;
    use std::time::{Duration, Instant};
    let session = Session {
        start: Instant::now(),
        state: Default::default(),
        changed: Default::default(),
        interrupt: Interrupter::new(),
    };
    let mut report = Report::default();
    let mut output = Output::default();
    sdl3::hint::set_with_priority("SDL_AUDIO_DRIVER", "dummy", &sdl3::hint::Hint::Override);
    let audio = sdl3::init().unwrap().audio().unwrap();
    for (rate, channels) in [(44100, 1), (48000, 2)] {
        let format = AudioFormat::new(rate, channels);
        output.configure(Some(&audio), format).unwrap();
        let start = report.position;
        output
            .put(
                &session,
                &mut report,
                start,
                &vec![0.; (rate / 20) as usize * channels as usize],
            )
            .unwrap();
        output.flush().unwrap();
        while output.update(&mut report).unwrap() > 0. {
            assert!(session.start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!((report.position - 0.1).abs() < 1e-6);
    assert_eq!((report.rate, report.channels), (48000, 2));
}
