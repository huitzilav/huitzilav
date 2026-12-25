// SPDX-License-Identifier: MPL-2.0
// HTTP-D48
use super::bounded::range;
use super::*;
use huitzil_transport_http::SharedReader;
const M: usize = 1 << 20;
const PAGE: usize = 64 << 10;
const TARGET: usize = 3 * M + 31;

fn config(s: &TestServer) -> HttpConfig {
    let mut cfg = HttpConfig::new(s.url());
    cfg.auto_sequential = true;
    cfg.warm_open_connection = false;
    cfg.reuse_open_response = false;
    cfg.prefetch_blocks = 0;
    cfg.block_size = PAGE as u32;
    cfg.stream_buffer = PAGE as u32;
    cfg.retry = fast_retry();
    cfg
}
fn ranges(b: &ServerBehavior) -> Vec<String> {
    b.seen_ranges
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .flatten()
        .cloned()
        .collect()
}
fn read(src: &mut HttpSource, mut pos: usize, len: usize) {
    let end = pos + len;
    let mut buf = [0; PAGE];
    while pos < end {
        let n = src
            .read_at(pos as u64, &mut buf[..PAGE.min(end - pos)])
            .unwrap();
        assert!(n > 0);
        pos += n;
    }
}
fn open(b: &ServerBehavior) -> (TestServer, HttpSource) {
    let s = TestServer::start(b.clone());
    let src = HttpSource::open(config(&s), Mode::Auto).unwrap();
    (s, src)
}
#[test]
fn first_far_read() {
    let mut data = vec![0; 24 * M];
    data[TARGET] = 77;
    let b = ServerBehavior::new(data);
    let (_s, mut src) = open(&b);
    let mut out = [0];
    assert_eq!(src.read_at(TARGET as u64, &mut out).unwrap(), 1);
    assert_eq!(out, [77]);
    assert_eq!(ranges(&b), [range(TARGET, PAGE)]);
}
#[test]
fn boundaries() {
    for (first, offset, direct) in [
        (0, M, false),
        (0, M + 1, true),
        (0, 8 * M - 1, true),
        (0, 8 * M, false),
        (0, 8 * M + 1, false),
        (8 * M, 7 * M + 1, false),
        (8 * M, 7 * M, true),
        (10 * M, 4 * M, true),
    ] {
        let b = ServerBehavior::new(vec![0; 24 * M]);
        let (_s, mut src) = open(&b);
        if first != 0 {
            read(&mut src, first, 1);
        }
        let cached = src.stats().cached_bytes;
        read(&mut src, offset, 1);
        assert_eq!(
            src.stats().cached_bytes == cached,
            direct,
            "offset {offset}"
        );
    }
}
#[test]
fn threshold_including_tail_and_small_file() {
    for (size, start) in [(24 * M, 0), (24 * M, 8 * M), (8 * M, 3 * M)] {
        let b = ServerBehavior::new(vec![0; size]);
        let (_s, mut src) = open(&b);
        read(&mut src, start, 4 * PAGE - 1);
        assert_eq!(src.stats().buffered_bytes, 0);
        read(&mut src, start + 4 * PAGE - 1, 1);
        wait_for_cache(|| src.stats().buffered_bytes > 0);
        assert_eq!(ranges(&b).last(), Some(&range(start + 4 * PAGE, PAGE)));
    }
}
#[test]
fn unknown_size_and_hinted_keep_blocks() {
    for auto in [false, true] {
        let mut b = ServerBehavior::new(vec![0; 24 * M]);
        b.unknown_total = auto;
        let s = TestServer::start(b.clone());
        let mut cfg = config(&s);
        cfg.auto_sequential = auto;
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        read(&mut src, TARGET, 1);
        read(&mut src, 5 * M, 1);
        assert_eq!(
            ranges(&b),
            [
                format!("bytes={}-{}", 3 * M, 3 * M + PAGE - 1),
                format!("bytes={}-{}", 5 * M, 5 * M + PAGE - 1)
            ]
        );
    }
}
#[test]
fn cached_index_and_opening_remainder() {
    let b = ServerBehavior::new(vec![0; 24 * M]);
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s);
    cfg.reuse_open_response = true;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::IndexAt {
        offset: 3 * M as u64,
        len: 1,
    });
    wait_for_cache(|| src.stats().cached_bytes > PAGE as u64);
    read(&mut src, TARGET, 1);
    read(&mut src, 3 * PAGE + 1, 1);
    read(&mut src, TARGET, 1);
    assert_eq!(s.requests(), 2);
}
#[test]
fn joins_inflight_index() {
    let b = ServerBehavior::new(vec![0; 24 * M]);
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((3 * M, gate.clone()));
    let (s, mut src) = open(&b);
    src.hint(TransportHint::IndexAt {
        offset: 3 * M as u64,
        len: 1,
    });
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let t = scope.spawn(move || {
            read(&mut src, TARGET, 1);
            tx.send(()).unwrap();
        });
        let blocked = rx.recv_timeout(Duration::from_millis(100)).is_err();
        gate.store(true, Ordering::Release);
        t.join().unwrap();
        assert!(blocked);
    });
    assert_eq!(s.requests(), 2);
}
#[test]
fn retry_resumes_at_first_missing_byte() {
    let mut b = ServerBehavior::new(vec![0; 24 * M]);
    b.drop_after_bytes = Some(123);
    let (_s, mut src) = open(&b);
    b.drop_times.store(1, Ordering::Release);
    read(&mut src, TARGET, 124);
    let rs = ranges(&b);
    assert_eq!(rs.len(), 2);
    assert_eq!(rs[0], range(TARGET, PAGE));
    assert!(rs[1].starts_with(&format!("bytes={}-", TARGET + 123)));
    assert!(!rs[1].ends_with('-'));
    assert_eq!(src.stats().reconnects, 1);
}
#[test]
fn changed_file_clears_probe() {
    let mut b = ServerBehavior::new(vec![0; 24 * M]);
    b.etag = Some("\"one\"".into());
    b.etag_v2 = Some("\"two\"".into());
    b.etag_change_after = Some(1);
    let (_s, mut src) = open(&b);
    assert!(src.read_at(TARGET as u64, &mut [0]).is_err());
    assert_eq!(
        src.monitor().last_error(),
        Some(HttpErrorKind::SourceChanged)
    );
    assert_eq!(src.stats().cached_bytes, 0);
    assert_eq!(ranges(&b), [range(TARGET, PAGE)]);
}
#[test]
fn interrupt_and_close() {
    for close in [false, true] {
        let b = ServerBehavior::new(vec![0; 24 * M]);
        let gate = Arc::new(AtomicBool::new(false));
        b.gates.lock().unwrap().push((TARGET, gate.clone()));
        let s = TestServer::start(b.clone());
        if close {
            let r = SharedReader::new(&HttpClient::new(&Default::default()).unwrap(), config(&s));
            r.open().unwrap();
            assert_eq!(r.read_at(TARGET as u64, &mut [0; 123]), Ok(123));
            thread::scope(|scope| {
                let t = scope.spawn(|| r.read_at((TARGET + 123) as u64, &mut [0]));
                r.close();
                assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
            });
        } else {
            let mut src = HttpSource::open(config(&s), Mode::Auto).unwrap();
            read(&mut src, TARGET, 123);
            let intr = src.interrupter();
            thread::scope(|scope| {
                let t = scope.spawn(|| src.read_at((TARGET + 123) as u64, &mut [0]));
                intr.interrupt();
                assert!(matches!(t.join().unwrap(), Err(IoError::Interrupted)));
            });
        }
        gate.store(true, Ordering::Release);
        assert_eq!(ranges(&b), [range(TARGET, PAGE)]);
    }
}

#[test]
fn direct_start_keeps_unrelated_pin() {
    let b = ServerBehavior::new(vec![0; 24 * M]);
    let gate = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((5 * M, gate.clone()));
    let (s, mut src) = open(&b);
    src.hint(TransportHint::IndexAt {
        offset: 5 * M as u64,
        len: 1,
    });
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    read(&mut src, TARGET, 1);
    gate.store(true, Ordering::Release);
    wait_for_cache(|| src.stats().cached_bytes > PAGE as u64);
    read(&mut src, 5 * M, 1);
    assert_eq!(s.requests(), 3);
    assert_eq!(ranges(&b).last(), Some(&range(TARGET, PAGE)));
}

#[test]
fn hinted_handoff_still_waits_for_hint() {
    let b = ServerBehavior::new(vec![0; 24 * M]);
    let s = TestServer::start(b.clone());
    let mut cfg = config(&s);
    cfg.auto_sequential = false;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    read(&mut src, 3 * M, 5 * PAGE);
    let mut expected: Vec<_> = (0..5)
        .map(|i| format!("bytes={}-{}", 3 * M + i * PAGE, 3 * M + (i + 1) * PAGE - 1))
        .collect();
    assert_eq!(ranges(&b), expected);
    src.hint(TransportHint::Sequential);
    wait_for_cache(|| src.stats().buffered_bytes > 0);
    expected.push(format!("bytes={}-", 3 * M + 5 * PAGE));
    assert_eq!(ranges(&b), expected);
}
