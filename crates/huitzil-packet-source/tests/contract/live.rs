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

fn paused() -> Config {
    Config {
        queue_bytes: 1,
        ..live()
    }
}
fn until_window(s: &Session, done: impl Fn(&Window) -> bool) -> Window {
    let start = std::time::Instant::now();
    loop {
        let w = s.window().unwrap();
        if done(&w) {
            return w;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(4));
        std::thread::yield_now();
    }
}

#[test]
fn paused_refresh() {
    let mut script = Script::film("fmp4");
    script.slide(5, false);
    script.block = Some(("reload", 1, 0));
    let before = std::time::Instant::now();
    let s = Session::new(script, paused());
    let i = s.info().unwrap();
    s.ctx.wait(|g| g.blocked);
    let bytes = s.state().queued_bytes;
    assert!(bytes > 0);
    s.ctx.lock().fail = Some((1, 0, -55));
    s.ctx.resume();
    s.ctx.wait(|g| g.reloads >= 4);
    assert_eq!(s.state().net_error, 0);
    assert_eq!(s.state().status, OK);
    assert_eq!(s.state().queued_bytes, bytes);
    let base = i.landed_us - i.list_position_us;
    assert_eq!(s.window().unwrap().oldest_us, base);
    {
        let mut g = s.ctx.lock();
        g.fail = None;
        g.lists.clear();
        g.slide(7, true);
    }
    let w = until_window(&s, |w| w.flags == ENDED);
    assert_eq!(w.oldest_us, base + 2_000_000);
    let n = s.ctx.lock().reloads;
    s.ctx.no_reload(n);
    for (index, t) in s.ctx.lock().asked.iter().enumerate() {
        assert!(t.duration_since(before) >= crate::waiting::TIMING.maximum * index as u32);
    }
    let mut script = Script::film("fmp4");
    script
        .lists
        .push_back(snapshot(&script.files["index.m3u8"], 0, 7, true));
    let reference = Session::new(
        script,
        Config {
            start_us: 2_000_000,
            ..Config::new()
        },
    );
    reference.info().unwrap();
    let (got, end) = s.drain();
    assert_eq!(end, END);
    assert!(got == reference.drain().0);
    let mut script = Script::vod("fmp4");
    let list = script.growing(3);
    script.lists.push_back(list);
    let s = Session::new(
        script,
        Config {
            queue_bytes: 1,
            ..Config::new()
        },
    );
    s.info().unwrap();
    s.ctx.no_reload(1);
}

#[test]
fn behind_and_recover() {
    for go_live in [false, true] {
        let mut script = Script::film("fmp4");
        script.slide(5, false);
        script.slide(18, false);
        let s = Session::new(script, live());
        let i = s.info().unwrap();
        let base = i.landed_us - i.list_position_us;
        final_queue(&s, BEHIND_WINDOW);
        {
            let mut g = s.ctx.lock();
            g.lists.clear();
            g.slide(20, false);
        }
        let w = until_window(&s, |w| w.oldest_us == base + 15_000_000);
        assert_eq!(s.state().status, BEHIND_WINDOW);
        if !go_live {
            let mut g = s.ctx.lock();
            g.lists.clear();
            g.slide(35, false);
        }
        let target = if go_live { w.live_us } else { w.oldest_us };
        let landed = s.seek(target, 0).unwrap();
        assert_eq!(landed, base + if go_live { 17_000_000 } else { 30_000_000 });
        assert!(!sample(s.read().unwrap()).5.is_empty());
    }
}

#[test]
fn paused_restart() {
    let mut script = Script::film("fmp4");
    script.slide(10, false);
    script.slide(5, false);
    let s = Session::new(script, paused());
    s.info().unwrap();
    final_queue(&s, NOT_CONTINUATION);
}

#[test]
fn refresh_race_200() {
    for n in 0..=200 {
        let mut script = Script::film("fmp4");
        script.slide(5, false);
        script.block = Some(("reload", 1, 0));
        let s = Session::new(script, paused());
        s.info().unwrap();
        s.ctx.wait(|g| g.blocked);
        let w = s.window().unwrap();
        // Last release alone must unblock the callback.
        if n == 0 {
            continue;
        }
        std::thread::scope(|scope| {
            let gate = std::sync::Arc::new(std::sync::Barrier::new(3));
            let wait = gate.clone();
            let session = &s;
            let seek = scope.spawn(move || {
                wait.wait();
                session.seek(w.oldest_us, 0)
            });
            let wait = gate.clone();
            let lookup = scope.spawn(move || {
                wait.wait();
                session.window().err()
            });
            gate.wait();
            if n % 2 == 0 {
                s.cancel();
            }
            let answer = seek.join().unwrap();
            if n % 2 != 0 {
                assert_eq!(answer, Ok(w.oldest_us));
            } else {
                assert!(answer.is_ok() || answer == Err(CANCELLED));
            }
            assert!(matches!(lookup.join().unwrap(), None | Some(CANCELLED)));
        });
    }
}

// The last segment starts earlier than EXTINF predicts. Without LIVE, the
// original wait policy counts the listed durations, even after reading it.
#[test]
fn listed_and_observed_end() {
    for (flags, expected) in [(0, STALLED), (LIVE, NOT_LISTED)] {
        let mut script = Script::vod("fmp4");
        let list =
            String::from_utf8(script.growing(3))
                .unwrap()
                .replacen("EXTINF:2.", "EXTINF:3.", 1);
        script.lists.push_back(list.into_bytes());
        let s = Session::new(
            script,
            Config {
                flags,
                list_wait_ms: 5,
                ..Config::new()
            },
        );
        s.info().unwrap();
        assert_eq!(s.drain().1, STALLED);
        let w = s.window().unwrap();
        assert!(w.newest_us - w.oldest_us < 7_000_000);
        assert_eq!(s.seek(w.newest_us, 0), Err(expected));
    }
}

#[test]
fn tagged_join_and_wait() {
    let mut script = Script::film("fmp4");
    script.slide(5, false);
    let list = String::from_utf8(script.lists.pop_front().unwrap())
        .unwrap()
        .replace("#EXTM3U", "#EXTM3U\n#EXT-X-START:TIME-OFFSET=-2");
    script.lists.push_back(list.into_bytes());
    script.slide(6, false);
    let s = Session::new(script, live());
    let i = s.info().unwrap();
    assert_eq!(i.list_position_us, 3_000_000);
    // A reload on reaching the end has advanced the window while read waits.
    s.ctx.wait(|g| g.reloads >= 3);
    let w = s.window().unwrap();
    assert_eq!(w.oldest_us, i.landed_us - 2_000_000);
    assert_eq!(w.newest_us, i.landed_us + 3_000_000);
}
