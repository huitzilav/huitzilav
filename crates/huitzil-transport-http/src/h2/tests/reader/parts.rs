// SPDX-License-Identifier: MPL-2.0
//! Playlists and segments over connections that they share (HTTP-D107 to D111). The path of a
//! request says how the server answers it.
use super::*;
use crate::{HttpSource, Interrupter, TransportMonitor};
use huitzil_core::{ByteSource, IoError};
use std::sync::atomic::{AtomicBool, AtomicU64};

const SMALL: u64 = 16 << 10;
const ENDLESS: u64 = 400 << 20;
pub(crate) const LONG: u64 = 6 << 20;
/// Comes in pieces of 32 KiB with such pauses, 6 MB/s at most.
const PACED: u64 = 2 << 20;
const PAUSE: Duration = Duration::from_millis(5);
/// So much comes of an answer that ends too early, and so much was promised.
const CUT: u64 = 600;
const PROMISED: u64 = 1000;

/// Here the server can send a part of it over HTTP/2.
const PIECES: [&str; 7] = [
    "/piece",
    "/long",
    "/long/other",
    "/long/late",
    "/long/turns",
    "/long/made",
    "/long/full",
];

#[derive(Default)]
pub(super) struct History {
    /// What the server could send of an endless answer.
    sent: AtomicU64,
    /// What an answer may have under way at its start.
    window: AtomicU64,
    /// Where `/away` leads to.
    location: Mutex<String>,
    /// Where the answers with the rest of something began.
    pub(super) places: Mutex<Vec<u64>>,
    /// The server has found the rest of `/long/late`.
    pub(super) found: AtomicBool,
    /// Paths over HTTP/2 in the order in which they were asked for.
    asked: Mutex<Vec<String>>,
}

/// The status and how much is promised, sent before the first pause and sent in all.
fn plan(path: &str, login: bool) -> (u16, u64, u64) {
    match path {
        "/endless" => (200, ENDLESS, ENDLESS),
        "/paced" => (200, PACED, PACED),
        path if path.starts_with("/long") => (200, LONG, LONG),
        "/short" | "/cut" | "/stall" | "/gone" => (200, PROMISED, CUT),
        "/full" => (200, CUT, CUT),
        "/away" if login => (302, 0, 0),
        "/away" => (401, 0, 0),
        "/busy" => (503, 0, 0),
        "/missing" => (404, 0, 0),
        _ => (200, SMALL, SMALL),
    }
}

/// Here every answer is whole, and `/gone` and `/full` aren't there.
pub(super) fn classic(mut r: BufReader<Peer>, log: &Log) -> std::io::Result<()> {
    loop {
        let (mut path, mut login, mut from) = (String::new(), false, None);
        loop {
            let mut line = String::new();
            if r.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line == "\r\n" {
                break;
            }
            if path.is_empty() {
                path = line.split(' ').nth(1).unwrap().to_owned();
            }
            let line = line.to_lowercase();
            login |= line.starts_with("x-login:");
            if let Some(v) = line.strip_prefix("range:") {
                from = Some(range(v));
            }
        }
        let (status, size, _) = plan(&path, login);
        if path == "/gone" || path == "/full" {
            r.get_mut()
                .write_all(b"HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        }
        let from = from.filter(|_| status == 200 && path != "/whole");
        let (at, end) = from.map_or((0, size), |(at, end)| (at, end.min(size)));
        if from.is_some() {
            let last = end - 1;
            let place = format!("Content-Range: bytes {at}-{last}/{size}\r\n");
            log.parts.places.lock().unwrap().push(at);
            write!(r.get_mut(), "HTTP/1.1 206 Rest\r\n{place}")?;
        } else {
            write!(r.get_mut(), "HTTP/1.1 {status} Answer\r\n")?;
        }
        write!(
            r.get_mut(),
            "Content-Length: {}\r\nLocation: {}\r\n\r\n",
            end - at,
            log.parts.location.lock().unwrap()
        )?;
        r.get_mut().write_all(&bytes(at, end))?;
        r.get_mut().flush()?;
    }
}

struct Answer {
    stream: ::h2::SendStream<Bytes>,
    path: String,
    at: u64,
    end: u64,
    /// When all of it was sent, or the last piece of `/paced`.
    sent: Option<Instant>,
}
impl Answer {
    /// Whether there is more to do.
    fn go_on(&mut self, log: &Log, cx: &mut Context) -> bool {
        while self.at < self.end {
            if self.path == "/paced" && self.sent.is_some_and(|at| at.elapsed() < PAUSE) {
                return true;
            }
            let n = (self.end - self.at).min(32 << 10);
            self.stream.reserve_capacity(n as usize);
            let ready = match self.stream.poll_capacity(cx) {
                Poll::Ready(Some(Ok(ready))) => ready as u64,
                Poll::Ready(_) => return false,
                Poll::Pending if self.stream.capacity() > 0 => self.stream.capacity() as u64,
                Poll::Pending => return true,
            };
            let data = bytes(self.at, self.at + ready.min(n));
            self.at += data.len() as u64;
            if self.path == "/endless" {
                log.parts.sent.fetch_add(data.len() as u64, Relaxed);
            }
            if self.path == "/paced" {
                self.sent = Some(Instant::now());
            }
            let last = self.at == self.end && self.end != CUT;
            if self.stream.send_data(data.into(), last).is_err() {
                return false;
            }
        }
        match &*self.path {
            "/short" => drop(self.stream.send_data(Bytes::new(), true)),
            // Any sooner, and it could overtake the head.
            "/cut" | "/full" if self.sent.is_some_and(|at| at.elapsed() > SOON) => {
                self.stream.send_reset(Reason::INTERNAL_ERROR)
            }
            "/cut" | "/full" => {
                self.sent.get_or_insert_with(Instant::now);
                return true;
            }
            "/gone" => drop(self.stream.send_data(Bytes::new(), true)),
            _ => return self.path == "/stall",
        }
        false
    }
}

pub(super) fn serve(
    id: usize,
    mut conn: server::Connection<wire::Wire, Bytes>,
    log: Arc<Log>,
    cx: &mut Context,
) {
    let mut answers = Vec::<Answer>::new();
    let mut held = Vec::new();
    while !log.stop.load(Relaxed) {
        // Not even a ping gets through.
        if id <= log.forgotten.load(Relaxed) {
            thread::park_timeout(Duration::from_millis(5));
            continue;
        }
        answers.retain_mut(|a| a.go_on(&log, cx));
        let (req, mut response) = match conn.poll_accept(cx) {
            Poll::Ready(Some(Ok(pair))) => pair,
            Poll::Pending => {
                thread::park_timeout(Duration::from_millis(5));
                continue;
            }
            _ => break,
        };
        log.requests.fetch_add(1, Relaxed);
        let path = req.uri().path().to_owned();
        log.parts.asked.lock().unwrap().push(path.clone());
        let asked = req.headers().get("range");
        if path == "/never" || path == "/long/never" && asked.is_some() {
            held.push(response);
            continue;
        }
        while path == "/long/late" && asked.is_some() && !log.parts.found.load(Relaxed) {
            thread::park_timeout(Duration::from_millis(5));
        }
        let (mut status, mut promised, mut end) =
            plan(&path, req.headers().contains_key("x-login"));
        let (mut at, mut place) = (0, String::new());
        if let Some(asked) = asked.filter(|_| PIECES.contains(&&*path)) {
            let size = end;
            (at, end) = range(asked.to_str().unwrap());
            end = end.min(size);
            (status, promised) = (206, end - at);
            place = format!("bytes {at}-{}/{size}", end - 1);
            log.parts.places.lock().unwrap().push(at);
        }
        let tag = ["\"a\"", "\"b\""][usize::from(path == "/long/other")];
        let head = http::Response::builder()
            .status(status)
            .header("content-length", promised)
            .header("content-range", place)
            .header("etag", tag)
            .header("alt-svc", log.announced())
            .header("location", &*log.parts.location.lock().unwrap())
            .body(())
            .unwrap();
        let Ok(mut stream) = response.send_response(head, end == 0) else {
            continue;
        };
        if path == "/window" {
            stream.reserve_capacity(1 << 30);
            log.parts.window.store(stream.capacity() as u64, Relaxed);
        }
        if end > 0 {
            answers.push(Answer {
                stream,
                path,
                at,
                end,
                sent: None,
            });
        }
    }
    log.closed_by_client.fetch_add(1, Relaxed);
}

/// A server for parts whose client waits no longer than `timeout_ms` for bytes.
fn server(h2: bool, timeout_ms: u32) -> Server {
    let (mut cfg, der) = certificate();
    if !h2 {
        cfg.alpn_protocols.remove(0);
    }
    let client = HttpClientConfig {
        tls_roots: TlsRoots::Custom(vec![der]),
        read_timeout_ms: timeout_ms,
        stall_timeout_ms: timeout_ms,
        ..Default::default()
    };
    Server::configured(Mode::Parts, cfg, client)
}
impl Server {
    fn part(&self, path: &str, buffer: u32) -> (HttpSource, TransportMonitor) {
        let reader = self.reader_with(|cfg| {
            cfg.headers = vec![("x-login".into(), "yes".into())];
            cfg.stream_buffer = buffer;
        });
        let url = format!("https://{}{path}", self.addr);
        let mode = crate::Mode::Progressive;
        let mut part = reader.part(&url, mode, false, Interrupter::new()).unwrap();
        part.resume_after_cut();
        let monitor = part.monitor();
        (part.open().unwrap(), monitor)
    }
    fn fetch(&self, path: &str) {
        check_part(&mut self.part(path, 1 << 20).0, 0, SMALL, true);
    }
}
/// Reads on from `at`, and up to the end if this is it.
pub(crate) fn check_part(source: &mut HttpSource, at: u64, n: u64, whole: bool) {
    let mut data = vec![0; n as usize];
    let mut got = 0;
    while got < data.len() {
        let more = source.read_at(at + got as u64, &mut data[got..]).unwrap();
        assert!(more > 0, "ends at {}", at + got as u64);
        got += more;
    }
    assert!(data == bytes(at, at + n), "wrong data at {at}");
    if whole {
        assert_eq!(source.read_at(at + n, &mut [0]).unwrap(), 0);
    }
}
/// An answer that stops after `CUT` of `PROMISED` bytes, and nobody has the rest. The error stays.
pub(crate) fn check_lost(source: &mut HttpSource, monitor: &TransportMonitor, why: HttpErrorKind) {
    // A reset can overtake the last bytes.
    let (mut at, mut errors) = (0, 0);
    while errors < 2 {
        match source.read_at(at, &mut [0; 100]) {
            Ok(n) => {
                assert!(n > 0 && errors == 0, "the end at {at}");
                at += n as u64;
            }
            Err(IoError::Other(_)) => errors += 1,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(at <= CUT);
    assert_eq!(monitor.last_error(), Some(why));
}

/// HTTP-D118: one request and its bytes, or an error. Nobody tries it again in another way.
#[test]
fn a_piece_of_a_file() {
    for h2 in [true, false] {
        let s = server(h2, 3000);
        let piece = |path: &str, file| {
            let url = format!("https://{}{path}", s.addr);
            let (reader, mode) = (s.reader_with(|_| {}), crate::Mode::Progressive);
            let mut part = reader.part(&url, mode, false, Interrupter::new()).unwrap();
            part.only(5_000..9_001, file);
            let monitor = part.monitor();
            (part.open(), monitor)
        };
        for file in [None, Some(SMALL)] {
            let mut source = piece("/piece", file).0.unwrap();
            assert_eq!(source.size(), Some(4_001));
            let mut data = vec![0; 5_000];
            let mut got = 0;
            while let n @ 1.. = source.read_at(got as u64, &mut data[got..]).unwrap() {
                got += n;
            }
            assert!(data[..got] == bytes(5_000, 9_001), "{h2} {got}");
        }
        for (path, file) in [("/piece", Some(SMALL + 1)), ("/whole", None)] {
            let (source, monitor) = piece(path, file);
            assert!(source.is_err(), "{h2} {path}");
            assert_eq!(monitor.last_error(), Some(HttpErrorKind::UnexpectedRange));
            assert_eq!(monitor.stats().requests, 1);
        }
        let busy = HttpErrorKind::RetryExhausted {
            last_status: Some(503),
        };
        for (path, error) in [("/missing", HttpErrorKind::NotFound), ("/busy", busy)] {
            let (source, monitor) = piece(path, None);
            assert!(source.is_err(), "{h2} {path}");
            assert_eq!(monitor.last_error(), Some(error));
            assert_eq!(monitor.stats().requests, 1);
        }
        assert_eq!(s.log.classic.load(Relaxed) > 0, !h2);
    }
}

/// HTTP-D105: on a connection they share, the small answer isn't to come behind the large one.
#[test]
fn of_two_the_small_one_goes_first() {
    let s = server(true, 3000);
    s.fetch("/list");
    let ask = |path: &str, turn| {
        let url = format!("https://{}{path}", s.addr);
        let (reader, mode) = (s.reader_with(|_| {}), crate::Mode::Progressive);
        let mut part = reader.part(&url, mode, false, Interrupter::new()).unwrap();
        part.set_turn(turn);
        part.open().unwrap()
    };
    let (large, small) = crate::ConnectionTurn::pair();
    thread::scope(|t| {
        t.spawn(|| ask("/large", large));
        thread::sleep(Duration::from_millis(30));
        ask("/small", small);
    });
    let asked = s.log.parts.asked.lock().unwrap().clone();
    assert_eq!(asked, ["/list", "/small", "/large"]);
    // Nobody waits for one that doesn't come.
    quick(Duration::from_millis(500), || {
        let (large, small) = crate::ConnectionTurn::pair();
        drop(small.clone());
        let start = Instant::now();
        thread::scope(|t| {
            t.spawn(|| ask("/large", large));
            drop(small);
        });
        (start.elapsed(), ())
    });
}

/// HTTP-D109: it takes neither the 30 s after which a request counts as lost nor another protocol.
#[test]
fn a_dead_connection_costs_a_moment() {
    quick(Duration::from_secs(1), || {
        let s = server(true, 30_000);
        s.fetch("/one");
        s.log.forgotten.store(1, Relaxed);
        let start = Instant::now();
        s.fetch("/two");
        s.fetch("/three");
        assert_eq!(s.log.accepted.load(Relaxed), 2);
        assert_eq!(s.log.classic.load(Relaxed), 0);
        (start.elapsed(), ())
    });
}

/// HTTP-D109: a server that takes its time still answers pings, so it keeps its connection.
#[test]
fn a_slow_server_keeps_its_connection() {
    let s = server(true, 1000);
    s.fetch("/one");
    let (_, stats) = s.part("/never", 1 << 20);
    // Then the request went out once more, over HTTP/1.1.
    assert_eq!(s.log.accepted.load(Relaxed), 2);
    assert_eq!(s.log.classic.load(Relaxed), 1);
    assert_eq!(stats.stats().requests, 2);
}

/// HTTP-D109: the next request doesn't wait on a connection that let one down.
#[test]
fn a_connection_that_ran_into_a_timeout_is_closed() {
    let s = server(true, 300);
    s.part("/never", 1 << 20);
    let closed = |n| {
        let start = Instant::now();
        while s.log.closed_by_client.load(Relaxed) < n {
            assert!(start.elapsed() < Duration::from_secs(5), "{n}");
            thread::sleep(Duration::from_millis(5));
        }
    };
    closed(1);
    let (mut source, _) = s.part("/stall", 1 << 20);
    check_part(&mut source, 0, PROMISED, true);
    drop(source);
    closed(2);
    s.fetch("/two");
    // Two of them over HTTP/1.1: for the first answer, and for the rest of the second one.
    assert_eq!(s.log.accepted.load(Relaxed), 5);
}

/// HTTP-D107: what a foreign host does over HTTP/1.1 says nothing about the first request.
#[test]
fn a_redirect_into_the_fallback_keeps_the_login() {
    let foreign = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let s = server(true, 3000);
    let target = format!("http://{}/x", foreign.local_addr().unwrap());
    *s.log.parts.location.lock().unwrap() = target.clone();
    let answers = thread::spawn(move || {
        let mut r = BufReader::new(foreign.accept().unwrap().0);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(r.read_line(&mut request).unwrap(), 0);
        }
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {SMALL}\r\n\r\n");
        r.get_mut().write_all(head.as_bytes()).unwrap();
        r.get_mut().write_all(&bytes(0, SMALL)).unwrap();
        request.to_lowercase()
    });
    let (mut source, _) = s.part("/away", 1 << 20);
    check_part(&mut source, 0, SMALL, true);
    assert_eq!(source.final_url(), target);
    assert!(!source.part_trusted());
    assert!(!answers.join().unwrap().contains("x-login"));
}

/// HTTP-D116: the rest is asked for at the first address, which wants its login again.
#[test]
fn a_cut_after_a_redirect_keeps_the_login() {
    let s = server(true, 3000);
    let target = format!("https://localhost:{}/cut", s.addr.port());
    *s.log.parts.location.lock().unwrap() = target.clone();
    let (mut source, _) = s.part("/away", 1 << 20);
    assert_eq!(source.final_url(), target);
    assert_eq!(s.log.classic.load(Relaxed), 0);
    check_part(&mut source, 0, PROMISED, true);
    assert!(!source.part_trusted());
    assert_eq!(*s.log.parts.places.lock().unwrap(), [CUT]);
}

/// Everything that was promised is here, and only the end mark isn't.
#[test]
fn a_whole_answer_without_its_end_is_whole() {
    let s = server(true, 3000);
    let (mut source, stats) = s.part("/full", 1 << 20);
    check_part(&mut source, 0, CUT, true);
    assert_eq!(stats.stats().requests, 1);
    assert_eq!(stats.last_error(), None);
}

/// HTTP-D108.
#[test]
fn an_answer_that_nobody_reads_stays_within_its_buffer() {
    let s = server(true, 3000);
    let limit = 1 << 20;
    let (mut endless, monitor) = s.part("/endless", limit as u32);
    let _others = [(); 2].map(|()| s.part("/endless", limit as u32));
    let sent = || s.log.parts.sent.load(Relaxed);
    for round in 0..3 {
        // One more on the same connection goes on.
        s.fetch("/one");
        thread::sleep(Duration::from_millis(100));
        let (read, buffered) = (round * (3 << 20), monitor.stats().buffered_bytes);
        assert!(
            sent() <= read + 3 * (limit + (128 << 10)),
            "{round}: {}",
            sent()
        );
        assert!((1..=limit).contains(&buffered), "{round}: {buffered}");
        check_part(&mut endless, read, 3 << 20, false);
    }
    drop(endless);
    s.fetch("/two");
    assert_eq!(monitor.stats().buffered_bytes, 0);
    assert_eq!(s.log.accepted.load(Relaxed), 1);
}

/// HTTP-D52: how long bytes were coming, without the time in which nobody made room for them.
#[test]
fn receiving_takes_time_and_a_full_buffer_does_not() {
    let s = server(true, 3000);
    let (mut source, monitor) = s.part("/endless", 1 << 20);
    check_part(&mut source, 0, 8 << 20, false);
    let time = || monitor.stats().download_time;
    assert!(time() > Duration::ZERO);
    let mut received = 0;
    while received != monitor.stats().bytes_received {
        received = monitor.stats().bytes_received;
        thread::sleep(Duration::from_millis(200));
    }
    let before = time();
    thread::sleep(Duration::from_millis(1000));
    check_part(&mut source, 8 << 20, 2 << 20, false);
    let more = time() - before;
    assert!(more < Duration::from_millis(500), "{more:?}");
}

/// HTTP-D123: everything beyond that would only make later answers wait.
#[test]
fn only_what_the_line_needs_is_under_way() {
    let s = server(true, 3000);
    let window = |buffer| {
        check_part(&mut s.part("/window", buffer).0, 0, SMALL, true);
        s.log.parts.window.load(Relaxed)
    };
    assert!(window(4096) <= 64 << 10);
    // Nothing is known about the speed yet.
    assert_eq!(window(16 << 20), 1 << 20);
    check_part(&mut s.part("/paced", 16 << 20).0, 0, PACED, true);
    let paced = window(16 << 20);
    assert!((1..=512 << 10).contains(&paced), "{paced}");
}

/// A line to the server that brings `rate` bytes per ms. Everything else waits in front of it.
fn slow_line(server: SocketAddr, rate: u64) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for client in listener.incoming() {
            let (mut client, mut far) = (client.unwrap(), TcpStream::connect(server).unwrap());
            let mut up = (client.try_clone().unwrap(), far.try_clone().unwrap());
            thread::spawn(move || std::io::copy(&mut up.0, &mut up.1));
            thread::spawn(move || {
                let (mut data, mut due) = ([0; 16 << 10], Instant::now());
                while let Ok(n @ 1..) = far.read(&mut data) {
                    due = due.max(Instant::now()) + Duration::from_micros(n as u64 * 1000 / rate);
                    thread::sleep(due.saturating_duration_since(Instant::now()));
                    if client.write_all(&data[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    address
}

/// HTTP-D122 and HTTP-D123: whether more answers at once would bring more.
#[test]
fn a_part_knows_whether_the_line_is_busy() {
    for h2 in [true, false] {
        let mut s = server(h2, 3000);
        let address = s.addr;
        s.addr = slow_line(address, 4_000);
        let (mut source, monitor) = s.part("/long", 16 << 20);
        let busy = || monitor.inner.line.lock().unwrap().as_ref()?.busy();
        let most = LONG * 3 / 4;
        check_part(&mut source, 0, most, false);
        // Nobody knows over HTTP/1.1.
        assert_eq!(busy(), h2.then_some(true));
        check_part(&mut source, most, LONG - most, true);
        // The connection no longer brings it.
        assert_eq!(busy(), None);
        s.addr = address;
    }
}

/// HTTP-D122 and HTTP-D123: the list and the request for the first segment find a quiet line, and their pings are quick.
#[test]
fn a_part_waits_on_a_line_that_was_quiet_before() {
    let mut s = server(true, 20_000);
    let address = s.addr;
    s.addr = slow_line(address, 625);
    check_part(&mut s.part("/list", 16 << 20).0, 0, SMALL, true);
    thread::sleep(Duration::from_millis(100));
    let (_front, monitor) = s.part("/long", 16 << 20);
    let busy = || monitor.inner.line.lock().unwrap().as_ref()?.busy();
    let url = format!("https://{}/next", s.addr);
    let mut next = s
        .reader_with(|cfg| cfg.stream_buffer = 16 << 20)
        .part(&url, crate::Mode::Progressive, false, Interrupter::new())
        .unwrap();
    // The line brings 1.25 times what the film needs.
    next.after(&monitor, LONG, 500_000);
    let cancel = next.cancel_handle();
    let opened = thread::spawn(move || next.open().map(drop));
    // The ping that went out after 500 ms waits behind 1 MiB.
    thread::sleep(Duration::from_millis(1_000));
    assert_eq!(busy(), Some(true));
    thread::sleep(Duration::from_millis(1_500));
    assert!(!cancel.has_asked());
    cancel.cancel();
    assert!(opened.join().unwrap().is_err());
    s.addr = address;
}

/// HTTP-D110.
#[test]
fn a_server_without_http2_is_asked_once() {
    let s = server(false, 3000);
    for _ in 0..5 {
        s.fetch("/one");
    }
    assert_eq!(s.log.accepted.load(Relaxed), 1);
}

/// HTTP-D111, HTTP-D116: the rest comes over HTTP/1.1, and the shared connection stays for the next ones.
#[test]
fn an_answer_that_ends_early_goes_on() {
    let s = server(true, 3000);
    for path in ["/short", "/cut"] {
        let (mut source, monitor) = s.part(path, 1 << 20);
        check_part(&mut source, 0, PROMISED, true);
        let stats = monitor.stats();
        // A reset can overtake the last bytes.
        assert!(stats.bytes_received >= PROMISED && stats.reconnects == 1);
        assert_eq!(monitor.last_error(), None);
    }
    assert_eq!(s.log.parts.places.lock().unwrap()[0], CUT);
    let (mut source, monitor) = s.part("/gone", 1 << 20);
    check_lost(&mut source, &monitor, HttpErrorKind::NotFound);
    s.fetch("/one");
    assert_eq!(s.log.accepted.load(Relaxed), 2);
}

/// HTTP-D57: the network is gone at once, not only when the server was silent for too long.
#[test]
#[cfg(any(debug_assertions, feature = "outage"))]
fn an_outage_cuts_a_part() {
    let s = server(true, 30_000);
    let reader = s.reader();
    let interrupter = Interrupter::new();
    let url = format!("https://{}/stall", s.addr);
    let mode = crate::Mode::Progressive;
    let mut part = reader.part(&url, mode, false, interrupter.clone()).unwrap();
    part.resume_after_cut();
    let mut source = part.open().unwrap();
    check_part(&mut source, 0, CUT, false);
    reader.set_outage(true);
    let stop = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        interrupter.interrupt();
        interrupter
    });
    let read = source.read_at(CUT, &mut [0]);
    assert!(matches!(read, Err(IoError::Interrupted)), "{read:?}");
    assert_eq!(s.log.classic.load(Relaxed), 0);
    stop.join().unwrap().rearm();
    reader.set_outage(false);
    let start = Instant::now();
    check_part(&mut source, CUT, PROMISED - CUT, true);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(*s.log.parts.places.lock().unwrap(), [CUT]);
}

/// HTTP-D114: whoever waits for a silent server hears at once that nobody wants the answer any more,
/// also if that comes just when the wait begins.
#[test]
fn an_interrupt_ends_a_wait_at_once() {
    const ROUNDS: u32 = 200;
    let s = server(true, 30_000);
    s.fetch("/one");
    let interrupter = Interrupter::new();
    let start = |path: &str| {
        let url = format!("https://{}{path}", s.addr);
        let reader = s.reader_with(|_| ());
        let mode = crate::Mode::Progressive;
        reader.part(&url, mode, false, interrupter.clone()).unwrap()
    };
    let part = start("/stall");
    let cancel = part.cancel_handle();
    let mut source = part.open().unwrap();
    check_part(&mut source, 0, CUT, false);
    // How long `wait` goes on after `stop`, which comes a little later each time.
    let late = |i: u32, stop: &(dyn Fn() + Sync), wait: &mut dyn FnMut()| {
        thread::scope(|scope| {
            let stopped = scope.spawn(move || {
                let begin = Instant::now();
                while begin.elapsed() < Duration::from_micros((i % 50).into()) {}
                let now = Instant::now();
                stop();
                now
            });
            wait();
            let end = Instant::now();
            end.saturating_duration_since(stopped.join().unwrap())
        })
    };
    quick(Duration::from_secs(1), || {
        let mut all = Duration::ZERO;
        for i in 0..ROUNDS {
            all += late(i, &|| interrupter.interrupt(), &mut || {
                let read = source.read_at(CUT, &mut [0]);
                assert!(matches!(read, Err(IoError::Interrupted)), "{read:?}");
            });
            interrupter.rearm();
        }
        (all, ())
    });
    let took = late(0, &|| cancel.cancel(), &mut || {
        let read = source.read_at(CUT, &mut [0]);
        assert!(matches!(read, Err(IoError::Aborted)), "{read:?}");
    });
    assert!(took < Duration::from_secs(5), "{took:?}");
    for i in 0..20 {
        let part = start("/never");
        let cancel = part.cancel_handle();
        let mut part = Some(part);
        let took = late(i, &|| cancel.cancel(), &mut || {
            assert!(part.take().unwrap().open().is_err());
        });
        assert!(took < Duration::from_secs(5), "{took:?}");
    }
}
