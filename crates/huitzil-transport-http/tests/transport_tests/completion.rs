// SPDX-License-Identifier: MPL-2.0
use super::*;

const M: u64 = 1 << 20;
const BUFFER: u64 = 64 * 1024;
const INDEX: u64 = 3 * M;
const PAGE_LEN: u64 = 128 * 1024;

fn open(b: &ServerBehavior, idle_ms: u32) -> (TestServer, HttpSource) {
    let server = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(server.url());
    cfg.stream_buffer = BUFFER as u32;
    cfg.idle_close_ms = idle_ms;
    cfg.reuse_open_response = false;
    cfg.warm_open_connection = false;
    cfg.urgent_fetch_threads = 2;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::WillRead {
        offset: INDEX,
        len: PAGE_LEN,
        priority: HintPriority::Soon,
    });
    wait_for_cache(|| src.stats().cached_bytes == BUFFER + PAGE_LEN);
    src.hint(TransportHint::Sequential);
    (server, src)
}

fn gate(b: &ServerBehavior, offset: u64) -> Arc<AtomicBool> {
    let release = Arc::new(AtomicBool::new(false));
    b.gates
        .lock()
        .unwrap()
        .push((offset as usize, release.clone()));
    release
}

#[test]
fn completion_survives_small_reads_and_reuses_connection() {
    let mut b = ServerBehavior::new(vec![42; 6 * M as usize]);
    b.keep_alive_idle = Some(Duration::from_secs(10));
    let stream = gate(&b, BUFFER);
    let completion = gate(&b, INDEX + PAGE_LEN);
    let (server, mut src) = open(&b, 0);
    wait_for_cache(|| src.stats().bytes_received == BUFFER + PAGE_LEN + 123);
    assert_eq!(server.requests(), 3);
    stream.store(true, Ordering::SeqCst);
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    let connections = server.connections();
    let mut offset = BUFFER;
    let mut step = [0; 1024];
    for i in 0..64 {
        assert_eq!(src.read_at(offset, &mut step).unwrap(), step.len());
        offset += step.len() as u64;
        if i == 16 {
            completion.store(true, Ordering::SeqCst);
        }
        thread::sleep(Duration::from_millis(1));
    }
    wait_for_cache(|| src.stats().cached_bytes == BUFFER + M);
    assert_eq!(src.read_at(INDEX + M - 1, &mut [0]).unwrap(), 1);
    assert_eq!(server.requests(), 4);
    assert_eq!(src.read_at(5 * M, &mut [0]).unwrap(), 1);
    assert_eq!(server.requests(), 5);
    assert_eq!(server.connections(), connections);
}

#[test]
fn completion_restarts_after_seek_or_idle_close() {
    for idle in [false, true] {
        let b = ServerBehavior::new(vec![42; 6 * M as usize]);
        let (server, mut src) = open(&b, if idle { 250 } else { 0 });
        wait_for_cache(|| src.stats().cached_bytes == BUFFER + M);
        if idle {
            wait_for_cache(|| src.stats().idle_closes == 1);
        } else {
            src.hint(TransportHint::SeekTarget {
                offset: 5 * M,
                len: 0,
            });
        }
        let release = gate(&b, if idle { 2 * BUFFER } else { BUFFER });
        if idle {
            assert_eq!(
                src.read_at(BUFFER, &mut [0; BUFFER as usize]).unwrap(),
                BUFFER as usize
            );
        } else {
            src.hint(TransportHint::Sequential);
        }
        wait_for_cache(|| b.gates.lock().unwrap().is_empty());
        src.hint(TransportHint::WillRead {
            offset: 5 * M,
            len: PAGE_LEN,
            priority: HintPriority::Soon,
        });
        wait_for_cache(|| src.stats().cached_bytes >= BUFFER + M + PAGE_LEN);
        // A later Now round trip gives the worker time to process any wrongly
        // enabled completion while the new stream is still blocked.
        src.hint(TransportHint::WillRead {
            offset: 2 * M,
            len: PAGE_LEN,
            priority: HintPriority::Now,
        });
        assert_eq!(src.read_at(2 * M + PAGE_LEN - 1, &mut [0]).unwrap(), 1);
        assert_eq!(server.requests(), 7);
        release.store(true, Ordering::SeqCst);
        wait_for_cache(|| src.stats().cached_bytes == BUFFER + 2 * M + PAGE_LEN);
        assert_eq!(server.requests(), 8);
    }
}

#[test]
fn completion_handles_hints_after_first_fill() {
    let b = ServerBehavior::new(vec![42; 6 * M as usize]);
    let (server, mut src) = open(&b, 0);
    wait_for_cache(|| src.stats().cached_bytes == BUFFER + M);
    src.hint(TransportHint::WillRead {
        offset: 5 * M,
        len: PAGE_LEN,
        priority: HintPriority::Soon,
    });
    wait_for_cache(|| src.stats().cached_bytes == BUFFER + 2 * M);
    assert_eq!(server.requests(), 6);
    assert_eq!(src.read_at(6 * M - 1, &mut [0]).unwrap(), 1);
    assert_eq!(server.requests(), 6);
}

#[test]
fn completion_uses_newest_first_and_fills_each_gap_once() {
    let b = ServerBehavior::new(vec![42; 6 * M as usize]);
    let release = gate(&b, BUFFER);
    let (server, mut src) = open(&b, 0);
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    let newer = 5 * M;
    src.hint(TransportHint::WillRead {
        offset: newer + PAGE_LEN,
        len: PAGE_LEN,
        priority: HintPriority::Soon,
    });
    wait_for_cache(|| src.stats().cached_bytes == BUFFER + 2 * PAGE_LEN);
    assert_eq!(server.requests(), 4);
    release.store(true, Ordering::SeqCst);
    wait_for_cache(|| src.stats().cached_bytes == BUFFER + 2 * M);
    let requests = b.seen_ranges.lock().unwrap();
    assert_eq!(
        &requests[4..],
        &[
            (newer, newer + PAGE_LEN),
            (newer + 2 * PAGE_LEN, 6 * M),
            (INDEX + PAGE_LEN, 4 * M),
        ]
        .map(|(a, b)| Some(format!("bytes={a}-{}", b - 1)))
    );
}

#[test]
fn completion_seek_joins_matching_response() {
    let b = ServerBehavior::new(vec![42; 6 * M as usize]);
    let release = gate(&b, INDEX + PAGE_LEN);
    let (server, mut src) = open(&b, 0);
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    let offset = INDEX + PAGE_LEN;
    src.hint(TransportHint::SeekTarget { offset, len: 1 });
    release.store(true, Ordering::SeqCst);
    assert_eq!(src.read_at(offset, &mut [0]).unwrap(), 1);
    assert_eq!(server.requests(), 4);
}
