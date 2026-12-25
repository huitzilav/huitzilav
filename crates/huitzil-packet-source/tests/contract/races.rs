// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::{
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};

fn bounded(f: impl FnOnce()) {
    let t = Instant::now();
    f();
    assert!(t.elapsed() < Duration::from_millis(50))
}
fn one() -> Config {
    Config {
        queue_bytes: 1,
        ..Config::new()
    }
}
#[test]
fn blocked_callbacks() {
    for event in [
        ("open", 1, 0),
        ("read", 1, 0),
        ("uri", 1, 0),
        ("close", 1, 0),
        ("open", 2, 0),
        ("read", 2, 0),
        ("open", 3, 0),
        ("read", 3, 0),
    ] {
        let mut script = Script::vod("fmp4");
        script.block = Some(event);
        let s = Session::new(script, Config::new());
        s.ctx.wait(|g| g.blocked);
        assert_eq!(s.read().err(), Some(ARG));
        assert_eq!(s.seek(0, 0), Err(ARG));
        bounded(|| {
            s.cancel();
            assert_eq!(s.info().err(), Some(CANCELLED))
        });
    }
}
#[test]
fn packet_lifetime_and_limit() {
    let s = Session::new(Script::vod("fmp4"), one());
    s.info().unwrap();
    let bytes = s.state().queued_bytes;
    let p = s.read().unwrap();
    assert_eq!(bytes, p.size + 128);
    // SAFETY: retain balances release. The original reference remains live.
    unsafe {
        (api().retain)(s.p);
        (api().release)(s.p)
    }
    bounded(|| s.cancel());
    assert_eq!(s.state().queued_bytes, 0);
    drop(s);
    assert!(!sample(p).5.is_empty())
}
#[test]
fn cancel_seek() {
    let mut script = Script::vod("fmp4");
    script.block = Some(("read", 3, 2));
    let s = Session::new(script, one());
    s.info().unwrap();
    thread::scope(|scope| {
        let task = scope.spawn(|| s.seek(4_500_000, 0));
        s.ctx.wait(|g| g.blocked);
        bounded(|| {
            s.cancel();
            assert_eq!(task.join().unwrap(), Err(CANCELLED))
        });
    })
}
#[test]
fn race_200() {
    for _ in 0..200 {
        let s = Session::new(Script::vod("fmp4"), one());
        s.info().unwrap();
        let gate = Barrier::new(2);
        thread::scope(|scope| {
            let task = scope.spawn(|| {
                gate.wait();
                s.seek(4_500_000, 0)
            });
            gate.wait();
            s.cancel();
            let _ = task.join().unwrap();
        });
        s.ctx.wait(|g| g.released == 1);
        assert_eq!(s.ctx.lock().interrupts.last(), Some(&true));
        assert_eq!(s.seek(0, 0), Err(CANCELLED))
    }
}
#[test]
fn interrupted_segment() {
    let mut script = Script::vod("fmp4");
    let list = script.growing(3);
    script.lists.push_back(list);
    script.block = Some(("half", 3, 1));
    let s = Session::new(
        script,
        Config {
            list_wait_ms: 10,
            ..Config::new()
        },
    );
    s.info().unwrap();
    s.ctx.wait(|g| g.blocked);
    assert_eq!(s.seek(20_000_000, 0), Err(NOT_LISTED));
    let mut control = Script::vod("fmp4");
    let list = control.growing(3);
    control.lists.push_back(list);
    let reference = Session::new(
        control,
        Config {
            list_wait_ms: 10,
            ..Config::new()
        },
    );
    reference.info().unwrap();
    let (actual, end) = s.drain();
    assert_eq!(end, STALLED);
    let expected = reference.drain().0;
    for (a, b) in actual.iter().zip(&expected) {
        if a != b {
            eprintln!("first diff {} {} expected {} {}", a.0, a.2, b.0, b.2);
            break;
        }
    }
    assert_eq!(actual.len(), expected.len());
    for (a, b) in actual.iter().zip(expected) {
        assert_eq!(*a, b)
    }
}
#[test]
fn interrupt_read() {
    let mut script = Script::vod("fmp4");
    script.block = Some(("open", 3, 1));
    let s = Session::new(script, Config::new());
    s.info().unwrap();
    s.ctx.wait(|g| g.blocked);
    let mut packets = vec![];
    while s.state().queued_bytes != 0 {
        packets.push(sample(s.read().unwrap()))
    }
    thread::scope(|scope| {
        let call = scope.spawn(|| s.read().err());
        // SAFETY: interrupt may race the one reader.
        unsafe { (api().interrupt_read)(s.p, 1) }
        assert_eq!(call.join().unwrap(), Some(INTERRUPTED));
        assert_eq!(s.read().err(), Some(INTERRUPTED));
        // SAFETY: live reference, reader has returned.
        unsafe { (api().interrupt_read)(s.p, 0) }
    });
    s.ctx.resume();
    packets.extend(s.drain().0);
    let other = Session::new(Script::vod("fmp4"), Config::new());
    other.info().unwrap();
    assert_eq!(packets, other.drain().0);
    assert!(s.seek(0, 0).is_ok())
}
#[test]
fn cancel_wait() {
    let mut script = Script::vod("fmp4");
    let list = script.growing(1);
    script.lists.push_back(list);
    let s = Session::new(script, Config::new());
    s.info().unwrap();
    s.ctx.wait(|g| g.reloads >= 2);
    let start = Instant::now();
    while s.state().phase != WAITING {
        assert!(start.elapsed() < Duration::from_secs(1));
        thread::yield_now()
    }
    bounded(|| {
        s.cancel();
        assert_eq!(s.read().err(), Some(CANCELLED))
    })
}
#[test]
fn unlisted_keeps_queue() {
    let mut script = Script::vod("fmp4");
    let list = script.growing(3);
    script.lists.push_back(list);
    let s = Session::new(
        script,
        Config {
            list_wait_ms: 10,
            ..one()
        },
    );
    s.info().unwrap();
    let bytes = s.state().queued_bytes;
    assert_eq!(s.seek(20_000_000, 0), Err(NOT_LISTED));
    assert_eq!(s.state().queued_bytes, bytes);
    let reference = Session::new(Script::vod("fmp4"), Config::new());
    reference.info().unwrap();
    let (actual, end) = s.drain();
    assert_eq!(end, STALLED);
    assert_eq!(actual, reference.drain().0)
}
