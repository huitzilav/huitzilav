// SPDX-License-Identifier: MPL-2.0
//! What the reader does with HTTP/3 as its only protocol. The cases are those of
//! `h2::tests::reader` that say something about sessions.
use super::*;
use crate::h2::tests::reader::parts::LONG;
use crate::{HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, SharedReader, TlsRoots};
use huitzil_core::{ByteSource, TransportHint::Landing};

const SIZE: u64 = (32 << 20) + 71;
/// What Go's server puts into one frame.
const FRAME: u64 = 32 << 10;
/// Requests in here get the wrong answers of the test.
const ODD: std::ops::Range<u64> = 4 << 20..16 << 20;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Mode {
    Normal,
    Refuse,
    /// These three from this part of the file on.
    AlwaysRefuse(u64),
    Misdirected(u64),
    Redirect(u64),
    GoAway,
    Login,
    LateLogin,
    BadStart,
    BadSize,
    Changed,
    Long,
    /// The first answer ends a byte too early.
    Short,
    Capped(u64),
    /// The first answer after opening stops, and with it all connections so far.
    Outage,
}
#[derive(Default)]
struct Seen {
    /// Connection, start and end.
    requests: Mutex<Vec<(usize, u64, u64)>>,
    cut: AtomicBool,
    stopped: AtomicBool,
    /// Answers that were asked for and that are over, for `/long/turns`.
    turns: [AtomicUsize; 2],
    /// Answers that can't send right now.
    stuck: AtomicUsize,
}
pub(crate) struct Film {
    pub server: Server,
    seen: Arc<Seen>,
    client: HttpClient,
    mode: Mode,
}

impl Film {
    fn new(mode: Mode) -> Self {
        let (tls, root) = certificate();
        let client = HttpClientConfig {
            tls_roots: TlsRoots::Custom(vec![root.clone()]),
            read_timeout_ms: 3000,
            stall_timeout_ms: 3000,
            ..Default::default()
        };
        Self::with_tls(mode, tls, root, client)
    }
    pub fn with_tls(
        mode: Mode,
        tls: rustls::ServerConfig,
        root: Vec<u8>,
        client: HttpClientConfig,
    ) -> Self {
        let seen = Arc::new(Seen::default());
        let log = seen.clone();
        let server = Server::with_tls(tls, root, move |request, reply, peer| {
            Box::pin(answer(mode, request, reply, peer, log.clone()))
        });
        Self {
            server,
            seen,
            client: HttpClient::new(&client).unwrap(),
            mode,
        }
    }
    fn reader(&self) -> Arc<SharedReader> {
        let mut cfg = HttpConfig::new(format!("https://{}/file", self.server.addr));
        cfg.http2 = true;
        cfg.http3 = true;
        let (host, port) = (self.server.addr.ip().to_string(), self.server.addr.port());
        let offer = format!("h3=\":{port}\"");
        let known = &self.client.alternatives;
        let now = std::time::SystemTime::now();
        known.learn(&host, port, [offer.as_bytes()].into_iter(), 0, now);
        known.connected(&host, port, port, Duration::from_millis(5), Instant::now());
        cfg.own_connections = true;
        cfg.warm_open_connection = true;
        cfg.stream_buffer = 1 << 20;
        cfg.retry.total_window_ms = 20_000;
        cfg.retry.backoff_base_ms = 5;
        Arc::new(SharedReader::new(&self.client, cfg))
    }
    fn open(&self) -> Arc<SharedReader> {
        let r = self.reader();
        assert_eq!(r.open(), Ok(SIZE), "{:?}", self.mode);
        r
    }
    pub fn requests(&self) -> Vec<(usize, u64, u64)> {
        self.seen.requests.lock().unwrap().clone()
    }
}

fn range(range: &str) -> (u64, u64) {
    let (a, b) = range
        .strip_prefix("bytes=")
        .unwrap()
        .split_once('-')
        .unwrap();
    match a {
        "" => (SIZE - b.parse::<u64>().unwrap(), SIZE),
        a => (
            a.parse().unwrap(),
            (b.parse::<u64>().unwrap() + 1).min(SIZE),
        ),
    }
}
fn bytes(a: u64, b: u64) -> Vec<u8> {
    (a..b).map(|n| (n ^ (n >> 9) ^ (n >> 17)) as u8).collect()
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

/// A segment, or a piece of it, with 64 KiB at a time. `stingy`: with next to nothing while another answer
/// can't be sent, like Kestrel.
async fn slowly(
    mut reply: Reply,
    piece: Option<(u64, u64)>,
    (pause, stingy): (Duration, bool),
    seen: &Seen,
) {
    let (mut at, end) = piece.unwrap_or((0, LONG));
    let mut head = Response::builder()
        .header("content-length", end - at)
        .header("accept-ranges", "bytes")
        .header("etag", "\"a\"");
    if piece.is_some() {
        let range = format!("bytes {at}-{}/{LONG}", end - 1);
        head = head.status(206).header("content-range", range);
    }
    let _ = reply.send_response(head.body(()).unwrap()).await;
    while at < end {
        let stingy = stingy && seen.stuck.load(Relaxed) > 0;
        let next = end.min(at + if stingy { 1 << 10 } else { 64 << 10 });
        seen.stuck.fetch_add(1, Relaxed);
        let sent = reply.send_data(bytes(at, next).into()).await;
        seen.stuck.fetch_sub(1, Relaxed);
        if sent.is_err() {
            return;
        }
        at = next;
        let sent = Instant::now();
        until(|| sent.elapsed() >= pause).await;
    }
    let _ = reply.finish().await;
}

async fn answer(
    mode: Mode,
    request: Request<()>,
    mut reply: Reply,
    peer: Rc<Peer>,
    seen: Arc<Seen>,
) {
    let range_hdr = request.headers().get("range");
    match request.uri().path() {
        path @ ("/long/turns" | "/long/made" | "/long/beside" | "/long/slow" | "/long/full") => {
            let piece = range_hdr.map(|r| range(r.to_str().unwrap()));
            let turn = seen.turns[0].fetch_add(1, Relaxed);
            // Like Kestrel, where each answer waits until the one before is over.
            if matches!(path, "/long/turns" | "/long/made") {
                until(|| seen.turns[1].load(Relaxed) == turn).await;
            }
            // Or the segment has to be made first.
            if path == "/long/slow" || (path == "/long/made" && piece.is_none()) {
                let asked = Instant::now();
                until(|| asked.elapsed() >= Duration::from_millis(200)).await;
            }
            let pause = Duration::from_millis(5);
            slowly(reply, piece, (pause, path == "/long/full"), &seen).await;
            seen.turns[1].fetch_add(1, Relaxed);
            return;
        }
        // Like nginx, which has no more than that of an answer under way. Here that is for 20 ms.
        path if path.starts_with("/long") => {
            let pause = Duration::from_millis(20);
            return slowly(reply, None, (pause, false), &seen).await;
        }
        _ => {}
    }
    let Some(range_hdr) = range_hdr else {
        let len = 16 << 10;
        seen.requests.lock().unwrap().push((peer.id, 0, len));
        let head = Response::builder()
            .status(200)
            .header("content-length", len.to_string())
            .body(())
            .unwrap();
        let _ = reply.send_response(head).await;
        let _ = reply.send_data(bytes(0, len).into()).await;
        let _ = reply.finish().await;
        return;
    };
    let (a, b) = range(range_hdr.to_str().unwrap());
    let first = {
        let mut requests = seen.requests.lock().unwrap();
        requests.push((peer.id, a, b));
        requests.len() == 1
    };
    if seen.cut.swap(false, Relaxed) {
        let mut inner = peer.inner.borrow_mut();
        let now = Instant::now();
        return inner.conn.close(now, VarInt::from_u32(0x100), Bytes::new());
    }
    if mode == Mode::Refuse && first {
        return reply.stop_stream(Code::H3_REQUEST_REJECTED);
    }
    match mode {
        Mode::AlwaysRefuse(from) if a >= from => {
            return reply.stop_stream(Code::H3_REQUEST_REJECTED);
        }
        Mode::Misdirected(from) | Mode::Redirect(from) if a >= from => {
            let misdirected = matches!(mode, Mode::Misdirected(_));
            let code = if misdirected { 421 } else { 302 };
            let head = Response::builder().status(code).body(()).unwrap();
            let _ = reply.send_response(head).await;
            let _ = reply.finish().await;
            return;
        }
        _ => {}
    }
    let odd = ODD.contains(&a);
    if (mode == Mode::Login || mode == Mode::LateLogin && odd)
        && !request.headers().contains_key("x-fresh")
    {
        let head = Response::builder().status(401).body(()).unwrap();
        let _ = reply.send_response(head).await;
        let _ = reply.finish().await;
        return;
    }
    let mut end = b;
    match mode {
        Mode::Capped(most) => end = b.min(a + most),
        Mode::Outage if a > 0 && a < SIZE / 2 && b - a > 1 && !seen.stopped.swap(true, Relaxed) => {
            end = a + 16384.min((b - a) / 2);
        }
        _ => {}
    }
    let promised = if mode == Mode::Outage { b } else { end };
    let start = a + u64::from(odd && mode == Mode::BadStart);
    let size = SIZE + u64::from(odd && mode == Mode::BadSize);
    let changed = odd && mode == Mode::Changed;
    let head = Response::builder()
        .status(206)
        .header(
            "content-range",
            format!("bytes {start}-{}/{size}", promised - 1),
        )
        .header("etag", if changed { "\"two\"" } else { "\"one\"" })
        .body(())
        .unwrap();
    let _ = reply.send_response(head).await;
    end += u64::from(odd && mode == Mode::Long);
    if odd && mode == Mode::Short && !seen.stopped.swap(true, Relaxed) {
        end -= 1;
    }
    for at in (a..end).step_by(FRAME as usize) {
        let data = bytes(at, end.min(at + FRAME)).into();
        if reply.send_data(data).await.is_err() {
            return;
        }
    }
    if end < promised && mode == Mode::Outage {
        let sent = Instant::now() + Duration::from_millis(20);
        until(|| Instant::now() >= sent).await;
        let log = &peer.log;
        log.forgotten.store(log.accepted.load(Relaxed), Relaxed);
        return std::future::pending().await;
    }
    let _ = reply.finish().await;
    if mode == Mode::GoAway && seen.requests.lock().unwrap().len() == 3 {
        peer.goaway.set(true);
    }
}

#[test]
fn open_tail_skips_cursors_resize() {
    let film = Film::new(Mode::Normal);
    let r = film.open();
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
    let stats = r.stats();
    assert_eq!(stats.retries, 0);
    assert!(stats.udp_packets_received > 1000);
}

#[test]
fn refused_and_goaway() {
    for mode in [Mode::Refuse, Mode::GoAway] {
        let film = Film::new(mode);
        let r = film.open();
        check(&r, 0, 3 << 20);
        assert_eq!(r.stats().retries, 0, "{mode:?}");
    }
}

#[test]
fn login_refresh() {
    for mode in [Mode::Login, Mode::LateLogin] {
        let film = Film::new(mode);
        let r = film.reader();
        let weak = Arc::downgrade(&r);
        r.on_login(Duration::from_secs(1), move |_| {
            weak.upgrade()
                .unwrap()
                .set_headers(vec![("x-fresh".into(), "yes".into())]);
        });
        assert_eq!(r.open(), Ok(SIZE));
        check(&r, 8 << 20, 90_000);
    }
}

#[test]
fn rejects_mismatches() {
    for (mode, error) in [
        (Mode::BadStart, HttpErrorKind::UnexpectedRange),
        (Mode::BadSize, HttpErrorKind::SourceChanged),
        (Mode::Changed, HttpErrorKind::SourceChanged),
        (Mode::Long, HttpErrorKind::UnexpectedRange),
    ] {
        let film = Film::new(mode);
        let r = film.open();
        let mut pos = ODD.start + (4 << 20);
        let got = loop {
            match r.read_at(pos, &mut [0; 65536]) {
                Err(e) => break e,
                Ok(n) => {
                    assert_eq!(mode, Mode::Long);
                    pos += n as u64;
                    assert!(pos < 12 << 20);
                }
            }
        };
        assert_eq!(got, error, "{mode:?}");
    }
}

#[test]
fn a_lost_connection_is_replaced() {
    let film = Film::new(Mode::Normal);
    let r = film.open();
    check(&r, 0, 200_000);
    film.seen.cut.store(true, Relaxed);
    check(&r, 0, 100_000);
    check(&r, 10 << 20, 200_000);
    assert!(!film.seen.cut.load(Relaxed));
}

#[test]
fn the_next_reader_takes_the_kept_session() {
    let film = Film::new(Mode::Normal);
    for _ in 0..5 {
        let r = film.open();
        check(&r, 0, 1);
        r.close();
    }
    let starts = film.requests().into_iter().filter(|r| r.1 == 0);
    let starts: Vec<_> = starts.map(|r| r.0).collect();
    assert_eq!(starts, vec![starts[0]; 5]);
}

#[test]
fn short_answers_go_on_at_the_missing_byte() {
    let film = Film::new(Mode::Short);
    check(&film.open(), 8 << 20, 4 << 20);
    let film = Film::new(Mode::Capped(300 << 10));
    let r = film.open();
    check(&r, 8 << 20, 7 << 20);
    let requests = film.requests();
    let goes_on = |&(_, a, b): &(usize, u64, u64)| {
        let next = a + (300 << 10);
        next < b && requests.iter().any(|r| r.1 == next)
    };
    assert!(requests.iter().any(goes_on), "{requests:?}");
    assert_eq!(r.stats().retries, 0);
}

#[test]
fn a_landing_starts_at_its_byte() {
    let film = Film::new(Mode::Normal);
    let r = film.open();
    check(&r, 0, 100_000);
    let landing = (12 << 20) + 40_000;
    r.view(0).hint(Landing {
        offset: landing,
        len: 100_000,
    });
    wait("the landing", || r.resident(landing, 1000));
    assert!(!r.resident(landing - 1, 1));
    check(&r, landing - 3000, 700_000);
    let requests = film.requests();
    assert!(requests.iter().any(|r| r.1 == landing), "{requests:?}");
}

/// A router forgets every connection, in the middle of an answer or during a pause.
#[test]
fn forgotten_connections() {
    for mode in [Mode::Outage, Mode::Normal] {
        let film = Film::new(mode);
        let start = Instant::now();
        let r = film.open();
        // As `h2::tests::reader::outage`: how long a silence counts depends on the opening.
        let busy = 20 * start.elapsed();
        thread::sleep(Duration::from_millis(250));
        if mode == Mode::Normal {
            check(&r, 0, 300_000);
            let log = &film.server.log;
            log.forgotten.store(log.accepted.load(Relaxed), Relaxed);
        }
        let start = Instant::now();
        check(&r, 8 << 20, 512 << 10);
        let took = start.elapsed();
        let most = Duration::from_secs(3) + busy;
        assert!(took < most, "{mode:?}: {took:?}, {busy:?}");
    }
}

#[test]
#[cfg(any(debug_assertions, feature = "outage"))]
fn outage_blocks_until_recovery() {
    let film = Film::new(Mode::Normal);
    let r = film.open();
    check(&r, 0, 100_000);
    r.set_outage(true);
    let other = r.clone();
    let t = thread::spawn(move || check(&other, 12 << 20, 70_000));
    wait("a retry", || r.stats().retries > 0);
    r.set_outage(false);
    t.join().unwrap();
}

#[test]
fn certificate_check() {
    let (tls, client, policy) = crate::certificates::tests::fixture(true, false, false, true);
    let film = Film::with_tls(Mode::Normal, tls, vec![], client);
    check(&film.open(), 0, 50_000);
    assert_eq!(policy.calls.load(Relaxed), 1);
}
