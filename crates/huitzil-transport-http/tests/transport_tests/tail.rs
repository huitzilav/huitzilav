// SPDX-License-Identifier: MPL-2.0
// HTTP-D60
use super::bounded::*;
use super::*;
#[test]
fn tail_and_resume() {
    for left in [2 * M, 2 * M - 31, 700 * 1024, 2 * M + 1] {
        let b = file(20 * M);
        let s = TestServer::start(b.clone());
        let mut src = HttpSource::open(config(&s, M), Mode::Auto).unwrap();
        let start = b.data.len() - left;
        let granule = start / 16384 * 16384;
        let suffix = range(granule, b.data.len() - granule);
        read(&mut src, &b, start, 1);
        if left > 2 * M {
            assert_ne!(ranges(&b)[0], suffix);
            continue;
        }
        read(&mut src, &b, start + 1, left - 1);
        assert_eq!(ranges(&b), [suffix]);
        assert_eq!(src.stats().buffered_bytes, 0);
        read(&mut src, &b, 3 * M, 1);
        assert_eq!(s.connections(), 1);
    }
}
#[test]
fn covered_to_eof() {
    for index in [false, true] {
        let at = 5 * M;
        let mut b = file(at + if index { 3 * M } else { 11 * P });
        b.gate_prefix = 4 * P;
        let gate = Arc::new(AtomicBool::new(false));
        b.gates.lock().unwrap().push((at, gate.clone()));
        let s = TestServer::start(b.clone());
        let mut cfg = config(&s, M);
        cfg.block_size = 4 * M as u32;
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        if index {
            src.hint(TransportHint::IndexAt {
                offset: at as u64,
                len: (3 * M) as u64,
            });
            wait_for_cache(|| src.stats().cached_bytes >= (5 * P) as u64);
        }
        read(&mut src, &b, at, 4 * P);
        thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let src = &mut src;
            let b = &b;
            let t = scope.spawn(move || {
                read(src, b, at + 4 * P, 1);
                tx.send(()).unwrap();
            });
            let blocked = rx.recv_timeout(Duration::from_millis(100)).is_err();
            gate.store(true, Ordering::Release);
            t.join().unwrap();
            assert!(blocked);
        });
        read(&mut src, &b, at + 4 * P + 1, b.data.len() - at - 4 * P - 1);
        assert_eq!(s.requests(), 2);
        assert_eq!(src.stats().buffered_bytes, 0);
    }
}
