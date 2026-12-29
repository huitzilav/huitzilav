// SPDX-License-Identifier: MPL-2.0
use super::*;

fn sound(rolling: bool) -> Script {
    let mut s = Script {
        short: 317,
        ..Default::default()
    };
    for name in [
        "fmp4-master.m3u8",
        "fmp4-video.m3u8",
        "fmp4-video.m4s",
        "fmp4-audio.m3u8",
        "fmp4-audio.m4s",
    ] {
        let mut data = std::fs::read(format!("../huitzil-hls/tests/sound/{name}")).unwrap();
        if rolling && name.ends_with(".m3u8") && !name.contains("master") {
            data = snapshot(&data, 0, if name.contains("audio") { 8 } else { 12 }, false);
        }
        s.files.insert(name.replace("fmp4-master", "index"), data);
    }
    s
}

#[test]
fn sound_parity() {
    let s = Session::new(sound(false), Config::new());
    assert_eq!(s.info().err(), Some(UNSUPPORTED));
    for rolling in [false, true] {
        let config = Config {
            flags: SEPARATE_AUDIO | if rolling { LIVE } else { 0 },
            list_wait_ms: 5,
            ..Config::new()
        };
        parity::compare_seeks(sound(rolling), config, &[3_000_000, 9_000_000, 1_000_000]);
    }
}

#[test]
fn overlapping_sound() {
    let mut script = sound(false);
    script.block = Some(("read", 2, 0));
    let s = Session::new(
        script,
        Config {
            flags: SEPARATE_AUDIO,
            queue_bytes: 1,
            ..Config::new()
        },
    );
    s.ctx.wait(|g| g.blocked);
    let media = s.ctx.lock().media.clone();
    assert!(media.contains(&(1, 0)) && media.contains(&(0, 0)));
    s.ctx.resume();
    let i = s.info().unwrap();
    {
        let mut g = s.ctx.lock();
        assert_eq!(g.media.iter().filter(|&&m| m == (1, 0)).count(), 1);
        g.media.clear();
        g.block = Some(("read", 3, 9));
    }
    std::thread::scope(|scope| {
        let seek = scope.spawn(|| s.seek(i.landed_us + 9_000_000, 0));
        s.ctx.wait(|g| g.blocked);
        let media = s.ctx.lock().media.clone();
        s.ctx.resume();
        seek.join().unwrap().unwrap();
        assert!(media.iter().any(|m| m.0 == 1), "{media:?}");
    });
}
