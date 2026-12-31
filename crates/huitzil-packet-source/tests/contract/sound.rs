// SPDX-License-Identifier: MPL-2.0
use super::*;

pub fn sound(rolling: bool) -> Script {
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

/// PKS-D24 with separate sound: both lists begin at their first segment, each asked for once.
#[test]
fn growing_sound_opens_at_the_start_once() {
    let config = Config {
        flags: SEPARATE_AUDIO,
        list_wait_ms: 5,
        ..Config::new()
    };
    let s = Session::new(sound(true), config);
    s.info().unwrap();
    let growing = s.drain().0;
    let whole = Session::new(sound(false), config);
    whole.info().unwrap();
    let whole = whole.drain().0;
    for track in 0..2 {
        let of = |v: &[Sample]| {
            v.iter()
                .filter(|p| p.0 == track)
                .cloned()
                .collect::<Vec<_>>()
        };
        let (growing, whole) = (of(&growing), of(&whole));
        assert!(growing.len() > 40, "{track}: {}", growing.len());
        assert!(growing == whole[..growing.len()], "{track}");
    }
    let mut media = s.ctx.lock().media.clone();
    let asked = media.len();
    media.sort_unstable();
    media.dedup();
    assert_eq!(media.len(), asked);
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

#[test]
fn sound_preparation_lifetime() {
    let config = Config {
        flags: SEPARATE_AUDIO,
        ..Config::new()
    };
    let mut script = sound(false);
    // A picture failure leaves an unused sound request for the worker to close.
    script.fail_open = Some((2, 0, -35));
    let s = Session::new(script, config);
    assert_eq!(s.info().err(), Some(NETWORK));
    s.ctx.wait(|g| g.released == 1);
    assert_eq!(s.ctx.lock().media, [(1, 0)]);

    let mut script = sound(false);
    script.block = Some(("read", 3, 1));
    let s = Session::new(script, config);
    s.ctx.wait(|g| g.blocked);
    // Reading segment one must not have started the one after it.
    let media = s.ctx.lock().media.clone();
    assert!(
        media.iter().all(|&(_, sequence)| sequence <= 1),
        "{media:?}"
    );
    s.ctx.resume();
    s.info().unwrap();
    assert_eq!(s.drain().1, END);
    let media = s.ctx.lock().media.clone();
    for (list, count) in [(0, 40), (1, 27)] {
        let got: Vec<_> = media
            .iter()
            .filter_map(|&(id, n)| (id == list).then_some(n))
            .collect();
        assert_eq!(got, (0..count).collect::<Vec<_>>());
    }
}
