// SPDX-License-Identifier: MPL-2.0
// HTTP-D60
use super::*;
pub(super) const M: usize = 1 << 20;
pub(super) const P: usize = 64 << 10;

pub(super) fn file(n: usize) -> ServerBehavior {
    let mut b = ServerBehavior::new(synthetic_data(n));
    b.keep_alive_idle = Some(Duration::from_secs(10));
    b
}
pub(super) fn config(s: &TestServer, cap: usize) -> HttpConfig {
    let mut cfg = HttpConfig::new(s.url());
    cfg.auto_sequential = true;
    cfg.reuse_open_response = false;
    cfg.warm_open_connection = false;
    cfg.prefetch_blocks = 0;
    cfg.stream_buffer = cap as u32;
    cfg.retry = fast_retry();
    cfg
}
fn start(b: &ServerBehavior, cap: usize) -> (TestServer, HttpSource) {
    let s = TestServer::start(b.clone());
    let mut src = HttpSource::open(config(&s, cap), Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    (s, src)
}
pub(super) fn read(src: &mut HttpSource, b: &ServerBehavior, mut at: usize, len: usize) {
    let end = at + len;
    let mut buf = [0; P];
    while at < end {
        let n = src.read_at(at as u64, &mut buf[..P.min(end - at)]).unwrap();
        assert_ne!(n, 0);
        assert_eq!(&buf[..n], &b.data[at..at + n]);
        at += n;
    }
}
pub(super) fn ranges(b: &ServerBehavior) -> Vec<String> {
    b.seen_ranges
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .flatten()
        .filter(|r| r.as_str() != "bytes=0-0")
        .cloned()
        .collect()
}
pub(super) fn range(at: usize, len: usize) -> String {
    format!("bytes={at}-{}", at + len - 1)
}
fn full(src: &HttpSource, n: usize) {
    wait_for_cache(|| src.stats().buffered_bytes == n as u64);
}
#[test]
fn threshold_and_resize() {
    let b = file(12 * M);
    let (s, mut src) = start(&b, 5 * M);
    full(&src, 5 * M);
    assert_eq!(ranges(&b), [range(P, 5 * M)]);
    read(&mut src, &b, P, 2 * M - 1);
    assert_eq!(s.requests(), 2);
    read(&mut src, &b, P + 2 * M - 1, 1);
    full(&src, 5 * M);
    assert_eq!(ranges(&b)[1], range(P + 5 * M, 2 * M));
    src.set_stream_buffer((3 * M) as u32);
    read(&mut src, &b, P + 2 * M, 2 * M);
    assert_eq!(s.requests(), 3);
    src.set_stream_buffer((6 * M) as u32);
    full(&src, 6 * M);
    assert_eq!(ranges(&b)[2], range(P + 7 * M, 3 * M));
}
#[test]
fn small_pieces_to_exact_eof() {
    let b = file(6 * M + P);
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s, P);
    cfg.idle_close_ms = 30;
    cfg.block_size = 8 * M as u32;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    full(&src, P);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(src.stats().idle_closes, 0);
    read(&mut src, &b, P, 6 * M);
    assert_eq!(src.read_at(b.data.len() as u64, &mut [0]).unwrap(), 0);
    let mut next = P;
    let pieces = ranges(&b);
    assert!(pieces.len() > 64);
    for r in pieces {
        let (a, z) = parse_range_header(&r, b.data.len()).unwrap();
        assert_eq!(r, range(a, z - a));
        assert_eq!(a, next);
        assert!(z - a <= P);
        next = z;
    }
    assert_eq!(next, b.data.len());
    let st = src.stats();
    assert_eq!((st.reconnects, st.retries, st.idle_closes), (0, 0, 0));
    assert_eq!(s.connections(), 1);
}
#[test]
fn skip_reuses_data_connection() {
    for warm in [false, true] {
        let mut b = file(12 * M);
        let body = Arc::new(AtomicBool::new(false));
        b.gates.lock().unwrap().push((P, body.clone()));
        b.before_headers = Some((6 * M, Arc::new(AtomicBool::new(false))));
        let s = TestServer::start(b.clone());
        let mut cfg = config(&s, M);
        cfg.warm_open_connection = warm;
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        src.hint(TransportHint::Sequential);
        full(&src, 123);
        wait_for_cache(|| src.stats().warmup_bytes == u64::from(warm));
        body.store(true, Ordering::Release);
        full(&src, M);
        assert_eq!(src.stats().warmup_requests, u64::from(warm));
        let count = s.connections();
        assert_eq!(count, 1 + u64::from(warm));
        jump(&mut src, &b, &s, M);
        wait_for_cache(|| src.stats().warmup_bytes == 2 * u64::from(warm));
        let trace = b.connection_ranges.lock().unwrap().clone();
        let id = |r: String| trace.iter().find(|(_, req)| *req == r).unwrap().0;
        let used = id(range(6 * M, M));
        assert_eq!(used, id(range(P, M)));
        assert_eq!(s.connections(), count);
        assert_eq!(src.stats().warmup_requests, 2 * u64::from(warm));
    }
}
#[test]
fn forward_demand_and_parked_limit() {
    let b = file(24 * M);
    let (_s, mut src) = start(&b, 6 * M);
    full(&src, 6 * M);
    read(&mut src, &b, P, M);
    read(&mut src, &b, P + 6 * M + P, 1);
    assert_eq!(ranges(&b)[1], range(P + 6 * M, M));
    full(&src, 6 * M);
    read(&mut src, &b, 12 * M, 1);
    full(&src, 10 * M);
    assert_eq!(ranges(&b)[2], range(12 * M, 6 * M));
    read(&mut src, &b, P + M, 2 * M);
    full(&src, 6 * M);
    assert_eq!(ranges(&b)[3], range(P + 7 * M, 2 * M));
}
#[test]
fn resize_open_piece() {
    let b = file(8 * M);
    let g = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((P, g.clone()));
    let (_s, src) = start(&b, 3 * M);
    full(&src, 123);
    src.set_stream_buffer(M as u32);
    g.store(true, Ordering::Release);
    full(&src, M);
    src.set_stream_buffer((6 * M) as u32);
    full(&src, 6 * M);
    assert_eq!(ranges(&b), [range(P, 3 * M), range(P + 3 * M, 3 * M)]);
}
#[test]
fn caps_drops_and_unknown_size() {
    for kind in ["cap", "drop", "unknown"] {
        let mut b = file(8 * P + 123);
        b.unknown_total = kind == "unknown";
        if kind == "cap" {
            b.range_cap = Some(P);
        }
        b.drop_after_bytes = Some(123);
        let s = TestServer::start(b.clone());
        let mut src = HttpSource::open(config(&s, 3 * P), Mode::Auto).unwrap();
        if kind == "drop" {
            b.drop_times.store(1, Ordering::Release);
        }
        src.hint(TransportHint::Sequential);
        read(&mut src, &b, P, b.data.len() - P);
        assert_eq!(src.read_at(b.data.len() as u64, &mut [0]).unwrap(), 0);
        assert_eq!(src.size(), Some(b.data.len() as u64));
        let rs = ranges(&b);
        assert_eq!(rs[0], range(P, 3 * P));
        assert!(rs.iter().all(|r| !r.ends_with('-')));
        if kind == "drop" {
            assert!(rs[1].starts_with(&format!("bytes={}-", P + 123)));
            assert_eq!(src.stats().reconnects, 1);
        }
        if kind == "cap" {
            assert!(src.stats().reconnects > 0);
        }
    }
}
#[test]
fn changed_later_piece() {
    let mut b = file(5 * M);
    b.etag = Some("\"old\"".into());
    b.etag_v2 = Some("\"new\"".into());
    b.etag_change_after = Some(2);
    let (_s, mut src) = start(&b, P);
    read(&mut src, &b, P, P);
    assert!(src.read_at((2 * P) as u64, &mut [0]).is_err());
    assert_eq!(
        src.monitor().last_error(),
        Some(HttpErrorKind::SourceChanged)
    );
}
#[test]
fn refresh_later_piece() {
    let b = file(5 * M);
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s, P);
    let auth = Arc::new(TestAuth {
        token: Default::default(),
        refresh_calls: AtomicUsize::new(0),
        allow_refresh: AtomicBool::new(true),
        refresh_delay: Duration::ZERO,
    });
    cfg.auth = Some(auth.clone());
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    full(&src, P);
    *b.required_auth.lock().unwrap() = Some("Bearer fresh-1".into());
    read(&mut src, &b, P, 2 * P);
    assert_eq!(auth.refresh_calls.load(Ordering::Acquire), 1);
}

#[test]
fn opening_handoff() {
    let b = file(8 * M);
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s, 2 * M);
    cfg.reuse_open_response = true;
    cfg.warm_open_connection = true;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    wait_for_cache(|| src.stats().warmup_bytes == 1);
    src.hint(TransportHint::Sequential);
    full(&src, 2 * M);
    wait_for_cache(|| src.stats().warmup_bytes == 2);
    assert_eq!(s.requests(), 4);
    assert_eq!(src.stats().warmup_requests, 2);
    assert_eq!(
        b.connection_ranges
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, r)| r != "bytes=0-0")
            .map(|(_, r)| r.clone())
            .collect::<Vec<_>>(),
        [range(0, 10 * P), range(10 * P, 23 * P)]
    );
    assert_eq!(src.stats().reconnects, 0);
}

#[test]
fn idle_close_only_inside_piece() {
    let b = file(8 * M);
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((P, gate.clone()));
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s, 3 * M);
    cfg.idle_close_ms = 50;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    full(&src, 123);
    src.set_stream_buffer(M as u32);
    gate.store(true, Ordering::Release);
    wait_for_cache(|| src.stats().idle_closes == 1);
    assert_eq!(s.requests(), 2);
    read(&mut src, &b, P, M / 2);
    full(&src, M);
    assert_eq!(ranges(&b)[1], range(P + M, M / 2));
    assert_eq!(src.stats().idle_closes, 1);
}

#[test]
fn remaining_bytes_lower_the_threshold() {
    let b = file(P + M + 123);
    let (s, mut src) = start(&b, M);
    full(&src, M);
    read(&mut src, &b, P, 122);
    assert_eq!(s.requests(), 2);
    read(&mut src, &b, P + 122, 1);
    full(&src, M);
    assert_eq!(ranges(&b), [range(P, M), range(P + M, 123)]);
    read(&mut src, &b, P + 123, M);
    assert_eq!(src.read_at(b.data.len() as u64, &mut [0]).unwrap(), 0);
    assert_eq!(s.requests(), 3);
    assert_eq!(src.stats().reconnects, 0);
}

#[test]
fn skip_after_probe_remainder() {
    let mut b = file(8 * M);
    b.before_headers = Some((4 * M, Arc::new(AtomicBool::new(false))));
    let release = Arc::new(AtomicBool::new(false));
    b.warm_gate = Some(release.clone());
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s, 9 * P);
    cfg.reuse_open_response = true;
    cfg.warm_open_connection = true;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    release.store(true, Ordering::Release);
    wait_for_cache(|| src.stats().warmup_bytes == 1);
    src.hint(TransportHint::Sequential);
    full(&src, 9 * P);
    assert_eq!(src.stats().warmup_requests, 1);
    assert_eq!(s.requests(), 2);
    assert_eq!(s.connections(), 2);
    jump(&mut src, &b, &s, 9 * P);
    wait_for_cache(|| src.stats().warmup_bytes == 2);
    assert_eq!(src.stats().warmup_requests, 2);
    let trace = b.connection_ranges.lock().unwrap().clone();
    let id = |range: String| trace.iter().find(|(_, r)| r == &range).unwrap().0;
    assert_eq!(id(range(0, 10 * P)), id(range(4 * M, 9 * P)));
}

// Count the jump before its response headers can trigger a replacement spare.
fn jump(src: &mut HttpSource, b: &ServerBehavior, server: &TestServer, cap: usize) {
    let (at, release) = b.before_headers.as_ref().unwrap();
    let expected = range(*at, cap);
    let before = server.connections();
    thread::scope(|scope| {
        let t = scope.spawn(|| read(src, b, *at, 1));
        wait_for_cache(|| ranges(b).contains(&expected));
        let accepted = server.connections();
        release.store(true, Ordering::Release);
        t.join().unwrap();
        assert_eq!(accepted, before);
    });
}

#[test]
fn jump_during_direct_response_reuses_spare() {
    let mut b = file(24 * M);
    let body = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((3 * M, body.clone()));
    b.before_headers = Some((9 * M, Arc::new(AtomicBool::new(false))));
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s, M);
    cfg.warm_open_connection = true;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    read(&mut src, &b, 3 * M, 1);
    full(&src, 122);
    wait_for_cache(|| src.stats().warmup_bytes == 1);
    assert_eq!(s.connections(), 2);
    jump(&mut src, &b, &s, M);
    body.store(true, Ordering::Release);
    wait_for_cache(|| src.stats().warmup_bytes == 2);
    assert_eq!(src.stats().warmup_requests, 2);
    let trace = b.connection_ranges.lock().unwrap().clone();
    let warm: Vec<_> = trace.iter().filter(|(_, r)| r == "bytes=0-0").collect();
    assert_eq!(warm.len(), 2);
    assert_eq!(
        warm[0].0,
        trace.iter().find(|(_, r)| *r == range(9 * M, M)).unwrap().0
    );
}

// HTTP-D61. Finish the spare before the data connection becomes idle.
#[test]
fn refill_connection_choice() {
    for cap in [4 * M, 4 * M - 1] {
        let b = file(10 * M);
        let body = Arc::new(AtomicBool::new(false));
        b.gates.lock().unwrap().push((P, body.clone()));
        let s = TestServer::start(b.clone());
        let mut cfg = config(&s, cap);
        cfg.warm_open_connection = true;
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        src.hint(TransportHint::Sequential);
        wait_for_cache(|| src.stats().warmup_bytes == 1);
        body.store(true, Ordering::Release);
        full(&src, cap);
        read(&mut src, &b, P, 2 * M);
        full(&src, cap);
        let trace = b.connection_ranges.lock().unwrap().clone();
        let id = |r: String| trace.iter().find(|(_, v)| *v == r).unwrap().0;
        let data = id(range(P, cap));
        let spare = id("bytes=0-0".into());
        assert_ne!(data, spare);
        assert_eq!(
            id(range(P + cap, 2 * M)),
            if cap == 4 * M { spare } else { data }
        );
        assert_eq!(s.connections(), 2);
    }
}

// HTTP-D61: a reader is waiting past the buffered end, however full the buffer is.
#[test]
fn awaited_refill_uses_the_data_connection() {
    let b = file(16 * M);
    let body = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((P, body.clone()));
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s, 6 * M);
    cfg.warm_open_connection = true;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    wait_for_cache(|| src.stats().warmup_bytes == 1);
    body.store(true, Ordering::Release);
    full(&src, 6 * M);
    read(&mut src, &b, P, M);
    read(&mut src, &b, P + 6 * M + P, 1);
    let trace = b.connection_ranges.lock().unwrap().clone();
    let id = |r: String| trace.iter().find(|(_, v)| *v == r).unwrap().0;
    let data = id(range(P, 6 * M));
    assert_ne!(data, id("bytes=0-0".into()));
    assert_eq!(id(range(P + 6 * M, M)), data);
    assert_eq!(s.connections(), 2);
}

#[test]
fn aborted_stream_is_not_reused() {
    let b = file(12 * M);
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((P, gate.clone()));
    let (s, mut src) = start(&b, M);
    full(&src, 123);
    read(&mut src, &b, 6 * M, 1);
    gate.store(true, Ordering::Release);
    assert_eq!(s.connections(), 2);
    let trace = b.connection_ranges.lock().unwrap().clone();
    assert_ne!(trace[1].0, trace[2].0);
}

#[test]
fn hls_segments_share_client() {
    let b = file(P);
    let s = TestServer::start(b.clone());
    let client = HttpClient::new(&Default::default()).unwrap();
    for i in 0..4 {
        let cfg = HttpConfig::new(format!("{}/segment-{i}.ts", s.url()));
        let mut src = HttpSource::open_with_client(&client, cfg, Mode::Progressive).unwrap();
        read(&mut src, &b, 0, P);
        assert_eq!(src.read_at(P as u64, &mut [0]).unwrap(), 0);
    }
    assert_eq!(s.requests(), 4);
    assert_eq!(s.connections(), 1);
}
