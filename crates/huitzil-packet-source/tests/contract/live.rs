// SPDX-License-Identifier: MPL-2.0
use super::*;

#[test]
fn window_lifetime() {
    let mut script = Script::vod("fmp4");
    script.block = Some(("read", 1, 0));
    let s = Session::new(script, Config::new());
    s.ctx.wait(|g| g.blocked);
    assert_eq!(s.window().err(), Some(ARG));
    s.ctx.resume();
    let i = s.info().unwrap();
    let w = s.window().unwrap();
    assert_eq!(w.flags, ENDED);
    assert_eq!(w.newest_us - w.oldest_us, i.duration_us);
    s.cancel();
    assert_eq!(s.window().err(), Some(CANCELLED));
}

fn live() -> Config {
    Config {
        flags: LIVE,
        ..Config::new()
    }
}

#[test]
fn sliding_film() {
    for format in ["fmp4", "mpegts"] {
        let mut script = Script::film(format);
        for n in 5..40 {
            script.slide(n, false);
            script.slide(n, false);
        }
        script.slide(40, true);
        let s = Session::new(
            script,
            Config {
                list_wait_ms: 100,
                ..live()
            },
        );
        let i = s.info().unwrap();
        assert_eq!(i.list_position_us, 2_000_000);
        let reference = Session::new(
            Script::film(format),
            Config {
                start_us: 2_000_000,
                ..Config::new()
            },
        );
        assert_eq!(reference.info().unwrap().landed_us, i.landed_us);
        let (got, end) = s.drain();
        assert_eq!(end, END);
        let (want, end) = reference.drain();
        assert_eq!(end, END);
        assert_eq!(got.len(), want.len());
        assert!(got == want, "{format}");
        let w = s.window().unwrap();
        assert_eq!(w.flags, ENDED);
        assert_eq!(w.newest_us - i.landed_us, 38_000_000);
    }
}

#[test]
fn join_and_seek() {
    for (start_us, offset) in [(0, 2_000_000), (1_500_000, 1_500_000)] {
        let mut script = Script::film("fmp4");
        script.slide(5, false);
        let s = Session::new(
            script,
            Config {
                start_us,
                queue_bytes: 1,
                ..live()
            },
        );
        let i = s.info().unwrap();
        assert_eq!(i.list_position_us, offset);
        let w = s.window().unwrap();
        assert_eq!(w.flags, ROLLING);
        assert_eq!(w.live_us - w.oldest_us, 2_000_000);
        {
            let mut g = s.ctx.lock();
            g.lists.clear();
            g.slide(9, false);
        }
        let bytes = s.state().queued_bytes;
        assert_eq!(s.seek(w.newest_us + 5_000_000, 0), Err(NOT_LISTED));
        assert_eq!(s.state().queued_bytes, bytes);
        assert_eq!(s.window().unwrap().oldest_us, w.oldest_us + 4_000_000);
        assert_eq!(s.seek(w.oldest_us, 0), Ok(w.oldest_us + 4_000_000));
    }
}

fn final_queue(s: &Session, code: i32) {
    let start = std::time::Instant::now();
    while s.state().status == OK {
        assert!(start.elapsed() < std::time::Duration::from_secs(4));
        std::thread::yield_now();
    }
    assert_eq!(s.state().status, code);
    assert!(s.state().queued_bytes > 0);
    let (packets, end) = s.drain();
    assert!(!packets.is_empty());
    assert_eq!(end, code);
}

#[test]
fn restart_and_track_change() {
    for (flags, code) in [(LIVE, NOT_CONTINUATION), (0, UNSUPPORTED)] {
        let mut script = Script::film("fmp4");
        script.slide(10, false);
        if flags == 0 {
            script.slide(10, false);
        }
        script.slide(5, false);
        let s = Session::new(
            script,
            Config {
                flags,
                ..Config::new()
            },
        );
        s.info().unwrap();
        final_queue(&s, code);
        let mut script = Script::vod("ts");
        script.files.insert(
            "seg2.ts".into(),
            std::fs::read("../huitzil-container/tests/fixtures/ts/ts_hevc_ac3.ts").unwrap(),
        );
        let list = String::from_utf8(script.files["index.m3u8"].clone())
            .unwrap()
            .replace(
                "#EXTINF:2.000000,\nseg2.ts",
                "#EXT-X-DISCONTINUITY\n#EXTINF:2.000000,\nseg2.ts",
            );
        script.lists.push_back(list.into_bytes());
        let s = Session::new(
            script,
            Config {
                flags,
                ..Config::new()
            },
        );
        s.info().unwrap();
        final_queue(&s, code);
    }
}
