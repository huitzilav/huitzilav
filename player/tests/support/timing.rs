// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::time::Duration;
#[test]
fn device_blocks() {
    let mut clock = PictureClock::default();
    let start = Instant::now();
    for (ms, position, running, expected) in [
        (0, 0., true, 0.),
        (10, 0.010, true, 0.010),
        (14, 0.010, true, 0.014),
        (29, 0.010, true, 0.020),
        (30, 0.016, true, 0.020),
        (31, 0.016, false, 0.020),
        (100, 0.016, false, 0.020),
        (101, 0.016, true, 0.020),
        (105, 0.016, true, 0.020),
        (110, 0.026, true, 0.026),
        (112, 0.026, true, 0.028),
    ] {
        let time = clock.sample(
            start + Duration::from_millis(ms),
            position,
            position,
            running,
        );
        assert!(
            (time - expected).abs() < 1e-8,
            "at {ms}: {time} expected {expected}"
        );
    }
}

#[test]
fn first_block_after_seek() {
    let mut clock = PictureClock::default();
    let t = Instant::now();
    clock.sample(t, 3., 60., false);
    let position = clock.sample(t + Duration::from_secs(1), 3., 60., true);
    assert_eq!(position, 3.);
    assert_eq!(clock.sample(t + Duration::from_secs(2), 3., 60., true), 3.);
}

#[test]
fn late_without_replacement() {
    let session = Session {
        start: Instant::now(),
        state: Default::default(),
        changed: Default::default(),
        interrupt: huitzil_transport_http::Interrupter::new(),
    };
    let mut s = State::default();
    s.video.shown = true;
    s.video.interval = 0.04;
    for i in 0..6 {
        let t = f64::from(i) * 0.04;
        assert!(s.record(t, Instant::now(), &session, false, t + 0.1));
    }
    assert_eq!(s.report.video.dropped, 0);
}
