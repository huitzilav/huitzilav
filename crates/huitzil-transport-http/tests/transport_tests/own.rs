// SPDX-License-Identifier: MPL-2.0
#[path = "own/limits.rs"]
pub(super) mod limits;
use super::*;
use huitzil_transport_http::SharedReader;

#[derive(Default, Clone)]
pub(super) struct Behavior {
    pub limit: Option<limits::Limit>,
    pub uneven: bool,
    /// The most in one answer, except at the start of the file.
    pub cap: Option<usize>,
    pub attempts: Arc<AtomicUsize>,
    pub announce: usize,
    pub unannounced: usize,
    pub forget: bool,
    pub silent: bool,
    pub forgotten: Arc<AtomicBool>,
    pub busy: bool,
    pub oversized: bool,
    /// Answers `If-Range` with a date by sending the whole file.
    pub doubts_dates: bool,
    pub missing: bool,
    pub unterminated: Arc<AtomicBool>,
    /// The answer to the first request waits until the end of the file was asked for.
    pub await_end: bool,
}
// Most tests count requests or change the server after the first, so only the opening goes out at first.
fn reader(s: &TestServer) -> Arc<SharedReader> {
    opening(s, false)
}
fn opening(s: &TestServer, early: bool) -> Arc<SharedReader> {
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    cfg.warm_open_connection = early;
    cfg.retry = fast_retry();
    cfg.stream_buffer = 512 << 10;
    Arc::new(SharedReader::new(
        &HttpClient::new(&HttpClientConfig {
            read_timeout_ms: 3000,
            ..Default::default()
        })
        .unwrap(),
        cfg,
    ))
}
pub(super) fn compare(r: &SharedReader, data: &[u8]) {
    let mut out = vec![0; 57001];
    let mut pos = 0;
    while pos < data.len() {
        let n = r.read_at(pos as u64, &mut out).unwrap();
        assert_ne!(n, 0);
        assert_eq!(&out[..n], &data[pos..pos + n]);
        pos += n;
    }
    assert_eq!(r.read_at(pos as u64, &mut out), Ok(0));
    let mut x = 13u64;
    for _ in 0..100 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        let pos = (x >> 16) as usize % data.len();
        let n = r.read_at(pos as u64, &mut out).unwrap();
        assert!(n > 0);
        assert_eq!(&out[..n], &data[pos..pos + n]);
    }
}
fn server() -> ServerBehavior {
    let mut b = ServerBehavior::new(
        (0..(5 << 20) + 37)
            .map(|i: usize| ((i * 31) ^ (i >> 16)) as u8)
            .collect(),
    );
    b.keep_alive_idle = Some(Duration::from_secs(5));
    b
}
#[test]
fn close_and_reask() {
    for (announce, unannounced) in [(1, 0), (2, 0), (20, 0), (0, 2), (0, 7)] {
        let mut b = server();
        b.behavior.announce = announce;
        b.behavior.unannounced = unannounced;
        let s = TestServer::start(b.clone());
        let r = reader(&s);
        r.open().unwrap();
        compare(&r, &b.data);
        // A server that is slow to answer gets fewer requests, and a busy machine makes one.
        assert!(s.connections() > 3 || announce + unannounced > 2);
    }
}
#[test]
fn interrupted_answers() {
    for mode in 0..5 {
        let mut b = server();
        match mode {
            0 => {
                b.drop_after_bytes = Some(90003);
                b.drop_times.store(1, Ordering::Release);
            }
            1 => {
                b.chunked_cut_after_bytes = Some(90101);
                b.chunked_cut_times.store(1, Ordering::Release);
            }
            2 => b.suffix_fault = Some(open_tail::Fault::Status(416)),
            3 => b.behavior.busy = true,
            _ => {
                b.clean_chunked_short = true;
                b.short_body_bytes = Some(640 << 10);
                b.short_body_times.store(1, Ordering::Release);
            }
        }
        let s = TestServer::start(b.clone());
        let r = reader(&s);
        r.open().unwrap();
        compare(&r, &b.data);
        if mode < 2 {
            assert!(r.stats().retries > 0, "mode {mode}: {:?}", r.stats());
        }
    }
}
#[test]
fn forgotten_request() {
    // It takes a second request on the first connection. On a very busy machine the reader may ask
    // elsewhere, so there are a few tries. The data has to be right in all of them.
    let happened = (0..8).any(|_| {
        let mut b = server();
        b.behavior.forget = true;
        let s = TestServer::start(b.clone());
        let r = reader(&s);
        r.open().unwrap();
        compare(&r, &b.data);
        b.behavior.forgotten.load(Ordering::Acquire)
    });
    assert!(happened);
}
#[test]
fn distrust_changed_or_bad_ranges() {
    for mode in 0..6 {
        let mut b = server();
        b.etag = Some("\"one\"".into());
        match mode {
            0 => {
                b.etag_v2 = Some("\"two\"".into());
                b.etag_change_after = Some(1);
            }
            1 => b.force_200_after = Some(1),
            2 => {
                b.data_v2 = Some(Arc::new(vec![0; 6 << 20]));
                b.data_change_after = Some(1);
            }
            3 => b.wrong_range_start_after = Some((1, 100)),
            4 => b.behavior.missing = true,
            _ => b.behavior.oversized = true,
        }
        let s = TestServer::start(b.clone());
        let r = reader(&s);
        r.open().unwrap();
        assert_eq!(
            r.read_at(2 << 20, &mut [0]),
            Err(if mode < 3 {
                HttpErrorKind::SourceChanged
            } else {
                HttpErrorKind::UnexpectedRange
            }),
            "mode {mode}"
        );
        assert!(r.last_read_failed());
        assert_eq!(b.seen_if_range.lock().unwrap().as_deref(), Some("\"one\""));
    }
}
#[test]
fn login_during_playback() {
    let b = server();
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    let weak = Arc::downgrade(&r);
    r.on_login(Duration::from_secs(1), move |generation| {
        assert_eq!(generation, 0);
        weak.upgrade()
            .unwrap()
            .set_headers(vec![("Authorization".into(), "test".into())]);
    });
    r.open().unwrap();
    *b.required_auth.lock().unwrap() = Some("test".into());
    let mut out = [0];
    assert_eq!(r.read_at(3 << 20, &mut out), Ok(1));
    assert_eq!(out[0], b.data[3 << 20]);
    assert!(b.seen_auths.lock().unwrap().contains(&Some("test".into())));
}
/// Every reader takes a login from the address, with or without own connections.
#[test]
fn login_in_the_address() {
    let b = server();
    *b.required_auth.lock().unwrap() = Some("Basic dXNlcjpzZWNyZXQ=".into());
    let s = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(s.url().replace("//", "//user:secret@"));
    cfg.retry = fast_retry();
    let mut out = [0; 5000];
    let at = 3 << 20;
    for mode in [Mode::Auto, Mode::Progressive] {
        let mut r = HttpSource::open(cfg.clone(), mode).unwrap();
        let n = r.read_at(0, &mut out).unwrap();
        assert_eq!(out[..n], b.data[..n]);
    }
    for own in [false, true] {
        cfg.own_connections = own;
        let client = HttpClient::new(&Default::default()).unwrap();
        let r = SharedReader::new(&client, cfg.clone());
        assert_eq!(r.open(), Ok(b.data.len() as u64), "own {own}");
        let n = r.read_at(at, &mut out).unwrap();
        assert_eq!(out[..n], b.data[at as usize..][..n]);
    }
}
#[test]
fn close_while_reading() {
    let b = server();
    let gate = Arc::new(AtomicBool::new(false));
    // Two, because the request that warms up a spare connection starts at 0 as well and can be first.
    *b.gates.lock().unwrap() = vec![(0, gate.clone()); 2];
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    r.open().unwrap();
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let r = r.clone();
            thread::spawn(move || r.read_at(200000, &mut [0]))
        })
        .collect();
    wait_for_cache(|| r.stats().bytes_received > 0);
    let start = Instant::now();
    r.close();
    for t in threads {
        assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
    }
    assert!(start.elapsed() < Duration::from_millis(100));
    gate.store(true, Ordering::Release);
    assert_eq!(r.stats().cached_bytes + r.stats().buffered_bytes, 0);
}
#[cfg(feature = "tls")]
#[test]
fn tls_custom_root() {
    check_https_custom_root_ranged_and_sequential(true, true);
}
#[cfg(feature = "tls")]
#[test]
fn close_during_handshake() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut cfg = HttpConfig::new(format!("https://{}/media", listener.local_addr().unwrap()));
    cfg.own_connections = true;
    cfg.warm_open_connection = false;
    let r = Arc::new(SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        cfg,
    ));
    let a = r.clone();
    let t = thread::spawn(move || a.open());
    let _blocked = listener.accept().unwrap();
    let start = Instant::now();
    r.close();
    assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
    assert!(start.elapsed() < Duration::from_millis(100));
}

#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn outage_and_recovery() {
    let b = server();
    let gate = Arc::new(AtomicBool::new(false));
    // Whichever comes first, the start of the film or the byte that warms a connection.
    b.gates
        .lock()
        .unwrap()
        .extend([(0, gate.clone()), (0, gate.clone())]);
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    r.open().unwrap();
    wait_for_cache(|| r.stats().bytes_received > 0);
    r.set_outage(true);
    assert_eq!(
        r.read_at(100000, &mut [0]),
        Err(HttpErrorKind::RetryExhausted { last_status: None })
    );
    assert!(r.last_read_failed());
    assert!(r.stats().retries >= 3);
    r.set_outage(false);
    gate.store(true, Ordering::Release);
    let mut out = [0];
    assert_eq!(r.read_at(100000, &mut out), Ok(1));
    assert_eq!(out[0], b.data[100000]);
    assert!(!r.last_read_failed());
}
#[test]
fn two_files_and_remembered_open() {
    let b = server();
    let s = TestServer::start(b.clone());
    let client = HttpClient::new(&Default::default()).unwrap();
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    cfg.warm_open_connection = false;
    cfg.stream_buffer = 1;
    let a = SharedReader::new(&client, cfg.clone());
    let other = SharedReader::new(&client, cfg.clone());
    a.open().unwrap();
    other.open().unwrap();
    a.read_at(600000, &mut [0]).unwrap();
    a.close();
    other.read_at(600000, &mut [0]).unwrap();
    other.close();
    let r = SharedReader::new(&client, cfg);
    r.open().unwrap();
    r.read_at(0, &mut [0]).unwrap();
    let ranges = b.seen_ranges.lock().unwrap();
    let mut starts = ranges
        .iter()
        .flatten()
        .filter(|s| s.starts_with("bytes=0-") && s.as_str() != "bytes=0-0");
    assert_eq!(starts.next().unwrap(), "bytes=0-655359");
    assert_eq!(starts.next().unwrap(), "bytes=0-655359");
    assert_ne!(starts.next().unwrap(), "bytes=0-655359");
}

#[test]
fn missing_chunk_terminator_reasks_last_byte() {
    let mut b = server();
    b.clean_chunked_short = true;
    b.short_body_bytes = Some(640 << 10);
    b.short_body_times.store(1, Ordering::Release);
    b.behavior.unterminated.store(true, Ordering::Release);
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    r.open().unwrap();
    assert_eq!(r.read_at((640 << 10) - 1, &mut [0]), Ok(1));
    assert!(
        b.seen_ranges
            .lock()
            .unwrap()
            .contains(&Some("bytes=655359-655359".into()))
    );
}

#[test]
fn stall_resumes_at_first_missing_byte() {
    let mut b = server();
    // Only the first answer may stall, not the one for the end of the file.
    b.suffix_fault = Some(open_tail::Fault::Status(416));
    b.mid_body_stall_after = Some(81003);
    b.mid_body_stall_dur = Duration::from_millis(500);
    b.mid_body_stall_times.store(1, Ordering::Release);
    let s = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    cfg.warm_open_connection = false;
    cfg.retry = fast_retry();
    let client = HttpClient::new(&HttpClientConfig {
        stall_timeout_ms: 100,
        ..Default::default()
    })
    .unwrap();
    let r = SharedReader::new(&client, cfg);
    r.open().unwrap();
    assert_eq!(r.read_at(100000, &mut [0]), Ok(1));
    let seen = b.seen_ranges.lock().unwrap();
    assert!(
        seen.contains(&Some("bytes=81003-655359".into())),
        "{seen:?}"
    );
}

#[test]
fn status_and_read_flag() {
    let mut b = server();
    b.fixed_status = Some(418);
    b.fixed_status_after = 1;
    let s = TestServer::start(b);
    let r = reader(&s);
    r.open().unwrap();
    // The opening answer must have arrived before the jump gives it up.
    assert_eq!(r.read_at(0, &mut [0]), Ok(1));
    assert_eq!(
        r.read_at(2 << 20, &mut [0]),
        Err(HttpErrorKind::Status(418))
    );
    assert!(r.last_read_failed());
    assert_eq!(r.read_at(0, &mut [0]), Ok(1));
    assert!(!r.last_read_failed());
    assert_eq!(r.read_at(0, &mut []), Err(HttpErrorKind::InvalidInput));
    assert!(r.last_read_failed());
    assert_eq!(r.read_at(u64::MAX, &mut []), Ok(0));
    assert!(!r.last_read_failed());
}

#[test]
fn opening_range_fallback() {
    for mode in 0..4 {
        let mut b = ServerBehavior::new(synthetic_data(256 << 10));
        match mode {
            0 => b.unknown_total = true,
            1 => b.no_length = true,
            2 => b.wrong_range_start_after = Some((0, 123)),
            _ => b.range_cap = Some(64 << 10),
        }
        let s = TestServer::start(b);
        let r = reader(&s);
        match mode {
            0 | 1 => assert_eq!(r.open(), Err(HttpErrorKind::NoLength)),
            2 => assert_eq!(r.open(), Err(HttpErrorKind::UnexpectedRange)),
            _ => {
                assert_eq!(r.open(), Ok(256 << 10));
                assert_eq!(r.read_at(120000, &mut [0]), Ok(1));
            }
        }
        assert_eq!(r.stats().warmup_requests, 0);
    }
}

#[test]
fn open_retry_uses_client_header_timeout() {
    let mut b = ServerBehavior::new(synthetic_data(128 << 10));
    b.rtt = Duration::from_millis(400);
    let s = TestServer::start(b);
    let client = HttpClient::new(&HttpClientConfig {
        read_timeout_ms: 80,
        ..Default::default()
    })
    .unwrap();
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    cfg.warm_open_connection = false;
    cfg.open_retry = Some(RetryPolicy {
        max_attempts: 1,
        ..fast_retry()
    });
    let r = SharedReader::new(&client, cfg);
    assert_eq!(
        r.open(),
        Err(HttpErrorKind::RetryExhausted { last_status: None })
    );
    assert_eq!(s.requests(), 1);
}

#[test]
fn jump_replaces_abandoned_connection() {
    let mut b = server();
    b.suffix_fault = Some(open_tail::Fault::Status(416));
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((0, gate.clone()));
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    r.open().unwrap();
    wait_for_cache(|| s.connections() >= 4 && r.stats().warmup_bytes == 1);
    let mut out = [0];
    assert_eq!(r.read_at(3 << 20, &mut out), Ok(1));
    assert_eq!(out[0], b.data[3 << 20]);
    wait_for_cache(|| s.connections() >= 5);
    gate.store(true, Ordering::Release);
}

#[test]
fn early_requests() {
    for size in [1, 70_000, 700_000, (5 << 20) + 37] {
        let mut b = server();
        b.data = Arc::new(synthetic_data(size));
        b.rtt = Duration::from_millis(100);
        // The end comes with the start, not a round trip later.
        b.behavior.await_end = true;
        let s = TestServer::start(b.clone());
        let r = opening(&s, true);
        r.open().unwrap();
        let mut last = [0];
        assert_eq!(r.read_at(size as u64 - 1, &mut last), Ok(1));
        assert_eq!(last[0], b.data[size - 1]);
        compare(&r, &b.data);
    }
}

#[test]
fn early_requests_on_unusual_servers() {
    for mode in 0..4 {
        let mut b = server();
        match mode {
            0 => b.range_supported = false,
            1 => b.suffix_fault = Some(open_tail::Fault::Status(416)),
            2 => b.behavior.unannounced = 1,
            _ => b.range_cap = Some(64 << 10),
        }
        let s = TestServer::start(b.clone());
        let r = opening(&s, true);
        assert_eq!(r.open(), Ok(b.data.len() as u64), "mode {mode}");
        let mut out = vec![0; 100_000];
        let mut pos = 0;
        while pos < b.data.len() {
            let n = r.read_at(pos as u64, &mut out).unwrap();
            assert!(n > 0);
            assert_eq!(out[..n], b.data[pos..pos + n], "mode {mode}");
            pos += n;
        }
    }
}

#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn a_jump_during_an_outage_resumes_soon_after_it() {
    let b = server();
    let s = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    cfg.stream_buffer = 512 << 10;
    let r = Arc::new(SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        cfg,
    ));
    r.open().unwrap();
    r.read_at(0, &mut [0; 1000]).unwrap();
    r.set_outage(true);
    let reader = r.clone();
    let t = thread::spawn(move || {
        let mut out = [0];
        assert_eq!(reader.read_at(3 << 20, &mut out), Ok(1));
        (out[0], Instant::now())
    });
    thread::sleep(Duration::from_secs(4));
    let back = Instant::now();
    r.set_outage(false);
    let (byte, at) = t.join().unwrap();
    assert_eq!(byte, b.data[3 << 20]);
    // Doubling the pauses up to 4 s could miss the return of the line by that much.
    assert!(at - back < Duration::from_millis(1400), "{:?}", at - back);
}

fn finish(r: SharedReader) {
    let start = Instant::now();
    r.close();
    assert!(start.elapsed() < Duration::from_millis(500));
    drop(r);
}

fn small() -> ServerBehavior {
    let mut b = ServerBehavior::new(synthetic_data(64 << 10));
    b.keep_alive_idle = Some(Duration::from_secs(10));
    b
}

fn film(client: &HttpClient, s: &TestServer, name: &str) -> SharedReader {
    let mut cfg = HttpConfig::new(format!("{}/{}", s.url(), name));
    cfg.own_connections = true;
    let r = SharedReader::new(client, cfg);
    r.set_headers(vec![("Authorization".into(), name.into())]);
    assert_eq!(r.open(), Ok(64 << 10));
    wait_for_cache(|| r.stats().bytes_received == (128 << 10) + 1);
    r
}

#[test]
fn reuse_with_new_login() {
    let b = small();
    let s = TestServer::start(b.clone());
    let client = HttpClient::new(&Default::default()).unwrap();
    finish(film(&client, &s, "first"));
    finish(film(&client, &s, "second"));
    assert_eq!(s.connections(), 3);
    assert_eq!(
        &b.seen_auths.lock().unwrap()[3..],
        &[
            Some("second".into()),
            Some("second".into()),
            Some("second".into())
        ]
    );
}

#[test]
fn silent_reuse() {
    let mut b = small();
    b.behavior.silent = true;
    let s = TestServer::start(b);
    let client = HttpClient::new(&Default::default()).unwrap();
    finish(film(&client, &s, "first"));
    let start = Instant::now();
    let r = film(&client, &s, "second");
    assert!(start.elapsed() < Duration::from_millis(1700));
    assert_eq!(r.stats().retries, 0);
    assert_eq!(s.requests(), 9);
}

#[test]
fn reuse_limits() {
    for (total, per_host, age, kept) in [
        (0, 3, 5000, 0),
        (3, 0, 5000, 0),
        (3, 3, 0, 0),
        (3, 3, 1, 0),
        (3, 1, 5000, 1),
        (2, 3, 5000, 2),
    ] {
        let s = TestServer::start(small());
        let client = HttpClient::new(&HttpClientConfig {
            max_idle_connections: total,
            max_idle_connections_per_host: per_host,
            max_idle_age_ms: age,
            ..Default::default()
        })
        .unwrap();
        finish(film(&client, &s, "first"));
        // A connection that has just brought its answer comes back a moment after the end.
        thread::sleep(Duration::from_millis(50));
        let _next = film(&client, &s, "second");
        assert_eq!(s.connections(), 6 - kept);
    }
}

#[test]
fn reuse_is_exclusive_and_per_port() {
    let client = HttpClient::new(&Default::default()).unwrap();
    let s = TestServer::start(small());
    let other = TestServer::start(small());
    finish(film(&client, &s, "first"));
    let _other = film(&client, &other, "other");
    assert_eq!(other.connections(), 3);
    let _a = film(&client, &s, "a");
    let _b = film(&client, &s, "b");
    assert_eq!(s.connections(), 6);
}

#[test]
fn closed_idle_sockets() {
    for announced in [true, false] {
        let mut b = small();
        if announced {
            b.behavior.announce = 1;
        } else {
            b.behavior.unannounced = 1;
        }
        let s = TestServer::start(b);
        let client = HttpClient::new(&Default::default()).unwrap();
        finish(film(&client, &s, "first"));
        let r = film(&client, &s, "second");
        assert_eq!(r.stats().retries, 0);
        assert!(s.connections() >= 6);
    }
}

#[test]
fn reuse_after_readahead() {
    let b = server();
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((640 << 10, gate.clone()));
    let s = TestServer::start(b.clone());
    let client = HttpClient::new(&Default::default()).unwrap();
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    // The opening answers fill the buffer. Reading one cell makes room for the next one, which is asked for
    // after a pause (`REST`). Without a read that would depend on how fast the opening went.
    cfg.stream_buffer = 640 << 10;
    let r = SharedReader::new(&client, cfg.clone());
    r.open().unwrap();
    let mut cell = vec![0; 64 << 10];
    let (most, rest) = cell.split_at_mut((64 << 10) - 16);
    wait_for_cache(|| r.stats().bytes_received == (896 << 10) + 1);
    assert_eq!(r.read_at(0, most), Ok(most.len()));
    thread::sleep(Duration::from_millis(250));
    assert_eq!(r.read_at(most.len() as u64, rest), Ok(16));
    wait_for_cache(|| r.stats().bytes_received == (896 << 10) + 1 + b.gate_prefix as u64);
    finish(r);
    gate.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(300));
    let next = SharedReader::new(&client, cfg);
    next.open().unwrap();
    wait_for_cache(|| next.stats().warmup_bytes > 0 && next.stats().bytes_received >= 704 << 10);
    assert_eq!(s.connections(), 3);
}

#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn outage_on_reused_connections() {
    let client = HttpClient::new(&Default::default()).unwrap();
    let s = TestServer::start(small());
    finish(film(&client, &s, "first"));
    let r = film(&client, &s, "second");
    assert_eq!(s.connections(), 3);
    r.set_outage(true);
    finish(r);
    let _next = film(&client, &s, "third");
    assert_eq!(s.connections(), 6);
}

/// Every answer brings a whole cell, so their number does not matter.
#[test]
fn many_small_answers() {
    const CELL: usize = 64 << 10;
    let mut b = ServerBehavior::new(
        (0..(24 << 20) + 37)
            .map(|i: usize| ((i * 31) ^ (i >> 16)) as u8)
            .collect(),
    );
    // Not the opening, or another reader would take over.
    b.behavior.cap = Some(CELL);
    // Slower than the reader, so that it asks for more and more.
    b.rtt = Duration::from_millis(2);
    let s = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    cfg.retry = fast_retry();
    cfg.stream_buffer = 32 << 20;
    let mut out = vec![0; 256 << 10];
    // On a busy machine more connections may be tried, which ask for less at once. Start again then.
    for _ in 0..8 {
        b.seen_ranges.lock().unwrap().clear();
        let r = SharedReader::new(&HttpClient::new(&Default::default()).unwrap(), cfg.clone());
        r.open().unwrap();
        let mut pos = 0;
        while pos < b.data.len() {
            let n = r.read_at(pos as u64, &mut out).unwrap();
            assert!(n > 0 && out[..n] == b.data[pos..pos + n], "at {pos}");
            pos += n;
        }
        let ranges = b.seen_ranges.lock().unwrap();
        let mut asked = ranges
            .iter()
            .flatten()
            .filter_map(|r| parse_range_header(r, b.data.len()));
        if asked.any(|(a, b)| b - a > 65 * CELL) {
            return;
        }
    }
    panic!("no request needed more than 64 answers");
}
#[test]
fn a_missing_file_is_not_asked_for_all_the_time() {
    // The file goes away, or what is behind the server, while the film is open.
    for status in [404, 502] {
        let mut b = server();
        b.fixed_status = Some(status);
        b.fixed_status_after = 1;
        let s = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(s.url());
        cfg.own_connections = true;
        // Early requests would be refused before the file is open.
        cfg.warm_open_connection = false;
        cfg.retry = RetryPolicy {
            total_window_ms: 2000,
            ..Default::default()
        };
        let r = SharedReader::new(&HttpClient::new(&Default::default()).unwrap(), cfg);
        r.open().unwrap();
        assert!(r.read_at(4 << 20, &mut [0; 1000]).is_err());
        // Three connections, each with pauses from 250 ms on.
        let (requests, retries) = (s.requests(), r.stats().retries);
        assert!(
            requests < 50,
            "{status}: {requests} requests, {retries} retries"
        );
    }
}
#[test]
fn a_kept_connection_may_take_as_long_as_a_new_one() {
    // Cloud storage often needs one to three seconds for every request.
    let mut b = server();
    b.rtt = Duration::from_millis(1500);
    let s = TestServer::start(b);
    let client = HttpClient::new(&Default::default()).unwrap();
    let [new, kept] = [(); 2].map(|_| {
        let mut cfg = HttpConfig::new(s.url());
        cfg.own_connections = true;
        let r = SharedReader::new(&client, cfg);
        let start = Instant::now();
        r.open().unwrap();
        r.read_at(0, &mut [0; 1000]).unwrap();
        let took = start.elapsed();
        r.close();
        // The connections go back once their answers are read.
        thread::sleep(Duration::from_secs(2));
        took
    });
    assert!(
        kept < new + Duration::from_millis(300),
        "{kept:?}, new {new:?}"
    );
}
#[test]
fn a_new_file_has_not_changed() {
    // What Apache says about a file that was written less than a second ago. It takes the date in
    // If-Range only from a minute on, and sends all of the same file instead.
    let mut b = server();
    b.etag = Some("W/\"one\"".into());
    b.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    b.date = Some("Wed, 21 Oct 2015 07:28:01 GMT".into());
    b.behavior.doubts_dates = true;
    let s = TestServer::start(b.clone());
    let r = reader(&s);
    r.open().unwrap();
    let mut out = [0; 1000];
    let n = r.read_at(4 << 20, &mut out).unwrap();
    assert_eq!(&out[..n], &b.data[4 << 20..][..n]);
}

#[test]
fn a_look_does_not_wait_for_a_read() {
    let mut b = server();
    b.gate_prefix = 0;
    let gate = Arc::new(AtomicBool::new(false));
    // A jump can be asked for twice, and each gate holds one answer.
    *b.gates.lock().unwrap() = vec![(4 << 20, gate.clone()); 8];
    let s = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(s.url());
    cfg.own_connections = true;
    // Only a little is loaded ahead, so the read below has to wait.
    cfg.stream_buffer = 256 << 10;
    let r = SharedReader::new(&HttpClient::new(&Default::default()).unwrap(), cfg);
    let mut out = vec![0; 1000];
    assert_eq!(r.peek(0, &mut out), 0, "not open yet");
    r.open().unwrap();
    wait_for_cache(|| r.resident(0, 1000));
    thread::scope(|scope| {
        let waits = scope.spawn(|| r.read_at(4 << 20, &mut [0; 100]));
        wait_for_cache(|| b.gates.lock().unwrap().len() < 8);
        thread::sleep(Duration::from_millis(20));
        let start = Instant::now();
        assert_eq!(r.peek(10, &mut out), 1000);
        assert_eq!(out, b.data[10..1010]);
        assert_eq!(r.peek(4 << 20, &mut out), 0);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(!waits.is_finished());
        gate.store(true, Ordering::Release);
        assert!(waits.join().unwrap().unwrap() > 0);
    });
    r.close();
    assert_eq!(r.peek(10, &mut out), 0, "closed");
}
