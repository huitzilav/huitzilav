// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::time::{Duration, Instant};

#[test]
fn separated_tracks() {
    let o = Options {
        input: "tests/fixtures/late-sound.mkv".into(),
        ..Default::default()
    };
    let session = Session {
        start: Instant::now(),
        state: Default::default(),
        changed: Default::default(),
        interrupt: huitzil_transport_http::Interrupter::new(),
    };
    let mut input = input::open(&o, session.interrupt.clone()).unwrap();
    let mut expected = [vec![], vec![]];
    while let Some(p) = input.packet().unwrap() {
        expected[(p.track_id - 1) as usize].push(p);
    }
    let mut got = [vec![], vec![]];
    const LIMIT: usize = 2048;
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| read(&session, &o, LIMIT));
        loop {
            let mut s = session.state.lock().unwrap();
            // Hold all pictures until sound arrives. The first nine packets
            // are video and cannot all fit at this limit.
            if let Some(p) = s.queue.pop() {
                got[1].push(p)
            }
            if !got[1].is_empty()
                && let Some(p) = s.video.queue.pop()
            {
                got[0].push(p)
            }
            session.changed.notify_all();
            if s.eof
                && s.video.eof
                && s.queue.packets.is_empty()
                && s.video.queue.packets.is_empty()
            {
                break;
            }
            if session.start.elapsed() > Duration::from_secs(5) || reader.is_finished() {
                break;
            }
            drop(
                session
                    .changed
                    .wait_timeout(s, Duration::from_millis(2))
                    .unwrap(),
            );
        }
        session.finish(Ok(()));
        reader.join().unwrap().unwrap();
    });
    assert!(session.state.lock().unwrap().report.queue_bytes <= LIMIT);
    for (a, b) in got.iter().zip(expected) {
        assert_eq!(a.len(), b.len());
        for (p, q) in a.iter().zip(b) {
            assert_eq!(*p, q)
        }
    }
}

#[test]
fn playback_under_pressure() {
    if cros_codecs::libva::Display::open().is_none() {
        eprintln!("Skipping picture test because VA-API is unavailable");
        return;
    }
    let _guard = crate::capture::SDL.lock().unwrap();
    let result = crate::play(&Options {
        input: "tests/fixtures/late-sound.mkv".into(),
        queue_limit: Some(2048),
        hidden: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        result.video.offsets.len() + result.video.dropped as usize,
        15
    );
    assert!((result.played - 1.4).abs() < 0.01);
}
