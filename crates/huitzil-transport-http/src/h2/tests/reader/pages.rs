// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{ByteSource, HintPriority::*, TransportHint::*};

const PAGE: u64 = 16384;
const START: u64 = (8 << 20) + 31;
const REFUSE: u64 = (21 << 20) + 53;
/// Only the page is refused. The ordinary read after it starts at the same byte.
pub(super) fn refused(a: u64, b: u64) -> bool {
    (a, b) == (REFUSE, REFUSE + PAGE)
}
fn offsets() -> impl Iterator<Item = u64> {
    (0..10).map(|i| START + i * 100000)
}

pub(super) fn hold(log: &Log, a: u64, b: u64) -> bool {
    if !matches!(log.mode, Mode::Pages(_)) {
        return false;
    }
    if refused(a, b) {
        log.cut.store(true, Relaxed);
    }
    let mut seen = log.short.lock().unwrap();
    // A read that goes its own way also starts there, but asks for more.
    if offsets().any(|p| (a, b) == (p, p + PAGE)) {
        seen.push((a, b));
    } else if (START - 65536..START + 1_000_000).contains(&a) {
        log.strays.fetch_add(1, Relaxed);
    }
    drop(seen);
    !answers(log) && (START..START + 1_000_000).contains(&a)
}
/// All ten pages have been asked for, in one way or another.
pub(super) fn answers(log: &Log) -> bool {
    log.short.lock().unwrap().len() + log.strays.load(Relaxed) >= 10
}

pub(super) fn classic(mut r: BufReader<Peer>, log: &Log, id: usize) -> std::io::Result<()> {
    r.get_mut()
        .sock
        .set_read_timeout(Some(Duration::from_millis(20)))?;
    let mut pending = std::collections::VecDeque::new();
    let mut line = String::new();
    let mut bounds = None;
    while !log.stop.load(Relaxed) && id > log.closed.load(Relaxed) {
        if answers(log) {
            while let Some((a, b)) = pending.pop_front() {
                answer(r.get_mut(), a, b)?;
            }
        }
        match r.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
        if let Some(v) = line.to_lowercase().strip_prefix("range:") {
            bounds = Some(range(v));
        }
        if line == "\r\n" {
            let (a, b) = bounds.take().unwrap();
            if hold(log, a, b) || !pending.is_empty() {
                pending.push_back((a, b));
            } else {
                answer(r.get_mut(), a, b)?;
            }
        }
        line.clear();
    }
    Ok(())
}
fn answer(peer: &mut Peer, a: u64, b: u64) -> std::io::Result<()> {
    if refused(a, b) {
        write!(peer, "HTTP/1.1 416 Refused\r\nContent-Length: 0\r\n\r\n")?;
    } else {
        write!(
            peer,
            "HTTP/1.1 206 OK\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{}/{SIZE}\r\nETag: \"one\"\r\n\r\n",
            b - a,
            b - 1
        )?;
        peer.write_all(&bytes(a, b))?;
    }
    peer.flush()
}
#[test]
fn batch_refusal_and_keep() {
    for h2 in [false, true] {
        let server = Server::new(Mode::Pages(h2));
        let r = server.reader();
        let mut view = r.view(0);
        assert!(!view.resident(0, 1));
        assert_eq!(r.open(), Ok(SIZE));
        assert_eq!(view.size(), Some(SIZE));
        assert!(view.seekable());
        for offset in offsets() {
            view.hint(WillRead {
                offset,
                len: PAGE,
                priority: Now,
            });
        }
        for offset in offsets() {
            check(&r, offset, PAGE);
        }
        let mut seen = server.log.short.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, offsets().map(|p| (p, p + PAGE)).collect::<Vec<_>>());
        assert_eq!(server.log.classic.load(Relaxed) == 0, h2);
        view.hint(WillRead {
            offset: REFUSE,
            len: PAGE,
            priority: Now,
        });
        check(&r, REFUSE, PAGE);
        assert!(server.log.cut.load(Relaxed));
        let offset = 15 << 20;
        view.hint(Keep {
            offset,
            len: 3 * PAGE,
        });
        let t = Instant::now();
        while !view.resident(offset, 3 * PAGE) {
            assert!(t.elapsed() < Duration::from_secs(5));
            thread::park_timeout(Duration::from_millis(5));
        }
        check(&r, offset, 3 * PAGE);
        r.close();
        assert!(view.aborted());
        assert!(!view.resident(offset, 1));
    }
}

/// Many servers close connections that have rested for a minute.
#[test]
fn pages_outlive_closed_connections() {
    for h2 in [false, true] {
        // A page that comes late is asked for again, and a very busy machine delays some.
        let strays: Vec<_> = (0..5)
            .map(|_| strays_after_closed_connections(h2))
            .take_while(|&n| n > 0)
            .collect();
        assert!(strays.len() < 5, "HTTP/2 {h2}: {strays:?}");
    }
}
/// How many requests for something else than the pages follow when all connections were closed.
fn strays_after_closed_connections(h2: bool) -> usize {
    let server = Server::new(Mode::Pages(h2));
    let r = server.open();
    check(&r, 0, 65536);
    let log = &server.log;
    // Everything asked so far arrives, then the server closes and the client hears of it.
    thread::sleep(Duration::from_millis(250));
    log.closed.store(log.accepted.load(Relaxed), Relaxed);
    thread::sleep(Duration::from_millis(250));
    for offset in offsets() {
        r.hint(WillRead {
            offset,
            len: PAGE,
            priority: Now,
        });
    }
    for offset in offsets() {
        check(&r, offset, PAGE);
    }
    log.strays.load(Relaxed)
}

#[test]
fn random_hints_and_reads() {
    for mode in [Mode::One, Mode::Normal] {
        let server = Server::new(mode);
        let r = server.open();
        let mut x = 73u64;
        let mut next = || {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            x >> 16
        };
        for _ in 0..200 {
            let base = next() % (SIZE - (1 << 20));
            for _ in 0..12 {
                let offset = base + next() % 32768;
                let len = next() % 65536;
                match next() % 7 {
                    0 => r.hint(Keep { offset, len }),
                    1 => r.hint(SeekTarget { offset, len: 0 }),
                    2 => r.hint(SeekTarget { offset, len }),
                    3 => r.hint(Landing { offset, len }),
                    4 => r.hint(WillRead {
                        offset,
                        len,
                        priority: Soon,
                    }),
                    5 => r.hint(WillRead {
                        offset,
                        len,
                        priority: Now,
                    }),
                    _ => check(&r, offset, len.min(4096)),
                }
            }
            check(&r, base + 777, 4096);
        }
    }
}
