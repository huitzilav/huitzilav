// SPDX-License-Identifier: MPL-2.0
//! Exercise the public shared reader against both sides of ALPN.
use super::*;
use crate::{HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, SharedReader, TlsRoots};
use ::h2::server;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicUsize};
mod exact;
#[cfg(feature = "http3")]
mod http3;
mod long;
mod opening;
mod outage;
mod pages;
pub(crate) mod parts;
mod single;
const SIZE: u64 = (32 << 20) + 71;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Normal,
    Pages(bool),
    Outage,
    Slow,
    /// One part of the file never comes, although the answers for it begin.
    Never,
    Ranges(long::Case),
    Opening(opening::Case),
    /// Whether it speaks HTTP/2.
    Single(bool),
    One,
    Required,
    LateRequired,
    LateLogin,
    Redirect,
    NoRange,
    Refuse,
    AlwaysRefuse,
    Cut,
    GoAway,
    Login,
    BadStart,
    BadSize,
    Changed,
    Long,
    Short,
    Silent,
    Parts,
}
struct Log {
    /// The answer that stopped part way, and everything asked for after it.
    asked: Mutex<Vec<(u64, u64)>>,
    accepted: AtomicUsize,
    /// Connections up to this number get no answers any more.
    forgotten: AtomicUsize,
    /// Those up to this number are closed.
    closed: AtomicUsize,
    /// Ordinary requests close to the announced pages.
    strays: AtomicUsize,
    mode: Mode,
    ranges_seen: Mutex<Vec<(u64, u64)>>,
    ranges: long::History,
    opening: opening::History,
    single: single::History,
    parts: parts::History,
    /// Connections over HTTP/2 that ended while the server was still there.
    closed_by_client: AtomicUsize,
    requests: AtomicUsize,
    classic: AtomicUsize,
    starts: Mutex<Vec<usize>>,
    silent: AtomicUsize,
    short: Mutex<Vec<(u64, u64)>>,
    stalled: AtomicUsize,
    cut: AtomicBool,
    stop: AtomicBool,
    /// Where it announces HTTP/3. Then the reader may use it.
    http3: AtomicU16,
}
impl Log {
    fn announced(&self) -> String {
        match self.http3.load(Relaxed) {
            0 => "clear".into(),
            port => format!("h3=\":{port}\"; ma=3600"),
        }
    }
}
struct Server {
    addr: SocketAddr,
    log: Arc<Log>,
    client: HttpClient,
    task: Option<thread::JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.log.stop.store(true, Relaxed);
        drop(TcpStream::connect(self.addr));
        self.task.take().unwrap().join().unwrap();
    }
}
impl Server {
    fn new(mode: Mode) -> Self {
        let (mut cfg, der) = certificate();
        if matches!(mode, Mode::One | Mode::Pages(false) | Mode::Single(false)) {
            cfg.alpn_protocols.remove(0);
        }
        Self::configured(
            mode,
            cfg,
            HttpClientConfig {
                tls_roots: TlsRoots::Custom(vec![der]),
                read_timeout_ms: 3000,
                stall_timeout_ms: 3000,
                ..Default::default()
            },
        )
    }
    fn configured(mode: Mode, cfg: rustls::ServerConfig, client: HttpClientConfig) -> Self {
        let cfg = Arc::new(cfg);
        let client = HttpClient::new(&client).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Log {
            asked: Default::default(),
            accepted: Default::default(),
            forgotten: Default::default(),
            closed: Default::default(),
            strays: Default::default(),
            mode,
            ranges_seen: Default::default(),
            ranges: Default::default(),
            opening: Default::default(),
            single: Default::default(),
            parts: Default::default(),
            closed_by_client: Default::default(),
            requests: Default::default(),
            classic: Default::default(),
            starts: Default::default(),
            silent: Default::default(),
            short: Default::default(),
            stalled: Default::default(),
            cut: Default::default(),
            stop: Default::default(),
            http3: Default::default(),
        });
        let state = log.clone();
        let task = thread::spawn(move || {
            for (id, tcp) in (1..).zip(listener.incoming().flatten()) {
                if state.stop.load(Relaxed) {
                    return;
                }
                state.accepted.store(id, Relaxed);
                let (log, cfg) = (state.clone(), cfg.clone());
                let accepted = Instant::now();
                thread::spawn(move || {
                    tcp.set_nodelay(true).unwrap();
                    if opening::ends_before_tls(&log, id) {
                        return;
                    }
                    let mut tls = rustls::ServerConnection::new(cfg).unwrap();
                    let mut transport = crate::tls_record::Handshake::new(&tcp);
                    while tls.is_handshaking() {
                        if tls.complete_io(&mut transport).is_err() {
                            return;
                        }
                    }
                    if tls.alpn_protocol() == Some(b"h2") {
                        serve(
                            id,
                            wire::Wire::new(tcp, tls.into(), Default::default(), Duration::ZERO)
                                .unwrap(),
                            log,
                            accepted,
                        );
                    } else {
                        log.classic.fetch_add(1, Relaxed);
                        let _ = classic(Peer::new(tls, tcp), &log, id);
                    }
                });
            }
        });
        Self {
            addr,
            log,
            client,
            task: Some(task),
        }
    }
    fn reader(&self) -> Arc<SharedReader> {
        self.reader_with(|_| {})
    }
    fn reader_with(&self, change: impl FnOnce(&mut HttpConfig)) -> Arc<SharedReader> {
        let mut cfg = HttpConfig::new(format!("https://{}/file", self.addr));
        cfg.http2 = true;
        #[cfg(feature = "http3")]
        {
            cfg.http3 = self.log.http3.load(Relaxed) != 0;
        }
        cfg.own_connections = true;
        cfg.warm_open_connection = true;
        cfg.stream_buffer = if self.log.mode.stops() || matches!(self.log.mode, Mode::Pages(_)) {
            512 << 10
        } else {
            1 << 20
        };
        cfg.retry.total_window_ms = if self.log.mode == Mode::Never {
            1000
        } else {
            20_000
        };
        cfg.retry.backoff_base_ms = 5;
        change(&mut cfg);
        Arc::new(SharedReader::new(&self.client, cfg))
    }
    fn open(&self) -> Arc<SharedReader> {
        let r = self.reader();
        assert_eq!(r.open(), Ok(SIZE), "{:?}", self.log.mode);
        r
    }
}
fn range(range: &str) -> (u64, u64) {
    let (a, b) = range
        .trim()
        .strip_prefix("bytes=")
        .unwrap()
        .split_once('-')
        .unwrap();
    if a.is_empty() {
        return (SIZE - b.parse::<u64>().unwrap(), SIZE);
    }
    (
        a.parse().unwrap(),
        if b.is_empty() {
            SIZE
        } else {
            (b.parse::<u64>().unwrap() + 1).min(SIZE)
        },
    )
}
fn bytes(a: u64, b: u64) -> Vec<u8> {
    (a..b).map(|n| (n ^ (n >> 9) ^ (n >> 17)) as u8).collect()
}
fn classic(peer: Peer, log: &Log, id: usize) -> std::io::Result<()> {
    let mode = log.mode;
    let mut r = BufReader::new(peer);
    if matches!(mode, Mode::Pages(_)) {
        return pages::classic(r, log, id);
    }
    if matches!(mode, Mode::Single(_)) {
        return single::classic(r, log);
    }
    if mode == Mode::Parts {
        return parts::classic(r, log);
    }
    loop {
        let mut bounds = (0, SIZE);
        loop {
            let mut line = String::new();
            if r.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_lowercase().strip_prefix("range:") {
                bounds = range(v)
            }
        }
        if id <= log.forgotten.load(Relaxed) {
            return std::io::copy(&mut r, &mut std::io::sink()).map(|_| ());
        }
        let (a, b) = bounds;
        let from = log.prefix(id, a, b);
        if from == a && mode == Mode::Outage {
            return std::io::copy(&mut r, &mut std::io::sink()).map(|_| ());
        }
        if mode == Mode::NoRange {
            write!(
                r.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\n\r\n"
            )?;
            for i in (0..SIZE).step_by(65536) {
                r.get_mut().write_all(&bytes(i, (i + 65536).min(SIZE)))?;
            }
        } else {
            write!(
                r.get_mut(),
                "HTTP/1.1 206 OK\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{}/{SIZE}\r\nETag: \"one\"\r\nAlt-Svc: {}\r\n\r\n",
                b - a,
                b - 1,
                log.announced()
            )?;
            if from < b {
                r.get_mut().write_all(&bytes(a, from))?;
                r.get_mut().flush()?;
                if mode != Mode::Slow {
                    return std::io::copy(&mut r, &mut std::io::sink()).map(|_| ());
                }
                thread::sleep(Duration::from_secs(3));
            }
            r.get_mut()
                .write_all(&bytes(if from == b { a } else { from }, b))?;
        }
        r.get_mut().flush()?;
    }
}
fn serve(id: usize, wire: wire::Wire, log: Arc<Log>, accepted: Instant) {
    let w = Waker::from(Arc::new(Unpark(thread::current())));
    let cx = &mut Context::from_waker(&w);
    let mut handshake = Box::pin(
        server::Builder::new()
            .max_concurrent_streams(
                if log.mode.stops() || matches!(log.mode, Mode::Pages(_) | Mode::Parts) {
                    16
                } else {
                    2
                },
            )
            // More than any window here, which would hide them otherwise.
            .max_send_buffer_size(64 << 20)
            .handshake::<_, Bytes>(wire),
    );
    let mut conn = loop {
        match handshake.as_mut().poll(cx) {
            Poll::Ready(Ok(c)) => break c,
            Poll::Pending => thread::park(),
            _ => return,
        }
    };
    if let Mode::Ranges(case) = log.mode {
        return long::serve(id, conn, log, cx, case, accepted);
    }
    if let Mode::Opening(case) = log.mode {
        return opening::serve(id, conn, log, cx, case);
    }
    if matches!(log.mode, Mode::Single(_)) {
        return single::serve(conn, log, cx);
    }
    if log.mode == Mode::Parts {
        return parts::serve(id, conn, log, cx);
    }
    let mut held: Vec<(server::SendResponse<Bytes>, u64, u64)> = Vec::new();
    let mut pending = Vec::new();
    let mut delayed: Vec<(Instant, ::h2::SendStream<Bytes>, u64, u64)> = Vec::new();
    let mut count = 0;
    while !log.stop.load(Relaxed) {
        while log.mode == Mode::Slow
            && delayed
                .first()
                .is_some_and(|d| d.0.elapsed() >= Duration::from_secs(3))
        {
            let (_, mut stream, from, end) = delayed.remove(0);
            let _ = stream.send_data(bytes(from, end).into(), true);
        }
        if !held.is_empty() && pages::answers(&log) {
            for (mut response, a, b) in held.drain(..) {
                let head = http::Response::builder()
                    .status(206)
                    .header("content-range", format!("bytes {a}-{}/{SIZE}", b - 1))
                    .header("etag", "\"one\"")
                    .body(())
                    .unwrap();
                if let Ok(mut stream) = response.send_response(head, false) {
                    let _ = stream.send_data(bytes(a, b).into(), true);
                }
            }
        }
        if id <= log.closed.load(Relaxed) {
            return;
        }
        // Not even a ping gets through.
        if id <= log.forgotten.load(Relaxed) {
            thread::park_timeout(Duration::from_millis(100));
            continue;
        }
        let (req, mut response) = match conn.poll_accept(cx) {
            Poll::Ready(Some(Ok(pair))) => pair,
            Poll::Pending => {
                thread::park_timeout(Duration::from_millis(100));
                continue;
            }
            _ => return,
        };
        let n = log.requests.fetch_add(1, Relaxed);
        count += 1;
        let Some(range_hdr) = req.headers().get("range") else {
            let len = 16 << 10;
            let head = http::Response::builder()
                .status(200)
                .header("content-length", len.to_string())
                .header("alt-svc", log.announced())
                .body(())
                .unwrap();
            if let Ok(mut stream) = response.send_response(head, false) {
                let _ = stream.send_data(bytes(0, len).into(), true);
            }
            continue;
        };
        let (a, b) = range(range_hdr.to_str().unwrap());
        if a == 0 {
            log.starts.lock().unwrap().push(id);
        }
        if pages::hold(&log, a, b) {
            held.push((response, a, b));
            continue;
        }
        if matches!(log.mode, Mode::Pages(_)) && pages::refused(a, b) {
            response.send_reset(Reason::REFUSED_STREAM);
            continue;
        }
        if (!matches!(log.mode, Mode::Pages(_)) && log.cut.swap(false, Relaxed))
            || log.mode == Mode::Cut
        {
            return;
        }
        if log.silent.load(Relaxed) == id || (log.mode == Mode::Silent && a == 8 << 20) {
            // The other connection is only asked for the first bytes of a skip.
            if b - a > 64 << 10 {
                log.stalled.store(id, Relaxed);
            }
            pending.push(response);
            continue;
        }
        match log.mode {
            Mode::Required | Mode::LateRequired if log.mode == Mode::Required || a == 8 << 20 => {
                response.send_reset(Reason::HTTP_1_1_REQUIRED);
                continue;
            }
            Mode::AlwaysRefuse | Mode::Refuse if n == 0 || log.mode == Mode::AlwaysRefuse => {
                response.send_reset(Reason::REFUSED_STREAM);
                continue;
            }
            Mode::Login | Mode::LateLogin
                if (log.mode == Mode::Login || a == 8 << 20)
                    && !req.headers().contains_key("x-fresh") =>
            {
                let _ = response.send_response(
                    http::Response::builder().status(401).body(()).unwrap(),
                    true,
                );
                continue;
            }
            Mode::Redirect | Mode::NoRange => {
                let code = if log.mode == Mode::Redirect { 302 } else { 200 };
                let _ = response.send_response(
                    http::Response::builder()
                        .status(code)
                        .header("location", "/other")
                        .body(())
                        .unwrap(),
                    true,
                );
                continue;
            }
            _ => {}
        }
        let from = log.prefix(id, a, b);
        if from == a && log.mode == Mode::Outage {
            pending.push(response);
            continue;
        }
        let bad = (4 << 20..16 << 20).contains(&a);
        // The question about a slow first answer (HTTP-D81) is not the one to cut short.
        let short = bad && log.mode == Mode::Short;
        let short = short && (b > a + 1 || !log.short.lock().unwrap().is_empty());
        let start = a + u64::from(bad && log.mode == Mode::BadStart);
        let size = SIZE + u64::from(bad && log.mode == Mode::BadSize);
        let etag = if bad && log.mode == Mode::Changed {
            "\"two\""
        } else {
            "\"one\""
        };
        let head = http::Response::builder()
            .status(206)
            .header("content-range", format!("bytes {start}-{}/{size}", b - 1))
            .header("etag", etag)
            .header("alt-svc", log.announced())
            .body(())
            .unwrap();
        if let Ok(mut stream) = response.send_response(head, false) {
            let end = b + u64::from(bad && log.mode == Mode::Long)
                - u64::from(short && log.short.lock().unwrap().is_empty());
            if short {
                log.short.lock().unwrap().push((a, end));
            }
            let from = if from == b { end } else { from };
            let _ = stream.send_data(bytes(a, from).into(), from == end);
            if from < end {
                delayed.push((Instant::now(), stream, from, end));
            }
        }
        if log.mode == Mode::GoAway && count == 3 {
            conn.graceful_shutdown();
        }
    }
}
/// After so long without an answer the reader dials beside a kept connection (HTTP-D93).
const SOON: Duration = Duration::from_millis(100);
/// For what depends on the time. On a busy computer the server answers late now and then, and the
/// reader rightly does something else. A mistake shows every time, so one good attempt of three is
/// enough. `attempt` says whether it went well, and what helps to explain it.
fn one_of_three<T: std::fmt::Debug>(mut attempt: impl FnMut() -> (bool, T)) {
    let mut bad = Vec::new();
    while bad.len() < 3 {
        let (good, about) = attempt();
        if good {
            return;
        }
        bad.push(about);
    }
    panic!("{bad:?}");
}
/// `attempt` says how long something took, and what helps to explain it.
fn quick<T: std::fmt::Debug>(limit: Duration, mut attempt: impl FnMut() -> (Duration, T)) {
    one_of_three(|| {
        let (took, about) = attempt();
        (took < limit, (took, about))
    });
}
fn check(r: &SharedReader, at: u64, len: u64) {
    let mut data = vec![0; len as usize];
    let mut n = 0;
    while n < data.len() {
        let got = r.read_at(at + n as u64, &mut data[n..]).unwrap();
        assert!(got > 0);
        n += got;
    }
    assert!(data == bytes(at, at + len), "wrong data at {at}");
}
#[test]
fn open_tail_skips_cursors_resize() {
    let server = Server::new(Mode::Normal);
    let r = server.open();
    check(&r, 0, 300_000);
    check(&r, SIZE - 80_000, 80_000);
    for i in 0..12 {
        check(&r, (i * 7919 * 4099) % (SIZE - 200_000), 200_000);
    }
    for i in 0..8 {
        r.set_stream_buffer(if i % 2 == 0 { 1 } else { 3 << 20 });
        for at in [1 << 20, 16 << 20] {
            check(&r, at + i * 100_000, 100_000);
        }
    }
    assert_eq!(server.log.classic.load(Relaxed), 0);
}
#[test]
fn another_network_needs_other_connections() {
    for mode in [Mode::Normal, Mode::One] {
        let server = Server::new(mode);
        let accepted = || server.log.accepted.load(Relaxed);
        let r = server.open();
        check(&r, 0, 1000);
        r.close();
        thread::sleep(Duration::from_millis(100));
        let before = accepted();
        server.client.network_changed();
        check(&server.open(), 0, 1000);
        assert!(accepted() > before, "{mode:?}");
        if mode == Mode::Normal {
            let starts = server.log.starts.lock().unwrap();
            assert!(starts.last() > Some(&before), "{starts:?}");
        }
    }
}
#[test]
fn protocol_fallback() {
    for mode in [
        Mode::One,
        Mode::Required,
        Mode::Redirect,
        Mode::AlwaysRefuse,
        Mode::Cut,
        Mode::NoRange,
    ] {
        let s = Server::new(mode);
        check(&s.open(), 0, 16384);
        assert!(s.log.classic.load(Relaxed) > 0, "{mode:?}");
        if mode != Mode::One {
            assert!(s.log.requests.load(Relaxed) > 0);
        }
    }
}
#[test]
fn refused_and_goaway() {
    for mode in [Mode::Refuse, Mode::GoAway] {
        let s = Server::new(mode);
        let r = s.open();
        check(&r, 0, 3 << 20);
        assert_eq!(r.stats().retries, 0);
        assert_eq!(s.log.classic.load(Relaxed), 0);
    }
}
#[test]
fn login_refresh() {
    for mode in [Mode::Login, Mode::LateLogin] {
        let s = Server::new(mode);
        let r = s.reader();
        let weak = Arc::downgrade(&r);
        r.on_login(Duration::from_secs(1), move |_| {
            weak.upgrade()
                .unwrap()
                .set_headers(vec![("x-fresh".into(), "yes".into())]);
        });
        assert_eq!(r.open(), Ok(SIZE));
        check(&r, 8 << 20, 90000);
    }
}
#[test]
fn rejects_mismatches() {
    for mode in [Mode::BadStart, Mode::BadSize, Mode::Changed, Mode::Long] {
        let s = Server::new(mode);
        let r = s.open();
        let error = if matches!(mode, Mode::BadSize | Mode::Changed) {
            HttpErrorKind::SourceChanged
        } else {
            HttpErrorKind::UnexpectedRange
        };
        let mut pos = 8 << 20;
        loop {
            match r.read_at(pos, &mut [0; 65536]) {
                Err(e) => {
                    assert_eq!(e, error, "{mode:?}");
                    break;
                }
                Ok(n) => {
                    assert_eq!(mode, Mode::Long);
                    pos += n as u64;
                    assert!(pos < 12 << 20);
                }
            }
        }
    }
}
#[test]
fn loss_with_and_without_buffer() {
    let s = Server::new(Mode::Normal);
    let r = s.open();
    check(&r, 0, 200000);
    s.log.cut.store(true, Relaxed);
    check(&r, 0, 100000);
    check(&r, 10 << 20, 200000);
    #[cfg(any(debug_assertions, feature = "outage"))]
    {
        r.set_outage(true);
        check(&r, 0, 100000);
        r.set_outage(false);
        check(&r, 16 << 20, 200000);
    }
}
#[test]
fn close_and_kept_session() {
    let attempt = |silent| {
        let s = Server::new(Mode::Silent);
        let r = s.open();
        check(&r, 0, 50000);
        let reader = r.clone();
        let t = thread::spawn(move || reader.read_at(8 << 20, &mut [0; 1]));
        let start = Instant::now();
        while s.log.stalled.load(Relaxed) == 0 && start.elapsed() < Duration::from_secs(1) {
            thread::yield_now();
        }
        // The skip can move the primary to the reserve. That session must be kept.
        let primary = s.log.stalled.load(Relaxed);
        assert_ne!(primary, 0);
        r.close();
        assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
        if silent {
            s.log.silent.store(primary, Relaxed);
        }
        let kept = s.log.accepted.load(Relaxed);
        let start = Instant::now();
        let second = s.open();
        check(&second, 0, 65536);
        let took = start.elapsed();
        let starts = s.log.starts.lock().unwrap().clone();
        let expected = if silent { 3 } else { 2 };
        let good = starts[1] == primary && starts.len() == expected && second.stats().retries == 0;
        let starts_on_kept = starts[1] <= kept;
        let about = (took, primary, starts, second.stats().retries);
        // Closed in the moment when the skip moved over, the film leaves both in the old order.
        assert!(starts_on_kept || took >= SOON, "{about:?}");
        (good, about)
    };
    one_of_three(|| attempt(false));
    one_of_three(|| attempt(true));
}

#[test]
fn short_body_resumes_at_missing_byte() {
    let s = Server::new(Mode::Short);
    let r = s.open();
    check(&r, 8 << 20, 4 << 20);
    let ranges = s.log.short.lock().unwrap();
    let missing = ranges[0].1;
    // Alone, or in the answer that a skip asks for on another connection.
    assert!(
        ranges.iter().any(|&(a, b)| (a..b).contains(&missing)),
        "{ranges:?}"
    );
}
#[test]
fn reopen_immediately() {
    one_of_three(|| {
        let s = Server::new(Mode::Normal);
        let mut slowest = Duration::ZERO;
        for _ in 0..5 {
            let start = Instant::now();
            let r = s.open();
            check(&r, 0, 1);
            r.close();
            slowest = slowest.max(start.elapsed());
        }
        let starts = s.log.starts.lock().unwrap().clone();
        let good = starts == [starts[0]; 5];
        assert!(good || slowest >= SOON, "{slowest:?} {starts:?}");
        (good, (slowest, starts))
    });
}

#[test]
fn switch_during_playback() {
    let s = Server::new(Mode::LateRequired);
    let r = s.open();
    check(&r, 0, 80_000);
    check(&r, 8 << 20, 500_000);
    assert!(s.log.classic.load(Relaxed) > 0);
    let requests = s.log.requests.load(Relaxed);
    r.close();
    check(&s.open(), 0, 70_000);
    assert_eq!(s.log.requests.load(Relaxed), requests);
}
#[test]
#[cfg(any(debug_assertions, feature = "outage"))]
fn outage_blocks_until_recovery() {
    let s = Server::new(Mode::Normal);
    let r = s.open();
    check(&r, 0, 100_000);
    r.set_outage(true);
    let other = r.clone();
    let t = thread::spawn(move || check(&other, 12 << 20, 70_000));
    let start = Instant::now();
    while r.stats().retries == 0 && start.elapsed() < Duration::from_secs(1) {
        thread::yield_now();
    }
    assert!(r.stats().retries > 0);
    r.set_outage(false);
    t.join().unwrap();
}

#[test]
fn certificate_check_http2() {
    let (mut server, client, policy) =
        crate::certificates::tests::fixture(true, false, false, true);
    server.alpn_protocols.insert(0, b"h2".to_vec());
    let s = Server::configured(Mode::Normal, server, client);
    check(&s.open(), 0, 50000);
    assert_eq!(s.log.classic.load(Relaxed), 0);
    assert_eq!(policy.calls.load(Relaxed), 1);
}
