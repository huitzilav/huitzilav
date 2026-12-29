// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_transport_http::SharedReader;
fn reader(s: &TestServer) -> Arc<SharedReader> {
    configured(s, false)
}
fn configured(s: &TestServer, own: bool) -> Arc<SharedReader> {
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = own;
    cfg.warm_open_connection = false;
    cfg.reuse_open_response = false;
    cfg.retry = fast_retry();
    Arc::new(SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        cfg,
    ))
}
#[test]
fn close_open() {
    for own in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(100000));
        b.rtt = Duration::from_millis(500);
        let s = TestServer::start(b);
        let r = configured(&s, own);
        let a = r.clone();
        let t = thread::spawn(move || a.open());
        wait_for_cache(|| s.requests() > 0);
        let now = Instant::now();
        r.close();
        r.close();
        assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
        assert!(now.elapsed() < Duration::from_millis(100));
    }
}
#[test]
fn close_read_and_views() {
    let b = ServerBehavior::new(synthetic_data(500000));
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((131072, gate.clone()));
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    assert_eq!(r.open(), Ok(500000));
    let mut view = r.view(2);
    let mut out = [0; 10];
    assert_eq!(view.read(&mut out), Ok(10));
    assert_eq!(out, b.data[2..12]);
    assert_eq!(view.position(), 12);
    assert_eq!(r.view(5).position(), 5);
    assert!(r.stats().cached_bytes > 0);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let r = r.clone();
            thread::spawn(move || r.read_at(131072, &mut [0]))
        })
        .collect();
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    let now = Instant::now();
    r.close();
    r.close();
    assert_eq!(r.stats().cached_bytes, 0);
    for t in threads {
        assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
    }
    assert!(now.elapsed() < Duration::from_millis(100));
    gate.store(true, Ordering::Release);
    assert_eq!(r.stats().cached_bytes, 0);
    assert_eq!(view.read(&mut out), Err(HttpErrorKind::Aborted));
    assert!(!r.last_read_failed());
}
#[test]
fn length_and_failure() {
    let mut b = ServerBehavior::new(synthetic_data(100000));
    b.unknown_total = true;
    let s = TestServer::start(b);
    let r = reader(&s);
    assert_eq!(r.open(), Err(HttpErrorKind::NoLength));
    r.close();
    assert_eq!(r.last_error(), Some(HttpErrorKind::NoLength));
    assert!(r.last_read_failed());
    let mut b = ServerBehavior::new(synthetic_data(100000));
    b.fixed_status = Some(418);
    b.fixed_status_after = 1;
    let s = TestServer::start(b);
    let r = reader(&s);
    r.open().unwrap();
    assert_eq!(r.read_at(90000, &mut [0]), Err(HttpErrorKind::Status(418)));
    assert!(r.last_read_failed());
    let interrupt = Interrupter::new();
    interrupt.interrupt();
    let mut view = r.view(0).with_interrupter(interrupt);
    assert_eq!(view.read(&mut [0]), Err(HttpErrorKind::Interrupted));
    assert_eq!(r.last_error(), Some(HttpErrorKind::Status(418)));
    assert_eq!(r.read_at(0, &mut [0]), Ok(1));
    assert_eq!(r.last_error(), None);
    assert!(!r.last_read_failed());
    assert!(r.read_at(0, &mut []).is_err());
    assert_eq!(r.read_at(100000, &mut []), Ok(0));
    assert!(!r.last_read_failed());
}

#[test]
fn close_full_stream_with_view() {
    for own in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(4 << 20));
        b.range_supported = false;
        let s = TestServer::start(b);
        let r = configured(&s, own);
        r.set_stream_buffer(2 << 20);
        r.open().unwrap();
        let mut v = r.view(0);
        wait_for_cache(|| r.stats().buffered_bytes == 2 << 20);
        let a = r.clone();
        thread::spawn(move || a.close()).join().unwrap();
        assert_eq!(r.stats().buffered_bytes, 0);
        assert_eq!(v.read(&mut [0]), Err(HttpErrorKind::Aborted));
    }
}

#[test]
fn login_identical_and_close() {
    for own in [false, true] {
        for close in [false, true] {
            let mut b = ServerBehavior::new(synthetic_data(5000));
            b.always_401 = true;
            let s = TestServer::start(b);
            let r = configured(&s, own);
            let (tx, rx) = std::sync::mpsc::channel();
            r.on_login(Duration::from_secs(10), move |n| tx.send(n).unwrap());
            let a = r.clone();
            let t = thread::spawn(move || a.open());
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
            let now = Instant::now();
            if close {
                r.close();
            } else {
                assert_eq!(r.set_headers(vec![]), 1);
            }
            assert_eq!(
                t.join().unwrap(),
                Err(if close {
                    HttpErrorKind::Aborted
                } else {
                    HttpErrorKind::Unauthorized
                })
            );
            if close {
                assert!(now.elapsed() < Duration::from_millis(100));
            }
            assert_eq!(s.requests(), if close { 1 } else { 2 });
            assert!(rx.try_recv().is_err());
        }
    }
}
#[test]
fn login_refresh_and_unsolicited() {
    for own in [false, true] {
        let b = ServerBehavior::new(synthetic_data(200000));
        let required = b.required_auth.clone();
        *required.lock().unwrap() = Some("one".into());
        let s = TestServer::start(b);
        let r = configured(&s, own);
        let weak = Arc::downgrade(&r);
        r.on_login(Duration::from_secs(1), move |n| {
            assert_eq!(n, 0);
            weak.upgrade()
                .unwrap()
                .set_headers(vec![("Authorization".into(), "one".into())]);
        });
        r.open().unwrap();
        *required.lock().unwrap() = Some("two".into());
        assert_eq!(
            r.set_headers(vec![("Authorization".into(), "two".into())]),
            2
        );
        assert_eq!(r.read_at(150000, &mut [0]), Ok(1));
    }
}
#[test]
fn login_timeout_or_absent() {
    for own in [false, true] {
        for callback in [false, true] {
            let mut b = ServerBehavior::new(synthetic_data(5000));
            b.always_401 = true;
            let s = TestServer::start(b);
            let r = configured(&s, own);
            if callback {
                r.on_login(Duration::ZERO, |_| {});
            }
            assert_eq!(r.open(), Err(HttpErrorKind::Unauthorized));
            assert_eq!(s.requests(), 1);
        }
    }
}

#[test]
fn progressive_jumps() {
    for own in [false, true] {
        let data = synthetic_data(300000);
        let mut b = ServerBehavior::new(data.clone());
        b.range_supported = false;
        let s = TestServer::start(b);
        let r = configured(&s, own);
        r.set_stream_buffer(65536);
        r.open().unwrap();
        for (pos, count) in [(299990, 1), (290000, 1), (10, 2), (180000, 2)] {
            let mut out = [0; 10];
            let n = r.read_at(pos, &mut out).unwrap();
            assert_eq!(&out[..n], &data[pos as usize..][..n]);
            assert_eq!(s.requests(), count);
        }
    }
}
#[test]
fn progressive_changed() {
    for own in [false, true] {
        for length in [false, true] {
            let mut b = ServerBehavior::new(synthetic_data(200000));
            b.range_supported = false;
            if length {
                b.data_v2 = Some(Arc::new(synthetic_data(210000)));
                b.data_change_after = Some(1);
            } else {
                b.etag = Some("\"first\"".into());
                b.etag_v2 = Some("\"second\"".into());
                b.etag_change_after = Some(1);
            }
            let s = TestServer::start(b);
            let r = configured(&s, own);
            r.set_stream_buffer(8192);
            r.open().unwrap();
            r.read_at(120000, &mut [0]).unwrap();
            assert_eq!(r.read_at(0, &mut [0]), Err(HttpErrorKind::SourceChanged));
        }
    }
}

#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn outage_cuts_body_and_blocks_new_requests() {
    let b = ServerBehavior::new(synthetic_data(500000));
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((131072, gate.clone()));
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    r.open().unwrap();
    let a = r.clone();
    let t = thread::spawn(move || a.read_at(131072, &mut [0]));
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    r.set_outage(true);
    gate.store(true, Ordering::Release);
    assert_eq!(
        t.join().unwrap(),
        Err(HttpErrorKind::RetryExhausted { last_status: None })
    );
    assert_eq!(s.requests(), 2);
    r.set_outage(false);
    assert_eq!(r.read_at(131072, &mut [0]), Ok(1));
    let r = reader(&s);
    let before = s.requests();
    r.set_outage(true);
    assert_eq!(
        r.open(),
        Err(HttpErrorKind::RetryExhausted { last_status: None })
    );
    assert_eq!(s.requests(), before);
}

#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn default_retries_survive_outage() {
    let b = ServerBehavior::new(synthetic_data(500000));
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((131072, gate.clone()));
    let s = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(s.url());
    cfg.reuse_open_response = false;
    let r = Arc::new(SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        cfg,
    ));
    r.open().unwrap();
    let a = r.clone();
    let t = thread::spawn(move || {
        let mut out = [0; 512];
        assert_eq!(a.read_at(131072, &mut out), Ok(out.len()));
        out
    });
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    r.set_outage(true);
    wait_for_cache(|| r.stats().retries >= 2);
    assert_eq!(s.requests(), 2);
    r.set_outage(false);
    gate.store(true, Ordering::Release);
    assert_eq!(t.join().unwrap(), b.data[131072..131584]);
    assert_eq!(s.requests(), 3);
}

#[test]
fn progressive_recovers_after_body_drop() {
    for own in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(300000));
        b.range_supported = false;
        b.drop_after_bytes = Some(50000);
        b.drop_times.store(1, Ordering::Release);
        let s = TestServer::start(b.clone());
        let r = configured(&s, own);
        r.set_stream_buffer(8192);
        r.open().unwrap();
        let mut out = [0; 20];
        assert_eq!(r.read_at(150000, &mut out), Ok(20));
        assert_eq!(out, b.data[150000..150020]);
        assert_eq!(s.requests(), 2);
        assert_eq!(r.stats().waited_reads, 1);
    }
}

#[test]
fn progressive_idle_reopens_after_buffer() {
    for own in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(300000));
        b.range_supported = false;
        let s = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(s.url());
        cfg.own_connections = own;
        cfg.warm_open_connection = false;
        cfg.reuse_open_response = false;
        cfg.idle_close_ms = 20;
        cfg.stream_buffer = 8192;
        let r = SharedReader::new(&HttpClient::new(&Default::default()).unwrap(), cfg);
        r.open().unwrap();
        wait_for_cache(|| r.stats().buffered_bytes == 8192);
        wait_for_cache(|| r.stats().idle_closes > 0);
        assert_eq!(r.stats().idle_closes, 1);
        assert_eq!(r.read_at(0, &mut [0]), Ok(1));
        assert_eq!(s.requests(), 1);
        let mut out = [0; 10];
        assert_eq!(r.read_at(9000, &mut out), Ok(10));
        assert_eq!(out, b.data[9000..9010]);
        assert_eq!(s.requests(), 2);
    }
}

#[test]
fn close_during_playback_login() {
    let b = ServerBehavior::new(synthetic_data(300000));
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    let (tx, rx) = std::sync::mpsc::channel();
    r.on_login(Duration::from_secs(10), move |generation| {
        tx.send(generation).unwrap()
    });
    r.open().unwrap();
    *b.required_auth.lock().unwrap() = Some("next".into());
    let a = r.clone();
    let t = thread::spawn(move || a.read_at(131072, &mut [0]));
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
    let now = Instant::now();
    r.close();
    assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
    assert!(now.elapsed() < Duration::from_millis(100));
    assert!(!r.last_read_failed());
    assert_eq!(r.stats().cached_bytes, 0);
    assert!(rx.recv_timeout(Duration::from_secs(1)).is_err());
    assert_eq!(s.requests(), 2);
}

#[test]
fn shared_resize_preserves_each_byte() {
    for own in [false, true] {
        for ranged in [true, false] {
            let mut b = ServerBehavior::new(synthetic_data(3 << 20));
            b.range_supported = ranged;
            let s = TestServer::start(b.clone());
            let mut cfg = HttpConfig::new(s.url());
            cfg.own_connections = own;
            cfg.warm_open_connection = false;
            cfg.prefetch_blocks = 0;
            cfg.block_size = 262144;
            let r = Arc::new(SharedReader::new(
                &HttpClient::new(&Default::default()).unwrap(),
                cfg,
            ));
            r.set_stream_buffer(160001);
            let size = r.open().unwrap();
            let mut v = r.view(0);
            let mut out = [0; 23003];
            let mut shrunk = false;
            while v.position() < size {
                let pos = v.position() as usize;
                if !shrunk && pos >= 2 << 20 {
                    wait_for_cache(|| {
                        r.stats().buffered_bytes >= if ranged { 80000 } else { 160001 }
                    });
                    r.set_stream_buffer(3051);
                    shrunk = true;
                }
                if pos > 2500000 {
                    r.set_stream_buffer(130001);
                }
                let n = v.read(&mut out).unwrap();
                assert_ne!(n, 0);
                assert_eq!(&out[..n], &b.data[pos..pos + n]);
            }
            assert!(shrunk);
            assert_eq!(v.read(&mut out), Ok(0));
        }
    }
}

#[test]
fn progressive_changed_date() {
    for own in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(200000));
        b.range_supported = false;
        b.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
        b.last_modified_v2 = Some("Wed, 21 Oct 2015 07:29:00 GMT".into());
        b.last_modified_change_after = Some(1);
        let s = TestServer::start(b);
        let r = configured(&s, own);
        r.set_stream_buffer(8192);
        r.open().unwrap();
        r.read_at(120000, &mut [0]).unwrap();
        assert_eq!(r.read_at(0, &mut [0]), Err(HttpErrorKind::SourceChanged));
    }
}

#[test]
fn close_prevents_late_login() {
    for own in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(100000));
        b.always_401 = true;
        b.rtt = Duration::from_millis(150);
        let s = TestServer::start(b);
        let r = configured(&s, own);
        let (tx, rx) = std::sync::mpsc::channel();
        r.on_login(Duration::from_secs(10), move |n| tx.send(n).unwrap());
        let a = r.clone();
        let t = thread::spawn(move || a.open());
        wait_for_cache(|| s.requests() == 1);
        r.close();
        assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }
}

#[test]
fn close_releases_range_cache_and_stream_together() {
    let b = ServerBehavior::new(vec![0; 5 << 20]);
    let s = TestServer::start(b);
    let mut cfg = HttpConfig::new(s.url());
    cfg.prefetch_blocks = 0;
    cfg.stream_buffer = 131072;
    let r = Arc::new(SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        cfg,
    ));
    r.open().unwrap();
    let mut v = r.view(0);
    let mut out = [0; 65536];
    while v.position() < 2 << 20 {
        assert!(v.read(&mut out).unwrap() > 0);
    }
    // HTTP-D60. Between requests the buffer can stay just over half full.
    wait_for_cache(|| r.stats().buffered_bytes >= 65536);
    assert!(r.stats().cached_bytes > 0);
    let now = Instant::now();
    r.close();
    assert!(now.elapsed() < Duration::from_millis(100));
    assert_eq!(r.stats().cached_bytes, 0);
    assert_eq!(r.stats().buffered_bytes, 0);
    assert_eq!(v.read(&mut out), Err(HttpErrorKind::Aborted));
}

#[test]
fn progressive_shrink_discards_consumed_history_at_end() {
    for own in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(150000));
        b.range_supported = false;
        let s = TestServer::start(b.clone());
        let r = configured(&s, own);
        r.set_stream_buffer(200000);
        r.open().unwrap();
        wait_for_cache(|| r.stats().buffered_bytes == 150000);
        let mut v = r.view(0);
        let mut out = [0; 100000];
        assert_eq!(v.read(&mut out), Ok(100000));
        r.set_stream_buffer(10000);
        assert_eq!(r.stats().buffered_bytes, 50000);
        assert_eq!(v.read(&mut out), Ok(50000));
        assert_eq!(out[..50000], b.data[100000..]);
        assert_eq!(r.stats().buffered_bytes, 10000);
    }
}

#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn retry_after_sequential_failure() {
    for own in [false, true] {
        let b = ServerBehavior::new(vec![7; 5 << 20]);
        let s = TestServer::start(b);
        let mut cfg = HttpConfig::new(s.url());
        cfg.own_connections = own;
        cfg.warm_open_connection = false;
        cfg.prefetch_blocks = 0;
        cfg.stream_buffer = 131072;
        cfg.retry = fast_retry();
        let r = Arc::new(SharedReader::new(
            &HttpClient::new(&Default::default()).unwrap(),
            cfg,
        ));
        r.open().unwrap();
        let mut v = r.view(0);
        let mut out = [0; 65536];
        while v.position() < 2 << 20 {
            assert!(v.read(&mut out).unwrap() > 0);
        }
        // HTTP-D60. Between requests the buffer can stay just over half full.
        wait_for_cache(|| r.stats().buffered_bytes >= 65536);
        r.set_outage(true);
        loop {
            match v.read(&mut out) {
                Ok(n) if n > 0 => continue,
                Err(HttpErrorKind::RetryExhausted { last_status: None }) => break,
                other => panic!("unexpected stream result {other:?}"),
            }
        }
        assert!(r.last_read_failed());
        // HTTP-D106. Other connections give up in the meantime. That must not fail the next read.
        thread::sleep(Duration::from_millis(300));
        r.set_outage(false);
        let (tx, rx) = std::sync::mpsc::channel();
        let t = thread::spawn(move || tx.send(v.read(&mut [0])).unwrap());
        let result = rx.recv_timeout(Duration::from_secs(2));
        r.close();
        t.join().unwrap();
        assert_eq!(result, Ok(Ok(1)), "own: {own}");
        assert!(!r.last_read_failed());
    }
}

#[test]
fn interrupt_view() {
    for (own, progressive) in [(false, false), (true, false), (false, true)] {
        let mut b = ServerBehavior::new(synthetic_data(4 << 20));
        b.range_supported = !progressive;
        let gate = Arc::new(AtomicBool::new(false));
        let at = if progressive || own { 0 } else { 131072 };
        if progressive {
            b.mid_body_stall_after = Some(4096);
            b.mid_body_stall_times.store(1, Ordering::Release);
            b.release_body = Some(gate.clone());
        } else {
            b.gates.lock().unwrap().push((at, gate.clone()));
        }
        let at = if own || progressive { 200000 } else { at };
        let s = TestServer::start(b.clone());
        let r = configured(&s, own);
        r.open().unwrap();
        let run = || {
            let i = huitzil_transport_http::Interrupter::new();
            let mut v = r.view(at as u64).with_interrupter(i.clone());
            (
                i,
                thread::spawn(move || {
                    assert_eq!(v.read_at(at as u64, &mut [0]), Err(IoError::Interrupted));
                    assert!(!v.aborted());
                    assert_eq!(v.read(&mut [0]), Err(HttpErrorKind::Interrupted));
                    v
                }),
            )
        };
        let (first, a) = run();
        wait_for_cache(|| {
            b.gates.lock().unwrap().is_empty()
                && b.mid_body_stall_times.load(Ordering::Acquire) == 0
        });
        let (second, c) = run();
        second.interrupt();
        c.join().unwrap();
        let count = s.requests();
        first.interrupt();
        let mut v = a.join().unwrap();
        assert!(!r.last_read_failed());
        gate.store(true, Ordering::Release);
        assert_eq!(r.read_at(at as u64, &mut [0]), Ok(1));
        first.rearm();
        assert_eq!(v.read(&mut [0]), Ok(1));
        if !own {
            assert_eq!(s.requests(), count);
        }
        first.interrupt();
        r.close();
        assert_eq!(v.read_at(0, &mut [0]), Err(IoError::Aborted));
    }
}
