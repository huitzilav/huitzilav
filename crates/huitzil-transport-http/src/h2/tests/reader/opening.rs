// SPDX-License-Identifier: MPL-2.0
//! The three connections of an opening, on servers that do not want all of them.
use super::*;
use crate::PlaysFrom;
use huitzil_core::{HintPriority::Now, TransportHint::WillRead};
use std::sync::atomic::AtomicU64;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Case {
    /// Only one connection works. What happens to the others:
    One(Refusal),
    /// The others get their handshake only after this time.
    Late(Duration),
    /// The connection asked for the start ends without an answer once the end has been sent.
    StartDies,
    /// The start is sent only after the end.
    EndFirst,
    /// The file has only so many bytes.
    Small(u64),
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Refusal {
    Tcp,
    Tls,
    GoAway,
    Status(u16),
    Reset,
}
#[derive(Default)]
pub(super) struct History {
    /// The connection that works.
    chosen: AtomicUsize,
    /// Each request, and the connection it came on.
    requests: Mutex<Vec<(usize, u64, u64)>>,
    end_sent: AtomicBool,
    died: AtomicBool,
    refused: AtomicUsize,
    /// So many milliseconds until it answers a request for the start.
    slow: AtomicU64,
}

pub(super) fn ends_before_tls(log: &Log, id: usize) -> bool {
    if let Mode::Opening(Case::Late(time)) = log.mode
        && id > 1
    {
        thread::sleep(time);
    }
    if log.mode == Mode::Ranges(long::Case::Elsewhere) && id > 1 {
        thread::sleep(Duration::from_millis(30));
    }
    log.mode == Mode::Opening(Case::One(Refusal::Tcp)) && id > 1
}

pub(super) fn serve(
    id: usize,
    mut conn: server::Connection<wire::Wire, Bytes>,
    log: Arc<Log>,
    cx: &mut Context<'_>,
    case: Case,
) {
    let h = &log.opening;
    let size = if let Case::Small(n) = case { n } else { SIZE };
    let first = h.chosen.compare_exchange(0, id, Relaxed, Relaxed).is_ok();
    let refusal = match case {
        Case::One(r) if !first => Some(r),
        _ => None,
    };
    if refusal.is_some() {
        h.refused.fetch_add(1, Relaxed);
    }
    if refusal == Some(Refusal::Tls) {
        return;
    }
    if refusal == Some(Refusal::GoAway) {
        conn.abrupt_shutdown(Reason::NO_ERROR);
    }
    let mut held = Vec::new();
    let mut later: Vec<(Instant, _, u64, u64)> = Vec::new();
    while !log.stop.load(Relaxed) && id > log.closed.load(Relaxed) {
        if id <= log.forgotten.load(Relaxed) && log.silent.load(Relaxed) == id {
            thread::park_timeout(Duration::from_millis(20));
            continue;
        }
        if h.end_sent.load(Relaxed) && !held.is_empty() {
            if case == Case::StartDies && !h.died.swap(true, Relaxed) {
                return;
            }
            for (response, a, b) in held.drain(..) {
                answer(response, a, b, size);
            }
        }
        while later.first().is_some_and(|l| l.0 <= Instant::now()) {
            let (_, response, a, b) = later.remove(0);
            answer(response, a, b, size);
        }
        let (req, mut response) = match conn.poll_accept(cx) {
            Poll::Ready(Some(Ok(pair))) => pair,
            Poll::Pending => {
                thread::park_timeout(Duration::from_millis(5));
                continue;
            }
            _ => return,
        };
        let range = req.headers()["range"].to_str().unwrap();
        let (a, b) = bounds(range, size);
        h.requests.lock().unwrap().push((id, a, b));
        match refusal {
            Some(Refusal::Status(code)) => {
                let head = http::Response::builder().status(code).body(()).unwrap();
                let _ = response.send_response(head, true);
                continue;
            }
            Some(Refusal::Reset) => {
                response.send_reset(Reason::REFUSED_STREAM);
                continue;
            }
            _ => {}
        }
        let waits = matches!(case, Case::EndFirst | Case::StartDies);
        // The end can already be out when the start is asked for.
        let dies = case == Case::StartDies && !h.died.load(Relaxed);
        if waits && a == 0 && (dies || !h.end_sent.load(Relaxed)) {
            held.push((response, a, b));
            continue;
        }
        let slow = Duration::from_millis(h.slow.load(Relaxed));
        if a == 0 && !slow.is_zero() {
            later.push((Instant::now() + slow, response, a, b));
            continue;
        }
        answer(response, a, b, size);
        if b == size {
            // It is on its way before the start goes out.
            let _ = conn.poll_closed(cx);
            h.end_sent.store(true, Relaxed);
        }
    }
}
/// What a range means for a file of this size.
fn bounds(range: &str, size: u64) -> (u64, u64) {
    let (a, b) = range
        .strip_prefix("bytes=")
        .unwrap()
        .split_once('-')
        .unwrap();
    let b: u64 = b.parse().unwrap();
    a.parse()
        .map_or((size.saturating_sub(b), size), |a| (a, size.min(b + 1)))
}
fn answer(mut response: server::SendResponse<Bytes>, a: u64, b: u64, size: u64) {
    let head = http::Response::builder()
        .status(206)
        .header("content-range", format!("bytes {a}-{}/{size}", b - 1))
        .header("etag", "\"one\"")
        .body(())
        .unwrap();
    if let Ok(mut stream) = response.send_response(head, false) {
        let _ = stream.send_data(bytes(a, b).into(), true);
    }
}

/// Opens the film and uses the start, the end, an index page and another place.
fn play(s: &Server) -> Arc<SharedReader> {
    let r = s.open();
    let page = 20 << 20;
    r.hint(WillRead {
        offset: page,
        len: 16384,
        priority: Now,
    });
    check(&r, 0, 300_000);
    check(&r, SIZE - 100_000, 100_000);
    check(&r, page, 16384);
    check(&r, 12 << 20, 200_000);
    assert_eq!(r.stats().retries, 0, "{:?}", s.log.mode);
    assert_eq!(s.log.classic.load(Relaxed), 0, "{:?}", s.log.mode);
    r
}
fn requests(s: &Server) -> Vec<(usize, u64, u64)> {
    s.log.opening.requests.lock().unwrap().clone()
}

fn one(refusal: Refusal) {
    // The client and the server can disagree about which connection is the first.
    for _ in 0..5 {
        let s = Server::new(Mode::Opening(Case::One(refusal)));
        play(&s);
        if refusal != Refusal::Tcp {
            assert!(s.log.opening.refused.load(Relaxed) > 0);
        }
        // No storm of new connections: the first three, and one more after each pause.
        assert!(s.log.accepted.load(Relaxed) <= 6, "{refusal:?}");
    }
}
#[test]
fn one_connection_others_closed_at_once() {
    one(Refusal::Tcp);
}
#[test]
fn one_connection_others_closed_after_tls() {
    one(Refusal::Tls);
}
#[test]
fn one_connection_others_get_goaway() {
    one(Refusal::GoAway);
}
#[test]
fn one_connection_others_unavailable() {
    one(Refusal::Status(503));
}
#[test]
fn one_connection_others_forbidden() {
    one(Refusal::Status(403));
}
#[test]
fn one_connection_others_refuse_streams() {
    one(Refusal::Reset);
}

#[test]
fn the_other_connections_come_late_or_never() {
    for ms in [150, 60_000] {
        let s = Server::new(Mode::Opening(Case::Late(Duration::from_millis(ms))));
        let start = Instant::now();
        let r = s.open();
        check(&r, 0, 1000);
        check(&r, SIZE - 1000, 1000);
        assert!(start.elapsed() < Duration::from_secs(2), "{ms}");
        thread::sleep(Duration::from_millis(200));
        check(&r, 16 << 20, 200_000);
        assert_eq!(r.stats().retries, 0);
        assert_eq!(s.log.classic.load(Relaxed), 0);
        // The server thread waits as long as the case says.
        r.close();
    }
}

#[test]
fn the_start_dies_after_the_end_has_come() {
    let s = Server::new(Mode::Opening(Case::StartDies));
    play(&s);
    assert!(s.log.opening.died.load(Relaxed));
    let requests = requests(&s);
    let starts: Vec<_> = requests.iter().filter(|r| r.1 == 0).map(|r| r.0).collect();
    assert_eq!(starts.len(), 2, "{requests:?}");
    assert_ne!(starts[0], starts[1]);
    let end = requests.iter().find(|r| r.2 == SIZE).unwrap();
    assert_eq!(starts[1], end.0, "the one that works: {requests:?}");
}

#[test]
fn the_end_comes_before_the_start_on_another_connection() {
    let s = Server::new(Mode::Opening(Case::EndFirst));
    play(&s);
    let requests = requests(&s);
    let start = requests.iter().find(|r| r.1 == 0).unwrap();
    let ends: Vec<_> = requests.iter().filter(|r| r.2 == SIZE).collect();
    assert_ne!(ends[0].0, start.0);
    // It arrived in time, so nobody asks for it again.
    assert_eq!(ends[0].1, SIZE - (256 << 10));
    assert_eq!(ends.len(), 1, "{requests:?}");
}

/// What is asked for first at a server that was used before. An MP4 that goes on in the middle needs
/// more of its start (HTTP-D101).
#[test]
fn a_prompt_server_is_asked_for_little_at_first() {
    use PlaysFrom::{Middle, MiddleIndexAtEnd, Start};
    for (slow, from, start, end) in [
        (false, Start, 1, 1),
        (false, MiddleIndexAtEnd, 1, 1),
        (false, Middle, 16, 4),
        (true, Start, 16, 4),
    ] {
        let s = Server::new(Mode::Opening(Case::EndFirst));
        let key = (true, s.addr.ip().to_string(), s.addr.port());
        s.client.history.known(key, slow);
        let r = s.reader_with(|cfg| cfg.plays_from = from);
        assert_eq!(r.open(), Ok(SIZE));
        check(&r, 0, 1000);
        check(&r, SIZE - 1000, 1000);
        let requests = requests(&s);
        let asked = |a, b| requests.iter().any(|r| (r.1, r.2) == (a, b));
        assert!(asked(0, start * 65536), "{slow} {from:?} {requests:?}");
        assert!(
            asked(SIZE - end * 65536, SIZE),
            "{slow} {from:?} {requests:?}"
        );
    }
}
/// The next film finds connections that are fast already.
#[test]
fn kept_connections_are_asked_for_much() {
    let s = Server::new(Mode::Opening(Case::EndFirst));
    let key = (true, s.addr.ip().to_string(), s.addr.port());
    s.client.history.known(key.clone(), false);
    play(&s).close();
    let before = requests(&s).len();
    s.client.history.known(key, false);
    play(&s);
    let requests = requests(&s)[before..].to_vec();
    let start = requests.iter().find(|r| r.1 == 0).unwrap();
    assert_eq!(start.2, 1 << 20, "{requests:?}");
}
/// HTTP-D100. Everything shares one connection, so what nobody needs is not asked for.
#[test]
fn little_of_the_start_with_the_index_at_the_end() {
    for kept in [false, true] {
        let s = Server::new(Mode::Opening(Case::EndFirst));
        if kept {
            let key = (true, s.addr.ip().to_string(), s.addr.port());
            play(&s).close();
            s.client.history.known(key, false);
        }
        let before = requests(&s).len();
        let r = s.reader_with(|cfg| cfg.plays_from = PlaysFrom::MiddleIndexAtEnd);
        assert_eq!(r.open(), Ok(SIZE));
        check(&r, SIZE - 1000, 1000);
        check(&r, 0, 1000);
        let requests = requests(&s)[before..].to_vec();
        let asked = |a, b| requests.iter().any(|r| (r.1, r.2) == (a, b));
        assert!(asked(0, 64 << 10), "{kept} {requests:?}");
        assert!(asked(SIZE - (256 << 10), SIZE), "{kept} {requests:?}");
    }
}

#[test]
fn small_files() {
    for size in [
        1,
        100,
        65_536,
        65_537,
        128 << 10,
        (128 << 10) + 1,
        200_000,
        (640 << 10) - 1,
        640 << 10,
        700_000,
        (896 << 10) + 1,
    ] {
        let s = Server::new(Mode::Opening(Case::Small(size)));
        for n in 0..3 {
            if n == 2 {
                let key = (true, s.addr.ip().to_string(), s.addr.port());
                s.client.history.known(key, false);
            }
            let r = s.reader();
            assert_eq!(r.open(), Ok(size));
            check(&r, size - 1, 1);
            check(&r, 0, size);
            assert_eq!(r.read_at(size, &mut [0]), Ok(0));
            assert_eq!(r.stats().retries, 0);
            r.close();
        }
        assert_eq!(s.log.classic.load(Relaxed), 0);
    }
}

/// HTTP-D93. Nobody dials while the server answers pings, until the film has waited too long.
#[test]
fn a_slow_answer_on_a_kept_connection() {
    let once = |usual, slow| {
        let s = Server::new(Mode::Opening(Case::Small(SIZE)));
        s.log.opening.slow.store(usual, Relaxed);
        play(&s).close();
        // It waits longer for a server that always takes its time, as this one does on a busy computer.
        let key = (true, s.addr.ip().to_string(), s.addr.port());
        let think = s.client.history.first(&key).as_millis() as u64;
        assert!(think >= usual / 2, "{think}");
        s.log.opening.slow.store(slow + 2 * think, Relaxed);
        thread::sleep(Duration::from_millis(100));
        let before = requests(&s).len();
        let connections = s.log.accepted.load(Relaxed);
        play(&s);
        let asked = requests(&s)[before..].iter().filter(|r| r.1 == 0).count();
        (asked, s.log.accepted.load(Relaxed) > connections)
    };
    for (usual, slow, starts) in [(0, 400, 1), (0, 1500, 2), (300, 1500, 2)] {
        // If the computer stops for 100 ms, the ping has no answer in time, and new connections are right.
        let mut found = vec![];
        while !found.contains(&(starts, starts > 1)) {
            assert!(found.len() < 3, "{slow} {found:?}");
            found.push(once(usual, slow));
        }
    }
}

/// How the server treats one of the two kept sessions before the next film.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stale {
    No,
    /// Closed, and the client has heard of it.
    Closed,
    /// Not even a ping gets an answer.
    Silent,
}

#[test]
fn the_next_film_uses_both_sessions() {
    for stale in [Stale::No, Stale::Closed, Stale::Silent] {
        for first in [true, false] {
            let s = Server::new(Mode::Opening(Case::EndFirst));
            let r = play(&s);
            r.close();
            let before = requests(&s);
            let line =
                |a: &dyn Fn(&(usize, u64, u64)) -> bool| before.iter().find(|r| a(r)).unwrap().0;
            let (start, end) = (line(&|r| r.1 == 0), line(&|r| r.2 == SIZE));
            let bad = if first { start } else { end };
            let log = &s.log;
            match stale {
                Stale::No => {}
                Stale::Closed => {
                    // Everything up to that number.
                    log.closed.store(bad, Relaxed);
                }
                Stale::Silent => {
                    log.forgotten.store(usize::MAX, Relaxed);
                    log.silent.store(bad, Relaxed);
                }
            }
            thread::sleep(Duration::from_millis(100));
            let connections = log.accepted.load(Relaxed);
            let begin = Instant::now();
            let r = s.open();
            // Before a resting connection counts as dead (HTTP-D93).
            let opened = begin.elapsed();
            assert!(opened < Duration::from_secs(1), "{stale:?} {opened:?}");
            check(&r, 0, 100_000);
            check(&r, SIZE - 1000, 1000);
            let took = begin.elapsed();
            assert_eq!(r.stats().retries, 0, "{stale:?}");
            assert!(took < Duration::from_secs(4), "{stale:?} {first}: {took:?}");
            let after = requests(&s)[before.len()..].to_vec();
            if stale == Stale::No {
                let used =
                    |f: &dyn Fn(&(usize, u64, u64)) -> bool| after.iter().find(|r| f(r)).unwrap().0;
                let (a, b) = (used(&|r| r.1 == 0), used(&|r| r.2 == SIZE));
                assert_ne!(a, b, "{after:?}");
                assert!(a <= connections && b <= connections, "{after:?}");
            }
            assert_eq!(log.classic.load(Relaxed), 0);
        }
    }
}
