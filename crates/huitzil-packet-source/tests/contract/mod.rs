// SPDX-License-Identifier: MPL-2.0
mod parity;
#[path = "../support/mod.rs"]
mod support;
use crate::types::*;
use support::*;
#[test]
fn basic() {
    let kind = "fmp4";
    let s = Session::new(Script::vod(kind), Config::new());
    let i = s.info().unwrap();
    assert_eq!(i.track_count, 2);
    assert_eq!(i.duration_us, 6_000_000);
    assert_eq!(s.info().unwrap().landed_us, i.landed_us);
    let steps = [i.open_playlist_ms, i.open_init_ms, i.open_first_byte_ms];
    assert!(
        steps.iter().all(|&ms| ms <= i.open_first_packet_ms),
        "{steps:?}"
    );
    assert_ne!(i.open_first_packet_ms, u32::MAX);
    assert_eq!(s.track(0).kind, 1);
    let (packets, end) = s.drain();
    assert_eq!(end, END);
    assert!(packets.len() > 100);
    assert_eq!(s.state().status, END);
    assert!(s.seek(i.landed_us, 0).is_ok());
    s.cancel();
    assert_eq!(s.read().err(), Some(CANCELLED))
}

/// PKS-D31. A log can say that a packet was cut.
#[test]
fn repairs_are_counted() {
    let mut script = Script::vod("fmp4");
    let segment = script.files.get_mut("seg0.m4s").unwrap();
    // The first picture is the encoder's settings and the image, each behind its length.
    let first = segment.windows(4).position(|w| w == b"mdat").unwrap() + 4;
    let length = u32::from_be_bytes(segment[first..first + 4].try_into().unwrap());
    let second = first + 4 + length as usize;
    let length = u32::from_be_bytes(segment[second..second + 4].try_into().unwrap());
    // The image ends early, and what follows has no sensible length.
    segment[second..second + 4].copy_from_slice(&(length - 24).to_be_bytes());
    let rest = second + 4 + length as usize - 24;
    segment[rest..rest + 4].copy_from_slice(&[0, 0xff, 0xff, 0xff]);
    let s = Session::new(script, Config::new());
    s.info().unwrap();
    assert_eq!(s.drain().1, END);
    assert_eq!(
        (s.state().packets_sanitized, s.state().pts_repaired),
        (1, 0)
    );
}

mod lists;
mod races;

#[test]
fn prepared_and_redirected() {
    let mut script = Script::vod("fmp4");
    script.block = Some(("read", 2, 0));
    let s = Session::new(script, Config::new());
    s.ctx.wait(|g| g.blocked);
    {
        let g = s.ctx.lock();
        assert_eq!(g.opened - g.closed, 2);
        assert_eq!(&g.requests[1..], ["redirect/init.mp4", "redirect/seg0.m4s"]);
    }
    s.ctx.resume();
    s.info().unwrap();
    assert_eq!(s.drain().1, END);
    assert_eq!(s.ctx.lock().requests.len(), 5)
}

#[test]
fn interrupted_preparation() {
    let mut script = Script::vod("fmp4");
    script.fail_open = Some((3, 0, -1));
    let s = Session::new(script, Config::new());
    s.info().unwrap();
    assert_eq!(s.drain().1, END);
    assert_eq!(s.state().net_error, 0);
    assert!(s.ctx.lock().fail_open.is_none())
}
mod live;
#[cfg(feature = "http")]
mod network;
mod sound;
