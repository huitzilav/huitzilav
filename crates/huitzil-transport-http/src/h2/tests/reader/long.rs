// SPDX-License-Identifier: MPL-2.0
use super::*;

const FIRST: u64 = 640 << 10;
const MIB: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Case {
    Skip,
    Excess,
    Broken,
    Capped(u64),
    Tiny,
    Trial(Fault),
    /// The first connection is busy with the start and the end until the film goes over another.
    Elsewhere,
    /// Only the first connection gets answers.
    Single(Fault),
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Fault {
    None,
    Close,
    Silent,
    Status(u16),
    Refuse,
    GoAway,
}

#[derive(Default)]
pub(super) struct History {
    requests: Mutex<Vec<(usize, u64, u64)>>,
    /// When each connection began and failed.
    rejected: Mutex<Vec<(Instant, Instant)>>,
    /// Requests that got no answer, and their connections.
    ignored: Mutex<Vec<(usize, u64)>>,
    /// How many connections get answers now, and how many ever did.
    open: AtomicUsize,
    accepted: AtomicUsize,
    cancelled: AtomicBool,
}

/// One of the few connections the server allows at a time.
struct Slot(Arc<Log>);
impl Slot {
    fn take(log: &Arc<Log>, allowed: usize) -> Option<Self> {
        let slot = Self(log.clone());
        let free = log.ranges.open.fetch_add(1, Relaxed) < allowed;
        // Dropping it gives the place back.
        free.then(|| {
            log.ranges.accepted.fetch_add(1, Relaxed);
            slot
        })
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.ranges.open.fetch_sub(1, Relaxed);
    }
}

struct Body {
    stream: ::h2::SendStream<Bytes>,
    at: u64,
    end: u64,
    long: bool,
}

pub(super) fn serve(
    id: usize,
    mut conn: server::Connection<wire::Wire, Bytes>,
    log: Arc<Log>,
    cx: &mut Context<'_>,
    case: Case,
    accepted: Instant,
) {
    let history = &log.ranges;
    let mut bodies = Vec::<Body>::new();
    let mut silent = Vec::new();
    let mut slot = None;
    let mut due = Instant::now();
    let stalls = matches!(case, Case::Skip | Case::Single(_));
    while !log.stop.load(Relaxed) {
        let req = match conn.poll_accept(cx) {
            Poll::Ready(Some(Ok(pair))) => Some(pair),
            Poll::Pending => None,
            _ => {
                if bodies.iter().any(|b| b.long) {
                    history.cancelled.store(true, Relaxed);
                }
                if !silent.is_empty() {
                    let mut rejected = history.rejected.lock().unwrap();
                    rejected.push((accepted, Instant::now()));
                }
                return;
            }
        };
        if let Some((req, mut response)) = req {
            let (a, b) = range(req.headers()["range"].to_str().unwrap());
            history.requests.lock().unwrap().push((id, a, b));
            let (fault, allowed) = match case {
                Case::Trial(fault) => (fault, 2),
                Case::Single(fault) => (fault, 1),
                _ => (Fault::None, 0),
            };
            if fault != Fault::None
                && slot
                    .get_or_insert_with(|| Slot::take(&log, allowed))
                    .is_none()
            {
                // The reader notices silence only when it gives up.
                if fault != Fault::Silent {
                    history
                        .rejected
                        .lock()
                        .unwrap()
                        .push((accepted, Instant::now()));
                }
                match fault {
                    Fault::Close => return,
                    Fault::Silent => {
                        history.ignored.lock().unwrap().push((id, a));
                        silent.push(response);
                    }
                    Fault::Status(code) => {
                        let _ = response.send_response(
                            http::Response::builder().status(code).body(()).unwrap(),
                            true,
                        );
                    }
                    Fault::Refuse => response.send_reset(Reason::REFUSED_STREAM),
                    Fault::GoAway => conn.graceful_shutdown(),
                    Fault::None => unreachable!(),
                }
                continue;
            }
            let long = a == FIRST && b - a > MIB;
            let promised = match case {
                Case::Capped(most) => b.min(a + most),
                Case::Tiny if (FIRST..16 * MIB).contains(&a) => a + 1,
                _ => b,
            };
            let head = http::Response::builder()
                .status(206)
                .header(
                    "content-range",
                    format!("bytes {a}-{}/{SIZE}", promised - 1),
                )
                .header("etag", "\"one\"")
                .body(())
                .unwrap();
            if let Ok(stream) = response.send_response(head, false) {
                let end = match case {
                    Case::Excess if a >= FIRST && b < SIZE => promised + 1,
                    Case::Broken if long => a + 123_457,
                    _ => promised,
                };
                bodies.push(Body {
                    stream,
                    at: a,
                    end,
                    long,
                });
            }
            continue;
        }
        let film = |r: &(usize, u64, u64)| r.1 == FIRST;
        let crowded = case == Case::Elsewhere && !history.requests.lock().unwrap().iter().any(film);
        bodies.retain_mut(|b| {
            if b.stream.poll_reset(cx).is_ready() {
                if b.long {
                    history.cancelled.store(true, Relaxed);
                }
                return false;
            }
            if stalls && b.long && b.at >= FIRST + 2 * 65536 {
                return true;
            }
            if crowded && (b.end == FIRST || b.end == SIZE) && b.end - b.at <= 65536 {
                return true;
            }
            let paced = matches!(case, Case::Trial(_) | Case::Elsewhere)
                && b.at >= FIRST
                && b.at < 24 * MIB;
            if paced && Instant::now() < due {
                return true;
            }
            let stop = b.end.min(b.at + if paced { 16 << 10 } else { 65536 });
            if paced {
                due = Instant::now() + Duration::from_millis(8);
            }
            let ok = b
                .stream
                .send_data(bytes(b.at, stop).into(), stop == b.end)
                .is_ok();
            if b.long && !ok {
                history.cancelled.store(true, Relaxed);
            }
            b.at = stop;
            ok && stop < b.end
        });
        if bodies.is_empty() {
            thread::park_timeout(Duration::from_millis(20));
        } else if crowded {
            thread::park_timeout(Duration::from_millis(5));
        } else if due > Instant::now() {
            thread::park_timeout(due.saturating_duration_since(Instant::now()));
        } else if stalls && bodies.iter().all(|b| b.long && b.at >= FIRST + 2 * 65536) {
            thread::park_timeout(Duration::from_millis(5));
        }
    }
}

fn open(case: Case) -> (Server, Arc<SharedReader>) {
    let s = Server::new(Mode::Ranges(case));
    let fixed = crate::own::Fixed {
        // The long answers are for quick servers.
        prompt: true,
        reserve: matches!(case, Case::Single(_)),
    };
    let host = s.addr.ip().to_string();
    s.client.history.fix((true, host, s.addr.port()), fixed);
    let r = s.reader();
    r.set_stream_buffer(24 << 20);
    assert_eq!(r.open(), Ok(SIZE));
    (s, r)
}

#[test]
fn near_and_far_inside_answer() {
    let (s, r) = open(Case::Skip);
    check(&r, FIRST, 40960);
    let history = &s.log.ranges;
    // On a busy computer the first bytes may have come from a second try on another connection.
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        let requests = history.requests.lock().unwrap().clone();
        let long = |r: &(_, u64, u64)| (r.1, r.2) == (FIRST, FIRST + 16 * MIB);
        if requests.iter().any(long) {
            break;
        }
        assert!(Instant::now() < until, "{requests:?}");
        thread::yield_now();
    }
    assert!(!history.cancelled.load(Relaxed));
    check(&r, 12 * MIB, 65536);
    assert!(
        history
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|&(_, a, _)| a == 12 * MIB)
    );
    let until = Instant::now() + Duration::from_secs(3);
    while !history.cancelled.load(Relaxed) {
        assert!(Instant::now() < until);
        thread::yield_now();
    }
}

/// The index says where a skip goes, and the film at the last place would be in its way.
#[test]
fn a_skip_through_the_index_ends_the_answer() {
    use huitzil_core::{HintPriority::Now, TransportHint::*};
    // The film keeps coming, or the reader would give up the answer because it is silent.
    let (s, r) = open(Case::Trial(Fault::None));
    check(&r, FIRST, 40960);
    let cancelled = || s.log.ranges.cancelled.load(Relaxed);
    let read = |offset| {
        r.hint(WillRead {
            offset,
            len: 16384,
            priority: Now,
        });
        check(&r, offset, 16384);
    };
    // The film goes on beside a page that no skip waits for.
    read(30 * MIB);
    thread::sleep(Duration::from_millis(50));
    assert!(!cancelled());
    r.hint(SeekTarget {
        offset: 31 * MIB,
        len: 0,
    });
    read(31 * MIB);
    let until = Instant::now() + Duration::from_secs(3);
    while !cancelled() {
        assert!(Instant::now() < until);
        thread::yield_now();
    }
}

#[test]
fn resume_long_answer() {
    let (s, r) = open(Case::Broken);
    check(&r, FIRST, 2 * MIB);
    let req = s.log.ranges.requests.lock().unwrap();
    assert!(
        req.iter()
            .any(|&(_, a, b)| a == FIRST + 123_457 && b == FIRST + 16 * MIB),
        "{req:?}"
    );
}

#[test]
fn excess_long_answer() {
    let (_s, r) = open(Case::Excess);
    let mut pos = FIRST;
    let mut out = [0; 65536];
    loop {
        match r.read_at(pos, &mut out) {
            Ok(n) => {
                assert!(n > 0 && pos + (n as u64) < 24 * MIB);
                assert_eq!(&out[..n], bytes(pos, pos + n as u64));
                pos += n as u64;
            }
            Err(e) => {
                assert_eq!(e, HttpErrorKind::UnexpectedRange);
                break;
            }
        }
    }
}

#[test]
fn capped_ranges() {
    one_of_three(|| {
        let (s, r) = open(Case::Capped(3 * MIB));
        check(&r, FIRST, 7 * MIB);
        assert_eq!(r.stats().retries, 0);
        let req = s.log.ranges.requests.lock().unwrap().clone();
        let rest = |&(_, a, b)| req.iter().any(|&(_, c, d)| c == a + 3 * MIB && d == b);
        (req.iter().any(rest), req)
    });
}

/// Every answer brings enough, so their number does not matter.
#[test]
fn many_small_answers() {
    let (s, r) = open(Case::Capped(128 << 10));
    check(&r, 0, SIZE);
    let req = s.log.ranges.requests.lock().unwrap();
    assert!(req.iter().any(|&(_, a, b)| b - a > 8 * MIB), "{req:?}");
    assert_eq!(r.stats().retries, 0);
}

#[test]
fn continuation_limit() {
    let (_s, r) = open(Case::Tiny);
    let mut pos = FIRST;
    loop {
        let mut out = [0; 65];
        match r.read_at(pos, &mut out) {
            Ok(n) => {
                assert!(n != 0 && pos + n as u64 <= FIRST + 65);
                assert_eq!(&out[..n], bytes(pos, pos + n as u64));
                pos += n as u64;
            }
            Err(e) => {
                assert_eq!(e, HttpErrorKind::Truncated { at: FIRST + 65 });
                break;
            }
        }
    }
}

/// Checks the pause after each group of connections that failed. Returns how many there were.
/// It gets longer each time, unless the reader could replace a connection meanwhile.
fn pauses(h: &History) -> u32 {
    let mut rejected = h.rejected.lock().unwrap().clone();
    rejected.sort();
    let mut failed = rejected.iter().map(|r| r.1).min().unwrap();
    let mut count = 0;
    let replaced = h.accepted.load(Relaxed) > 2;
    for &(began, _) in &rejected {
        // Those opened together fail together. More may be dialed with the first request on a new
        // connection, before the reader can know that it fails.
        if began > failed + Duration::from_millis(30) {
            let pause = Duration::from_millis(900) * if replaced { 1 } else { 2u32.pow(count) };
            assert!(began - failed >= pause, "{count}: {rejected:?}");
            count += 1;
            failed = rejected
                .iter()
                .filter(|r| r.0 >= began)
                .map(|r| r.1)
                .min()
                .unwrap();
        }
    }
    count
}

fn trial(case: Case) {
    let (s, r) = open(case);
    let h = &s.log.ranges;
    // Reading would only show that nothing comes meanwhile.
    let until = Instant::now() + Duration::from_secs(3);
    while case == Case::Elsewhere && !h.requests.lock().unwrap().iter().any(|r| r.1 == FIRST) {
        assert!(Instant::now() < until);
        thread::yield_now();
    }
    check(&r, 0, 6 * MIB);
    let req = h.requests.lock().unwrap();
    let first = req
        .iter()
        .find(|&&(_, a, b)| a == FIRST && b - a == 16 * MIB)
        .unwrap_or_else(|| panic!("{req:?}"))
        .0;
    assert!(
        req.iter()
            .any(|&(id, a, b)| id != first && a > FIRST && b < FIRST + 16 * MIB),
        "{req:?}"
    );
    drop(req);
    let until = Instant::now() + Duration::from_secs(3);
    while !h.cancelled.load(Relaxed) {
        assert!(Instant::now() < until);
        thread::yield_now();
    }
    assert_eq!(r.stats().retries, 0);
    assert_eq!(s.log.classic.load(Relaxed), 0);
    if !matches!(case, Case::Trial(Fault::None) | Case::Elsewhere) {
        pauses(h);
    }
}
/// The line is asked whether it is full whatever connection the film uses.
#[test]
fn share_long_answer_of_another_connection() {
    trial(Case::Elsewhere);
}

#[test]
fn share_long_answer() {
    trial(Case::Trial(Fault::None));
}
#[test]
fn excess_closed() {
    trial(Case::Trial(Fault::Close));
}
#[test]
fn excess_silent() {
    trial(Case::Trial(Fault::Silent));
}
#[test]
fn excess_forbidden() {
    trial(Case::Trial(Fault::Status(403)));
}
#[test]
fn excess_busy() {
    trial(Case::Trial(Fault::Status(503)));
}
#[test]
fn excess_refused() {
    trial(Case::Trial(Fault::Refuse));
}
#[test]
fn excess_goaway() {
    trial(Case::Trial(Fault::GoAway));
}

/// Skips take the connection in reserve as soon as it is open, but the server does not want it.
fn rejected_reserve(fault: Fault) {
    let (s, r) = open(Case::Single(fault));
    check(&r, 0, FIRST + 32768);
    let rejected = &s.log.ranges.rejected;
    let place = |n: u64| (n * 7 % 31) * MIB + n * 4096;
    let mut skips = 0..;
    while rejected.lock().unwrap().is_empty() {
        check(&r, place(skips.next().unwrap()), 65536);
    }
    check(&r, place(skips.next().unwrap()), 65536);
    assert_eq!(r.stats().retries, 0);
    assert_eq!(s.log.classic.load(Relaxed), 0);
    if fault != Fault::Silent {
        // The next request may go out before the reader hears of the failure.
        return;
    }
    // A connection that let one skip down does not get the next. It may have got a piece of the film
    // before.
    let ignored = s.log.ranges.ignored.lock().unwrap();
    let skip = |a: u64| (0..skips.start).any(|n| place(n) >> 16 == a >> 16);
    let mut bad: Vec<_> = ignored.iter().filter(|r| skip(r.1)).map(|r| r.0).collect();
    bad.sort_unstable();
    let requests = s.log.ranges.requests.lock().unwrap();
    assert!(bad.windows(2).all(|w| w[0] != w[1]), "{requests:?}");
}
#[test]
fn reserve_closed() {
    rejected_reserve(Fault::Close);
}
#[test]
fn reserve_silent() {
    rejected_reserve(Fault::Silent);
}
#[test]
fn reserve_forbidden() {
    rejected_reserve(Fault::Status(403));
}
#[test]
fn reserve_busy() {
    rejected_reserve(Fault::Status(503));
}
#[test]
fn reserve_refused() {
    rejected_reserve(Fault::Refuse);
}

#[test]
fn failing_connections_get_rarer() {
    let (s, r) = open(Case::Trial(Fault::Status(503)));
    check(&r, 0, 16 * MIB);
    assert!(pauses(&s.log.ranges) >= 2);
}
