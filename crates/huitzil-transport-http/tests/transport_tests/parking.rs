// SPDX-License-Identifier: MPL-2.0
// HTTP-D59
use super::bounded::range;
use super::*;
use huitzil_transport_http::SharedReader;
use std::sync::Mutex;
const M: usize = 1 << 20;
const START: usize = M / 4;
const FAR: usize = 26 * M;

#[derive(Default)]
pub(super) struct Traffic {
    pub gated: Mutex<Option<TcpStream>>,
    pub sent: AtomicUsize,
    closed: AtomicBool,
}
impl Traffic {
    pub fn observe(&self, range: Option<&str>) {
        if range.is_some_and(|r| r.starts_with(&format!("bytes={FAR}-")))
            && let Some(old) = self.gated.lock().unwrap().take()
        {
            old.set_nonblocking(true).unwrap();
            let closed = match old.peek(&mut [0]) {
                Ok(n) => n == 0,
                Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
            };
            self.closed.store(closed, Ordering::Release);
        }
    }
}

struct File {
    server: TestServer,
    b: ServerBehavior,
    r: Arc<SharedReader>,
}
impl File {
    fn new(cap: usize, gate: Option<Arc<AtomicBool>>) -> Self {
        let initial = if gate.is_some() { 123 } else { cap };
        let mut data = vec![0; 32 * M];
        for (i, page) in data.chunks_mut(4096).enumerate() {
            page.fill((i ^ (i >> 8)) as u8);
            page[..8].copy_from_slice(&(i as u64).to_le_bytes());
        }
        let mut b = ServerBehavior::new(data);
        b.parking = Some(Default::default());
        b.etag = Some("\"version\"".into());
        if let Some(g) = gate {
            b.gates.lock().unwrap().push((START, g));
        }
        let server = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(server.url());
        cfg.stream_buffer = cap as u32;
        cfg.block_size = 256 * 1024;
        cfg.prefetch_blocks = 0;
        cfg.reuse_open_response = false;
        cfg.warm_open_connection = false;
        cfg.retry = fast_retry();
        let r = Arc::new(SharedReader::new(
            &HttpClient::new(&Default::default()).unwrap(),
            cfg,
        ));
        r.open().unwrap();
        let f = Self { server, b, r };
        f.read(0, START);
        f.full(initial);
        f
    }
    fn full(&self, n: usize) {
        wait_for_cache(|| self.r.stats().buffered_bytes == n as u64);
    }
    fn read(&self, mut pos: usize, len: usize) {
        let end = pos + len;
        let mut out = [0; 65536];
        while pos < end {
            let n = self
                .r
                .read_at(pos as u64, &mut out[..65536.min(end - pos)])
                .unwrap();
            assert!(n > 0);
            assert_eq!(&out[..n], &self.b.data[pos..pos + n]);
            pos += n;
        }
    }
    fn ranges(&self) -> Vec<String> {
        self.b
            .seen_ranges
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .filter(|s| parse_range_header(s, self.b.data.len()).is_some_and(|(at, _)| at >= START))
            .cloned()
            .collect()
    }
}
#[test]
fn closes_stalled_stream_before_direct_range() {
    let gate = Arc::new(AtomicBool::new(false));
    let f = File::new(4 * M, Some(gate.clone()));
    let before = f.server.requests();
    f.read(FAR, 1);
    gate.store(true, Ordering::Release);
    assert_eq!(f.server.requests(), before + 1);
    assert_eq!(f.ranges().last(), Some(&range(FAR, 4 * M)));
    assert!(f.b.parking.as_ref().unwrap().closed.load(Ordering::Acquire));
}
#[test]
fn forward_and_back() {
    let f = File::new(4 * M, None);
    let before = f.server.requests();
    for i in 0..8 {
        f.read(START + 2 * M + i * 4096, 4096);
        f.read(START + i * 4096, 4096);
    }
    f.full(4 * M - 8 * 4096);
    let got = f.r.stats().bytes_received;
    f.read(START + 2 * M, M / 4 - 1);
    assert_eq!(f.r.stats().bytes_received, got);
    f.read(START + 2 * M + M / 4 - 1, 1);
    f.full(4 * M);
    assert!(f.r.stats().bytes_received >= got + 2 * M as u64);
    assert_eq!(f.server.requests(), before + 1);
}
#[test]
fn repeated_short_visits() {
    let f = File::new(12 * M, None);
    for i in 0..4 {
        f.read(FAR + i * M, 48 * 1024);
        for j in 0..2 {
            f.read(START + i * 4 * M + j * 2 * M, 2 * M);
            f.full(12 * M);
        }
    }
    let mut next = START;
    for (start, end) in f
        .ranges()
        .iter()
        .filter_map(|r| parse_range_header(r, f.b.data.len()))
        .filter(|&(p, _)| !p.is_multiple_of(M))
    {
        assert_eq!(start, next);
        next = end;
    }
    assert_eq!(next, START + 28 * M);
    assert_eq!(*f.b.seen_if_range.lock().unwrap(), f.b.etag);
    let sent = f.b.parking.as_ref().unwrap().sent.load(Ordering::Relaxed);
    assert!(
        sent <= START + 16 * M + 12 * M + 4 * (8 * M + 48 * 1024),
        "{sent}"
    );
}
#[test]
fn third_place_cache_and_resize() {
    let f = File::new(8 * M, None);
    let before = f.server.requests();
    f.read(0, 128);
    assert_eq!(before, f.server.requests());
    f.read(FAR, 1);
    f.full(12 * M);
    f.r.set_stream_buffer((3 * M) as u32);
    assert!(f.r.stats().buffered_bytes <= 7 * M as u64);
    f.read(16 * M, 1);
    let requests = f.server.requests();
    f.read(START, 128);
    assert_eq!(requests, f.server.requests());
    assert_eq!(requests, before + 2);
}
#[test]
fn sustained_jump_releases_parked_bytes() {
    let f = File::new(8 * M, None);
    f.read(FAR, M - 1);
    f.full(12 * M);
    f.read(FAR + M - 1, 1);
    assert!(f.r.stats().buffered_bytes <= 8 * M as u64);
    f.full(5 * M);
    assert_eq!(f.r.stats().interrupted_bytes, 0);
}
#[test]
fn close_during_jump() {
    let f = File::new(4 * M, None);
    let gate = Arc::new(AtomicBool::new(false));
    f.b.gates.lock().unwrap().push((FAR, gate.clone()));
    f.read(FAR, 123);
    let r = f.r.clone();
    let t = thread::spawn(move || r.read_at((FAR + 123) as u64, &mut [0]));
    wait_for_cache(|| f.r.stats().buffered_bytes == 4 * M as u64);
    let now = Instant::now();
    f.r.close();
    assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
    assert!(now.elapsed() < Duration::from_millis(100));
    assert_eq!(f.r.stats().buffered_bytes, 0);
    gate.store(true, Ordering::Release);
}
#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn outage_and_login() {
    let f = File::new(4 * M, None);
    f.r.set_outage(true);
    assert!(f.r.read_at(FAR as u64, &mut [0]).is_err());
    f.read(START, 1);
    f.r.set_outage(false);
    let weak = Arc::downgrade(&f.r);
    f.r.on_login(Duration::from_secs(2), move |_| {
        weak.upgrade()
            .unwrap()
            .set_headers(vec![("Authorization".into(), "new".into())]);
    });
    *f.b.required_auth.lock().unwrap() = Some("new".into());
    f.read(FAR, 48 * 1024);
    f.read(START + 1, 5 * M);
    assert_eq!(
        f.b.seen_auths.lock().unwrap().last().unwrap().as_deref(),
        Some("new")
    );
}
#[test]
fn mixed_reads() {
    let f = File::new(3 * M, None);
    for mut seed in [53u32, 104729] {
        let mut pos = START;
        for _ in 0..80 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            match seed >> 29 {
                0 => pos = START + seed as usize % (16 * M),
                1 => f.read(FAR + seed as usize % M, 49152),
                2 => f.read(pos + M + 123, 8191),
                _ => {}
            }
            let len = seed as usize % 131072 + 1;
            f.read(pos, len);
            pos += len;
        }
    }
}

fn automatic(server: &TestServer, warm: bool) -> HttpSource {
    let mut cfg = HttpConfig::new(server.url());
    cfg.auto_sequential = true;
    cfg.reuse_open_response = false;
    cfg.stream_buffer = M as u32;
    cfg.warm_open_connection = warm;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    wait_for_cache(|| src.stats().buffered_bytes == M as u64);
    src
}

#[test]
fn source_change_discards_both_buffers_and_cache() {
    let mut b = ServerBehavior::new(vec![0; 8 * M]);
    b.etag = Some("\"before\"".into());
    b.etag_v2 = Some("\"after\"".into());
    b.etag_change_after = Some(2);
    let server = TestServer::start(b);
    let mut src = automatic(&server, false);
    assert!(src.read_at(4 * M as u64, &mut [0]).is_err());
    assert_eq!(
        src.monitor().last_error(),
        Some(HttpErrorKind::SourceChanged)
    );
    assert_eq!(src.stats().buffered_bytes, 0);
    assert_eq!(src.stats().cached_bytes, 0);
}

#[test]
fn interrupt_drops_both_and_jumps_share_one_warmup() {
    let mut b = ServerBehavior::new(vec![0; 12 * M]);
    let gate = Arc::new(AtomicBool::new(false));
    b.warm_gate = Some(gate.clone());
    let server = TestServer::scripted(b.clone());
    let mut src = automatic(&server, true);
    wait_for_cache(|| !b.warm_auth.lock().unwrap().is_empty());
    for pos in [4, 6, 8] {
        assert_eq!(src.read_at(pos * M as u64, &mut [0]).unwrap(), 1);
        wait_for_cache(|| src.stats().buffered_bytes == (2 * M - 1) as u64);
    }
    gate.store(true, Ordering::Release);
    wait_for_cache(|| src.stats().warmup_bytes == 1);
    assert_eq!(src.stats().warmup_requests, 1);
    src.interrupter().interrupt();
    assert!(matches!(
        src.read_at(0, &mut [0]),
        Err(IoError::Interrupted)
    ));
    assert_eq!(src.stats().buffered_bytes, 0);
}

#[test]
fn short_visit_at_buffer_end_preserves_prefix() {
    let f = File::new(4 * M, None);
    f.read(START + 4 * M - 1024, 2048);
    let requests = f.server.requests();
    f.read(START, 128);
    assert_eq!(requests, f.server.requests());
}

#[test]
fn refill_does_not_block_buffered_reads() {
    let f = File::new(4 * M, None);
    f.read(FAR, 10);
    let gate = Arc::new(AtomicBool::new(false));
    f.b.gates
        .lock()
        .unwrap()
        .push((START + 4 * M, gate.clone()));
    f.read(START, 2 * M - 1);
    assert_eq!(f.r.stats().reconnects, 0);
    f.read(START + 2 * M - 1, 1);
    wait_for_cache(|| f.b.gates.lock().unwrap().is_empty());
    f.read(START + 2 * M, M);
    gate.store(true, Ordering::Release);
    f.full(3 * M);
    assert_eq!(f.r.stats().reconnects, 1);
}

#[test]
fn jump_cancels_speculation_but_keeps_pin() {
    for pin in [false, true] {
        let mut b = ServerBehavior::new(vec![0; 12 * M]);
        let gate = Arc::new(AtomicBool::new(false));
        let traffic = Arc::new(Traffic::default());
        b.parking = Some(traffic.clone());
        b.gates.lock().unwrap().push((4 * M, gate.clone()));
        let server = TestServer::start(b.clone());
        let mut src = automatic(&server, false);
        let offset = 4 * M as u64;
        src.hint(if pin {
            TransportHint::IndexAt { offset, len: 65536 }
        } else {
            TransportHint::WillRead {
                offset,
                len: 65536,
                priority: HintPriority::Now,
            }
        });
        wait_for_cache(|| traffic.gated.lock().unwrap().is_some());
        let socket = traffic.gated.lock().unwrap().take().unwrap();
        assert_eq!(src.read_at(8 * M as u64, &mut [0]).unwrap(), 1);
        if !pin {
            socket.set_nonblocking(true).unwrap();
            // Closed with a reset if something was still unread. Windows says so each time, and only here.
            wait_for_cache(|| match socket.peek(&mut [0]) {
                Ok(n) => n == 0,
                Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
            });
        }
        gate.store(true, Ordering::Release);
        if pin {
            wait_for_cache(|| src.stats().cached_bytes > 65536);
            let count = server.requests();
            assert_eq!(src.read_at(offset, &mut [0]).unwrap(), 1);
            assert_eq!(server.requests(), count);
        }
    }
}

const CHUNK: usize = 64 * 1024;
const GAP: usize = 32 * 1024;

#[test]
fn gaps_count_only_returned_bytes_after_jump() {
    let f = File::new(8 * M, None);
    f.read(FAR, CHUNK);
    f.full(12 * M);
    for i in 1..16 {
        f.read(FAR + i * (CHUNK + GAP), CHUNK - usize::from(i == 15));
    }
    f.full(12 * M);
    f.read(FAR + 15 * (CHUNK + GAP) + CHUNK - 1, 1);
    assert!(f.r.stats().buffered_bytes <= 8 * M as u64);
}

// The server withholds the requested byte until the action runs.
fn during_gap<T: Send>(read: impl FnOnce() -> T + Send, action: impl FnOnce()) -> T {
    thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let t = scope.spawn(move || {
            tx.send(()).unwrap();
            let result = read();
            tx.send(()).unwrap();
            result
        });
        rx.recv().unwrap();
        let blocked = rx.recv_timeout(Duration::from_millis(100)).is_err();
        action();
        let result = t.join().unwrap();
        assert!(blocked, "gap read completed while the stream was gated");
        result
    })
}

#[test]
fn gaps_with_empty_buffer() {
    let gate = Arc::new(AtomicBool::new(false));
    let f = File::new(2 * M, Some(gate.clone()));
    let before = f.server.requests();
    let mut socket =
        f.b.parking
            .as_ref()
            .unwrap()
            .gated
            .lock()
            .unwrap()
            .take()
            .unwrap();
    socket
        .write_all(&f.b.data[START + 123..START + CHUNK])
        .unwrap();
    f.read(START, CHUNK);
    let mut end = START + CHUNK;
    for _ in 0..5 {
        let next = end + GAP + CHUNK;
        during_gap(
            || f.read(end + GAP, CHUNK),
            || {
                socket.write_all(&f.b.data[end..next]).unwrap();
            },
        );
        end = next;
    }
    assert_eq!(f.server.requests(), before);
    f.r.close();
    gate.store(true, Ordering::Release);
}

#[test]
fn gaps_across_full_buffers() {
    let f = File::new(M, None);
    let before = f.server.requests();
    for i in 0..40 {
        f.read(START + i * (CHUNK + GAP), CHUNK);
    }
    assert!(f.server.requests() > before);
    let mut next = START;
    for r in f.ranges() {
        let (at, end) = parse_range_header(&r, f.b.data.len()).unwrap();
        assert_eq!(at, next);
        next = end;
    }
    assert_eq!(f.r.stats().reconnects, 0);
    assert!(f.r.stats().bytes_received > (START + 3 * M) as u64);
}

const AHEAD: usize = START + 123 + 100 * 1024;

#[test]
fn wait_past_end_keeps_prefix() {
    let gate = Arc::new(AtomicBool::new(false));
    let f = File::new(M, Some(gate.clone()));
    let before = f.r.stats();
    during_gap(|| f.read(AHEAD, 1), || gate.store(true, Ordering::Release));
    f.read(START, 123);
    assert_eq!(f.server.requests(), before.requests);
    assert_eq!(f.r.stats().waited_reads, before.waited_reads + 1);
}

#[test]
fn gap_wait_close() {
    let gate = Arc::new(AtomicBool::new(false));
    let f = File::new(M, Some(gate.clone()));
    let result = during_gap(|| f.r.read_at(AHEAD as u64, &mut [0]), || f.r.close());
    gate.store(true, Ordering::Release);
    assert_eq!(result, Err(HttpErrorKind::Aborted));
}

fn gated_source(mut b: ServerBehavior) -> (TestServer, HttpSource, Arc<AtomicBool>) {
    b.unknown_total = true;
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((CHUNK, gate.clone()));
    let server = TestServer::start(b);
    let mut cfg = HttpConfig::new(server.url());
    cfg.auto_sequential = true;
    cfg.reuse_open_response = false;
    cfg.warm_open_connection = false;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    wait_for_cache(|| src.stats().buffered_bytes == 123);
    (server, src, gate)
}

#[test]
fn gap_wait_eof() {
    let (server, mut src, gate) = gated_source(ServerBehavior::new(vec![0; 2 * CHUNK]));
    let result = during_gap(
        || src.read_at((3 * CHUNK) as u64, &mut [0]),
        || gate.store(true, Ordering::Release),
    );
    assert_eq!(result.unwrap(), 0);
    assert_eq!(server.requests(), 3); // Unknown size needs a final 416.
}

#[test]
fn gap_wait_interrupt() {
    let (_server, mut src, gate) = gated_source(ServerBehavior::new(vec![0; 4 * M]));
    let interrupt = src.interrupter();
    let result = during_gap(
        || src.read_at((CHUNK + 100 * 1024) as u64, &mut [0]),
        || interrupt.interrupt(),
    );
    gate.store(true, Ordering::Release);
    assert!(matches!(result, Err(IoError::Interrupted)));
    assert_eq!(src.stats().buffered_bytes, 0);
}

#[test]
fn gap_wait_shrink() {
    let gate = Arc::new(AtomicBool::new(false));
    let f = File::new(M, Some(gate.clone()));
    let before = f.r.stats();
    during_gap(
        || f.read(AHEAD, 1),
        || f.r.set_stream_buffer((AHEAD - START) as u32),
    );
    gate.store(true, Ordering::Release);
    assert_eq!(f.server.requests(), before.requests + 1);
    assert_eq!(f.r.stats().waited_reads, before.waited_reads + 1);
}

#[test]
fn gap_wait_error() {
    let gate = Arc::new(AtomicBool::new(false));
    let f = File::new(M, Some(gate.clone()));
    let result = during_gap(
        || f.r.read_at(AHEAD as u64, &mut [0]),
        || {
            *f.b.required_auth.lock().unwrap() = Some("changed".into());
            f.b.parking
                .as_ref()
                .unwrap()
                .gated
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .shutdown(Shutdown::Both)
                .unwrap();
        },
    );
    gate.store(true, Ordering::Release);
    assert_eq!(result, Err(HttpErrorKind::Unauthorized));
}

#[test]
fn gap_starts_deferred_refill() {
    let f = File::new(4 * M, None);
    f.read(FAR, 1);
    f.read(START, M);
    assert_eq!(f.r.stats().reconnects, 0);
    f.read(START + 4 * M + GAP, CHUNK);
    assert_eq!(f.r.stats().reconnects, 1);
    assert_eq!(f.ranges().last(), Some(&range(START + 4 * M, M)));
    f.read(START + M, CHUNK);
}

#[test]
fn gap_limit_and_parked_capacity() {
    let gate = Arc::new(AtomicBool::new(false));
    let f = File::new(8 * M, Some(gate.clone()));
    let before = f.server.requests();
    during_gap(
        || f.read(START + 123 + M, 1),
        || gate.store(true, Ordering::Release),
    );
    assert_eq!(f.server.requests(), before);
    f.full(8 * M);
    f.read(FAR, 1);
    f.full(12 * M);
    // The byte just outside the limited stream cannot arrive until a jump.
    f.read(FAR + 1 + 4 * M, 1);
    assert_eq!(f.server.requests(), before + 2);
}
