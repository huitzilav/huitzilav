// SPDX-License-Identifier: MPL-2.0
//! HTTP-D116: a part whose answer was cut goes on with the first byte that is missing. The same over
//! HTTP/2 is in `h2::tests::reader::parts`.
use super::*;
use huitzil_transport_http::{Interrupter, SharedReader, TransportMonitor};

const SIZE: usize = 300_000;
const CUT: usize = 70_001;

fn data(size: usize) -> Vec<u8> {
    (0..size).map(|n| (n ^ (n >> 9)) as u8).collect()
}

/// The first `times` answers stop after `CUT` bytes.
fn cut(times: usize) -> ServerBehavior {
    let mut b = ServerBehavior::new(data(SIZE));
    b.drop_after_bytes = Some(CUT);
    b.drop_times.store(times, Ordering::Release);
    b
}

struct Part {
    reader: Arc<SharedReader>,
    source: HttpSource,
    monitor: TransportMonitor,
    interrupter: Interrupter,
}

fn open_with(server: &TestServer, retry: RetryPolicy) -> Part {
    let mut cfg = HttpConfig::new(server.url());
    cfg.retry = retry;
    let client = HttpClient::new(&Default::default()).unwrap();
    let reader = Arc::new(SharedReader::new(&client, cfg));
    let interrupter = Interrupter::new();
    let mut part = reader
        .part(&server.url(), Mode::Progressive, true, interrupter.clone())
        .unwrap();
    part.resume_after_cut();
    Part {
        reader,
        monitor: part.monitor(),
        source: part.open().unwrap(),
        interrupter,
    }
}
fn open(server: &TestServer) -> Part {
    open_with(server, fast_retry())
}

impl Part {
    /// Everything up to the end or the error.
    fn rest(&mut self, at: usize) -> (Vec<u8>, Option<IoError>) {
        let (mut all, mut chunk) = (Vec::new(), [0; 7919]);
        loop {
            match self.source.read_at((at + all.len()) as u64, &mut chunk) {
                Ok(0) => return (all, None),
                Ok(n) => all.extend_from_slice(&chunk[..n]),
                Err(e) => return (all, Some(e)),
            }
        }
    }
}

fn ranges(b: &ServerBehavior) -> Vec<Option<String>> {
    b.seen_ranges.lock().unwrap().clone()
}

#[test]
fn a_cut_part_asks_only_for_the_rest() {
    let mut b = cut(2);
    b.etag = Some("\"one\"".into());
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let from = |n: usize| Some(format!("bytes={n}-"));
    assert_eq!(ranges(&b), [None, from(CUT), from(2 * CUT)]);
    let tag = b.seen_if_range.lock().unwrap().clone();
    assert_eq!(tag.as_deref(), Some("\"one\""));
    let stats = part.monitor.stats();
    assert_eq!((stats.bytes_received, stats.reconnects), (SIZE as u64, 2));
    assert_eq!(part.monitor.last_error(), None);
}

/// A playlist may have changed since, so whoever reads one has to ask for all of it again.
#[test]
fn a_part_goes_on_only_if_it_may() {
    let b = cut(1);
    let s = TestServer::start(b.clone());
    let client = HttpClient::new(&Default::default()).unwrap();
    let reader = SharedReader::new(&client, HttpConfig::new(s.url()));
    let part = reader
        .part(&s.url(), Mode::Progressive, true, Interrupter::new())
        .unwrap();
    let monitor = part.monitor();
    let mut part = Part {
        reader: Arc::new(reader),
        source: part.open().unwrap(),
        monitor,
        interrupter: Interrupter::new(),
    };
    assert_eq!(part.rest(0).0, b.data[..CUT]);
    let lost = HttpErrorKind::StreamLost { at: CUT as u64 };
    assert_eq!(part.monitor.last_error(), Some(lost));
    assert_eq!(s.requests(), 1);
}

/// A server that makes its segments as they are asked for may know neither ranges nor the length.
#[test]
fn without_ranges_the_beginning_is_passed_over() {
    let mut b = cut(2);
    b.range_supported = false;
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let received = part.monitor.stats().bytes_received;
    // The second answer ends where the first one did.
    assert_eq!(received, (SIZE + 2 * CUT) as u64);
}

#[test]
fn a_part_without_a_length_goes_on() {
    let mut b = ServerBehavior::new(data(SIZE));
    b.chunked_cut_after_bytes = Some(CUT);
    b.chunked_cut_times.store(2, Ordering::Release);
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.source.size(), None);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    // Only the end mark was missing.
    let mut b = ServerBehavior::new(data(CUT));
    b.chunked_cut_after_bytes = Some(CUT);
    b.chunked_cut_times.store(1, Ordering::Release);
    let s = TestServer::start(b.clone());
    assert_eq!(open(&s).rest(0), (b.data.to_vec(), None));
    assert_eq!(s.requests(), 2);
}

/// Such an answer doesn't say that the file ends with it.
#[test]
fn a_rest_that_comes_in_pieces_is_not_the_end() {
    let mut b = ServerBehavior::new(data(SIZE));
    b.chunked_cut_after_bytes = Some(CUT);
    b.chunked_cut_times.store(1, Ordering::Release);
    b.unknown_total = true;
    b.range_cap = Some(50_000);
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let from = |n: usize| Some(format!("bytes={n}-"));
    let places = [
        CUT,
        CUT + 50_000,
        CUT + 100_000,
        CUT + 150_000,
        CUT + 200_000,
    ];
    assert_eq!(ranges(&b)[1..6], places.map(from));
    assert_eq!(ranges(&b)[6..], [from(SIZE)]);
    // Only the cut was a failure.
    assert_eq!(part.monitor.stats().reconnects, 1);
}

/// Bytes of two files must not become one segment.
#[test]
fn another_file_at_the_same_address_is_an_error() {
    for ranged in [true, false] {
        let longer = |b: &mut ServerBehavior| {
            b.data_v2 = Some(Arc::new(data(SIZE + 1)));
            b.data_change_after = Some(1);
        };
        let tag = |b: &mut ServerBehavior| {
            b.etag = Some("\"one\"".into());
            b.etag_v2 = Some("\"two\"".into());
            b.etag_change_after = Some(1);
        };
        for change in [&longer as &dyn Fn(&mut ServerBehavior), &tag] {
            let mut b = cut(1);
            b.range_supported = ranged;
            change(&mut b);
            let s = TestServer::start(b.clone());
            let mut part = open(&s);
            let (got, error) = part.rest(0);
            assert!(got == b.data[..CUT] && error.is_some(), "{ranged}");
            let last = part.monitor.last_error();
            assert_eq!(last, Some(HttpErrorKind::SourceChanged), "{ranged}");
            assert_eq!(s.requests(), 2);
        }
    }
}

#[test]
fn a_range_from_another_place_is_an_error() {
    let mut b = cut(1);
    b.wrong_range_start_after = Some((1, 100));
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0).0, b.data[..CUT]);
    let last = part.monitor.last_error();
    assert_eq!(last, Some(HttpErrorKind::UnexpectedRange));
}

/// First the server is busy, and then it doesn't take the old login any more.
#[test]
fn the_rest_waits_for_the_server_and_a_new_login() {
    let mut b = cut(1);
    let gate = Arc::new(AtomicBool::new(false));
    b.mid_body_stall_after = Some(1000);
    b.mid_body_stall_times.store(1, Ordering::Release);
    b.release_body = Some(gate.clone());
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    let reader = Arc::downgrade(&part.reader);
    part.reader.on_login(Duration::from_secs(5), move |_| {
        let login = vec![("Authorization".into(), "next".into())];
        reader.upgrade().unwrap().set_headers(login);
    });
    b.fail_503_times.store(2, Ordering::Release);
    *b.required_auth.lock().unwrap() = Some("next".into());
    gate.store(true, Ordering::Release);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let next = Some("next".to_owned());
    // Refused, then busy twice.
    let logins = [None, None, next.clone(), next.clone(), next];
    assert_eq!(*b.seen_auths.lock().unwrap(), logins);
}

#[test]
fn a_cut_part_gives_up_in_time_and_stays_lost() {
    let mut b = cut(1);
    b.fixed_status = Some(503);
    b.fixed_status_after = 1;
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    let (got, error) = part.rest(0);
    assert!(got == b.data[..CUT] && error.is_some());
    let last = Some(HttpErrorKind::RetryExhausted {
        last_status: Some(503),
    });
    assert_eq!(part.monitor.last_error(), last);
    let asked = s.requests();
    assert_eq!(part.rest(CUT), (Vec::new(), error));
    assert_eq!(s.requests(), asked);
}

/// HTTP-D57. The bytes that are here stay readable, an interrupt ends the wait, and the next read goes on.
#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn a_part_survives_an_outage() {
    let mut b = ServerBehavior::new(data(SIZE));
    let gate = Arc::new(AtomicBool::new(false));
    b.mid_body_stall_after = Some(CUT);
    b.mid_body_stall_times.store(1, Ordering::Release);
    b.release_body = Some(gate.clone());
    let s = TestServer::start(b.clone());
    let mut part = open_with(&s, Default::default());
    wait_for_cache(|| part.monitor.stats().bytes_received == CUT as u64);
    part.reader.set_outage(true);
    gate.store(true, Ordering::Release);
    let mut got = vec![0; CUT];
    let mut at = 0;
    while at < CUT {
        at += part.source.read_at(at as u64, &mut got[at..]).unwrap();
    }
    let interrupter = part.interrupter.clone();
    let stop = thread::spawn(move || {
        thread::sleep(Duration::from_millis(600));
        let now = Instant::now();
        interrupter.interrupt();
        now
    });
    let read = part.source.read_at(CUT as u64, &mut [0]);
    assert_eq!(read, Err(IoError::Interrupted));
    assert!(stop.join().unwrap().elapsed() < Duration::from_millis(300));
    assert_eq!(s.requests(), 1);
    part.interrupter.rearm();
    part.reader.set_outage(false);
    let (rest, error) = part.rest(CUT);
    assert_eq!(error, None);
    got.extend(rest);
    assert!(got == *b.data);
    assert_eq!(ranges(&b), [None, Some(format!("bytes={CUT}-"))]);
}

/// Nobody waits for a part that was dropped, also not in the pause before the next try.
#[test]
fn a_dropped_part_asks_no_more() {
    let mut b = cut(1);
    b.fixed_status = Some(503);
    b.fixed_status_after = 1;
    let s = TestServer::start(b);
    let part = open_with(&s, Default::default());
    wait_for_cache(|| s.requests() == 2);
    let cancel = part.source.cancel_handle();
    drop(part);
    wait_for_cache(|| cancel.is_idle());
    let asked = s.requests();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(s.requests(), asked);
}

/// Sends a file of `FRONT` bytes little by little and notes what else it is asked for.
struct Drip {
    client: HttpClient,
    url: String,
    /// So long every answer takes, and each piece of 5,000 bytes of the file, in ms.
    late: Arc<AtomicUsize>,
    pause: Arc<AtomicUsize>,
    /// So much of the file may go out.
    allowed: Arc<AtomicUsize>,
    sent: Arc<AtomicUsize>,
    /// What had been sent when the next file was asked for, or 0.
    asked: Arc<AtomicUsize>,
}
const FRONT: usize = 1_000_000;

impl Drip {
    fn new(allowed: usize) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s = Self {
            client: HttpClient::new(&Default::default()).unwrap(),
            url: format!("http://{}", listener.local_addr().unwrap()),
            late: Default::default(),
            pause: Arc::new(5.into()),
            allowed: Arc::new(allowed.into()),
            sent: Default::default(),
            asked: Default::default(),
        };
        let times = (s.late.clone(), s.pause.clone());
        let counts = (s.allowed.clone(), s.sent.clone(), s.asked.clone());
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let (socket, (late, pause)) = (socket.unwrap(), times.clone());
                let (allowed, sent, asked) = counts.clone();
                std::thread::spawn(move || {
                    Self::serve(socket, (&late, &pause), &allowed, &sent, &asked)
                });
            }
        });
        s
    }
    fn serve(
        mut socket: TcpStream,
        (late, pause): (&AtomicUsize, &AtomicUsize),
        allowed: &AtomicUsize,
        sent: &AtomicUsize,
        asked: &AtomicUsize,
    ) {
        let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
        while let Some(Ok(request)) = lines.next() {
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let front = request.contains("/front");
            let size = if front { FRONT } else { 4 };
            if !front {
                asked.store(sent.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(late.load(Ordering::SeqCst) as u64));
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n");
            let mut left = size;
            let _ = socket.write_all(head.as_bytes());
            while left > 0 {
                if front && sent.load(Ordering::SeqCst) >= allowed.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let n = left.min(5_000);
                if socket.write_all(&vec![1; n]).is_err() {
                    return;
                }
                left -= n;
                if front {
                    sent.fetch_add(n, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(pause.load(Ordering::SeqCst) as u64));
                }
            }
        }
    }
    fn part(&self, path: &str) -> (huitzil_transport_http::HttpPart, Interrupter) {
        let url = format!("{}{path}", self.url);
        let reader = SharedReader::new(&self.client, HttpConfig::new(url.clone()));
        let interrupter = Interrupter::new();
        let part = reader.part(&url, Mode::Progressive, true, interrupter.clone());
        (part.unwrap(), interrupter)
    }
    /// The file and one that comes after it.
    fn two(&self) -> (HttpSource, huitzil_transport_http::HttpPart, Interrupter) {
        self.two_at(0)
    }
    fn two_at(&self, pace: u64) -> (HttpSource, huitzil_transport_http::HttpPart, Interrupter) {
        let front = self.part("/front").0.open().unwrap();
        let (mut next, interrupter) = self.part("/next");
        next.after(&front.monitor(), front.size().unwrap(), pace);
        (front, next, interrupter)
    }
}

/// HTTP-D122.
#[test]
fn a_part_waits_until_the_one_in_front_is_nearly_here() {
    // It takes a second. A server that needs 250 ms for an answer is asked 600 ms before the end.
    for (late, tenths) in [(0, 7..10), (250, 1..7)] {
        let s = Drip::new(FRONT);
        s.late.store(late, Ordering::SeqCst);
        let (_front, next, _) = s.two();
        let mut next = next.open().unwrap();
        assert_eq!(next.read_at(0, &mut [0; 10]).unwrap(), 4);
        let asked = s.asked.load(Ordering::SeqCst) * 10 / FRONT;
        assert!(tenths.contains(&asked), "{late}: {asked}");
    }
}

#[test]
fn a_part_waits_for_none_that_is_too_slow_for_the_film() {
    let s = Drip::new(FRONT);
    // It comes with up to 250 kB/s. That is known after a second.
    s.pause.store(20, Ordering::SeqCst);
    let (_front, next, _) = s.two_at(300_000);
    next.open().unwrap();
    let asked = s.asked.load(Ordering::SeqCst) * 10 / FRONT;
    assert!((1..7).contains(&asked), "{asked}");
}

#[test]
fn a_part_waits_for_none_that_stands_still() {
    let s = Drip::new(FRONT / 4);
    let (_front, next, _) = s.two();
    let start = Instant::now();
    next.open().unwrap();
    assert_eq!(s.asked.load(Ordering::SeqCst), FRONT / 4);
    assert!(start.elapsed() >= Duration::from_millis(500));
}

/// An interrupt is for reads. Whoever no longer wants the part cancels it.
#[test]
fn a_part_that_waits_can_be_stopped() {
    let s = Drip::new(FRONT / 2);
    let (_front, next, interrupter) = s.two();
    let cancel = next.cancel_handle();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(next.open().err()));
    std::thread::sleep(Duration::from_millis(50));
    interrupter.interrupt();
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
    assert!(!cancel.has_asked());
    interrupter.rearm();
    let start = Instant::now();
    cancel.cancel();
    let error = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(start.elapsed() < Duration::from_millis(200));
    assert_eq!(error, Some(IoError::Aborted));
    assert_eq!(s.asked.load(Ordering::SeqCst), 0);
}
