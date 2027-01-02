// SPDX-License-Identifier: MPL-2.0
//! A small server on the same QUIC parts, so that a test decides how each request is answered.
use super::connect::pump_endpoint;
use super::quic::{QuicBidiStream, QuicConn, QuicInner};
use super::*;
use crate::tls_record::certificate;
use ::h3::error::Code;
use ::h3::server;
use bytes::{Buf, BytesMut};
use http::{HeaderMap, Response, StatusCode};
use quinn_proto::crypto::rustls::QuicServerConfig;
use quinn_proto::{
    ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig, ServerConfig, TransportConfig,
    VarInt,
};
use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::Receiver;
use std::task::Poll;

mod parts;
pub(crate) mod reader;

type Task = Pin<Box<dyn Future<Output = ()>>>;
type Reply = server::RequestStream<QuicBidiStream, Bytes>;

/// One connection, as the server sees it.
struct Peer {
    /// Counted from 1.
    id: usize,
    inner: Rc<RefCell<QuicInner>>,
    goaway: Cell<bool>,
    log: Arc<Log>,
}
#[derive(Default)]
pub(crate) struct Log {
    stop: AtomicBool,
    pub accepted: AtomicUsize,
    requests: AtomicUsize,
    /// Connections up to this number are ignored from now on.
    pub forgotten: AtomicUsize,
    /// How long everything the server sends is on its way, in ms.
    delay: AtomicU64,
    /// So many bytes reach the client in a ms, if this isn't 0, and the others wait.
    rate: AtomicU64,
    /// The next burst's last three packets overtake the others by so many ms.
    overtaken: AtomicU64,
    /// How often the server thought that the line was too slow.
    congested: AtomicU64,
    /// After a GOAWAY, what still comes is neither answered nor refused.
    deaf: AtomicBool,
    /// For the test and its answers.
    go: AtomicBool,
    written: AtomicUsize,
    codes: Mutex<Vec<Code>>,
    bodies: Mutex<Vec<Vec<u8>>>,
}
pub(crate) struct Server {
    pub addr: SocketAddr,
    pub log: Arc<Log>,
    root: Vec<u8>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.log.stop.store(true, Relaxed);
        let ended = self.thread.take().unwrap().join();
        assert!(ended.is_ok() || thread::panicking());
    }
}
impl Server {
    fn new(answer: impl Fn(Request<()>, Reply, Rc<Peer>) -> Task + Send + 'static) -> Self {
        let (tls, root) = certificate();
        Self::with_tls(tls, root, answer)
    }
    fn with_tls(
        mut tls: rustls::ServerConfig,
        root: Vec<u8>,
        answer: impl Fn(Request<()>, Reply, Rc<Peer>) -> Task + Send + 'static,
    ) -> Self {
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = udp.local_addr().unwrap();
        let log = Arc::new(Log::default());
        let state = log.clone();
        let thread = thread::spawn(move || serve(udp, tls, state, Rc::new(answer)));
        Self {
            addr,
            log,
            root,
            thread: Some(thread),
        }
    }
    fn session(&self) -> Arc<Session> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.root.clone().into()).unwrap();
        let mut tls = rustls::ClientConfig::builder_with_provider(crate::http::tls_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let until = Instant::now() + Duration::from_secs(5);
        let name = self.addr.ip().to_string();
        let stats = Default::default();
        let window = crate::h2::STREAM_WINDOW;
        let connected = connect(self.addr, &name, Arc::new(tls), until, stats, window);
        Session::start(connected.unwrap()).unwrap()
    }
}

type Handler = Rc<dyn Fn(Request<()>, Reply, Rc<Peer>) -> Task>;
struct Served {
    ch: ConnectionHandle,
    remote: SocketAddr,
    peer: Rc<Peer>,
    tasks: Rc<RefCell<Vec<Task>>>,
}
fn serve(udp: UdpSocket, tls: rustls::ServerConfig, log: Arc<Log>, answer: Handler) {
    let crypto = QuicServerConfig::try_from(tls).unwrap();
    let mut config = ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = TransportConfig::default();
    transport
        .send_window(64 << 20)
        .enable_segmentation_offload(false);
    config.transport_config(Arc::new(transport));
    let options = Arc::new(EndpointConfig::default());
    let mut endpoint = Endpoint::new(options, Some(Arc::new(config)), false, None);
    let mut served = Vec::<Served>::new();
    let mut leaving = VecDeque::<(Instant, SocketAddr, Vec<u8>)>::new();
    let (mut buf, mut out) = (vec![0; 65535], vec![]);
    udp.set_read_timeout(Some(Duration::from_millis(1)))
        .unwrap();
    while !log.stop.load(Relaxed) {
        for _ in 0..32 {
            let Ok((n, remote)) = udp.recv_from(&mut buf) else {
                break;
            };
            udp.set_nonblocking(true).unwrap();
            let data = BytesMut::from(&buf[..n]);
            let now = Instant::now();
            out.clear();
            match endpoint.handle(now, remote, None, None, data, &mut out) {
                Some(DatagramEvent::NewConnection(incoming)) => {
                    let (ch, conn) = endpoint.accept(incoming, now, &mut out, None).ok().unwrap();
                    let id = log.accepted.fetch_add(1, Relaxed) + 1;
                    served.push(Served::new(id, ch, remote, conn, &log, answer.clone()));
                }
                Some(DatagramEvent::ConnectionEvent(ch, event)) => {
                    let known = served.iter().find(|s| s.ch == ch);
                    if let Some(s) = known.filter(|s| !s.forgotten()) {
                        s.peer.inner.borrow_mut().conn.handle_event(event);
                    }
                }
                Some(DatagramEvent::Response(t)) => {
                    let _ = udp.send_to(&out[..t.size], remote);
                }
                None => {}
            }
        }
        udp.set_nonblocking(false).unwrap();
        let delay = Duration::from_millis(log.delay.load(Relaxed));
        for s in served.iter().filter(|s| !s.forgotten()) {
            s.drive(&mut endpoint);
            let first = leaving.len();
            loop {
                let now = Instant::now();
                out.clear();
                let mut inner = s.peer.inner.borrow_mut();
                let Some(t) = inner.conn.poll_transmit(now, 1, &mut out) else {
                    let events = inner.conn.stats().path.congestion_events;
                    log.congested.store(events, Relaxed);
                    break;
                };
                let (mut at, rate) = (now + delay, log.rate.load(Relaxed));
                if let Some(took) = (t.size as u64 * 1000).checked_div(rate) {
                    at = leaving.back().map_or(at, |l| l.0.max(at));
                    at += Duration::from_micros(took);
                }
                leaving.push_back((at, s.remote, out[..t.size].to_vec()));
            }
            let burst = &mut leaving.make_contiguous()[first..];
            if burst.len() >= 8 && log.overtaken.load(Relaxed) > 0 {
                burst.rotate_right(3);
                let late = Duration::from_millis(log.overtaken.swap(0, Relaxed));
                burst[3..].iter_mut().for_each(|l| l.0 += late);
            }
        }
        served.retain(|s| !s.peer.inner.borrow().conn.is_drained());
        while leaving.front().is_some_and(|l| l.0 <= Instant::now()) {
            let (_, remote, data) = leaving.pop_front().unwrap();
            let _ = udp.send_to(&data, remote);
        }
    }
}
impl Served {
    fn new(
        id: usize,
        ch: ConnectionHandle,
        remote: SocketAddr,
        conn: quinn_proto::Connection,
        log: &Arc<Log>,
        answer: Handler,
    ) -> Self {
        let peer = Rc::new(Peer {
            id,
            inner: Rc::new(RefCell::new(QuicInner::new(conn))),
            goaway: Cell::new(false),
            log: log.clone(),
        });
        let tasks = Rc::new(RefCell::new(Vec::<Task>::new()));
        let first = Box::pin(accept(peer.clone(), tasks.clone(), answer));
        tasks.borrow_mut().push(first);
        Self {
            ch,
            remote,
            peer,
            tasks,
        }
    }
    fn forgotten(&self) -> bool {
        self.peer.id <= self.peer.log.forgotten.load(Relaxed)
    }
    fn drive(&self, endpoint: &mut Endpoint) {
        {
            let mut inner = self.peer.inner.borrow_mut();
            let now = Instant::now();
            if inner.conn.poll_timeout().is_some_and(|t| t <= now) {
                inner.conn.handle_timeout(now);
            }
            pump_endpoint(endpoint, self.ch, &mut inner.conn);
            inner.poll_events();
        }
        let mut tasks = std::mem::take(&mut *self.tasks.borrow_mut());
        let cx = &mut Context::from_waker(Waker::noop());
        tasks.retain_mut(|t| t.as_mut().poll(cx).is_pending());
        self.tasks.borrow_mut().append(&mut tasks);
    }
}
async fn accept(peer: Rc<Peer>, tasks: Rc<RefCell<Vec<Task>>>, answer: Handler) {
    let quic = QuicConn(peer.inner.clone());
    let Ok(mut conn) = server::builder().build::<_, Bytes>(quic).await else {
        return;
    };
    loop {
        if peer.goaway.take() {
            // With 0 the number would be that of the last request itself, which leaves it out.
            let _ = conn.shutdown(1).await;
            if peer.log.deaf.load(Relaxed) {
                return std::future::pending().await;
            }
        }
        let next = poll_fn(|cx| match pin!(conn.accept()).poll(cx) {
            Poll::Pending if peer.goaway.get() => Poll::Ready(None),
            other => other.map(Some),
        });
        let resolver = match next.await {
            None => continue,
            Some(Ok(Some(r))) => r,
            Some(_) => return,
        };
        let (peer, answer) = (peer.clone(), answer.clone());
        tasks.borrow_mut().push(Box::pin(async move {
            if let Ok((request, reply)) = resolver.resolve_request().await {
                peer.log.requests.fetch_add(1, Relaxed);
                answer(request, reply, peer).await;
            }
        }));
        // Let that one begin before the next is accepted.
        let mut first = true;
        poll_fn(|_| match std::mem::take(&mut first) {
            true => Poll::Pending,
            false => Poll::Ready(()),
        })
        .await;
    }
}
async fn until(mut done: impl FnMut() -> bool) {
    poll_fn(|_| match done() {
        true => Poll::Ready(()),
        false => Poll::Pending,
    })
    .await
}
async fn head(reply: &mut Reply) {
    let head = Response::builder().status(200).body(()).unwrap();
    let _ = reply.send_response(head).await;
}

/// Waits for what another thread does.
fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "{what}");
        thread::sleep(Duration::from_millis(1));
    }
}
type Received = Result<Vec<u8>, StreamError>;
struct Capture(mpsc::Sender<Received>);
impl Sink for Capture {
    fn head(&mut self, status: StatusCode, _: HeaderMap, _: Duration) -> bool {
        status == 200
    }
    fn data(&mut self, data: Bytes) -> bool {
        self.0.send(Ok(data.to_vec())).is_ok()
    }
    fn end(&mut self, result: Result<(), StreamError>) {
        let _ = self.0.send(result.map(|()| vec![]));
    }
}
fn request(body: bool) -> Request<()> {
    let r = if body {
        Request::post("https://127.0.0.1/")
    } else {
        Request::get("https://127.0.0.1/")
    };
    r.version(http::Version::HTTP_3).body(()).unwrap()
}
fn post(session: &Session, body: &'static [u8]) -> (usize, Receiver<Received>) {
    let (tx, rx) = mpsc::channel();
    let body = Some(Bytes::from_static(body));
    let id = session.request(request(true), body, Box::new(Capture(tx)));
    (id.unwrap(), rx)
}
fn event(rx: &Receiver<Received>) -> Received {
    rx.recv_timeout(Duration::from_secs(3)).unwrap()
}

#[test]
fn concurrent_post_goaway() {
    let server = Server::new(|_, mut reply, peer| {
        Box::pin(async move {
            let mut body = vec![];
            while let Ok(Some(data)) = reply.recv_data().await {
                body.extend_from_slice(data.chunk());
            }
            peer.log.bodies.lock().unwrap().push(body);
            peer.goaway.set(true);
            let log = peer.log.clone();
            until(|| log.go.load(Relaxed)).await;
            head(&mut reply).await;
            let _ = reply.finish().await;
        })
    });
    let s = server.session();
    let (_, a) = post(&s, b"one");
    wait("the first", || server.log.requests.load(Relaxed) == 1);
    // The server takes no more, but this one keeps its promise.
    wait("unusable", || !s.usable());
    let (_, b) = post(&s, b"two");
    assert_eq!(event(&b), Err(StreamError::GoAway));
    server.log.go.store(true, Relaxed);
    assert_eq!(event(&a), Ok(vec![]));
    assert_eq!(*server.log.bodies.lock().unwrap(), [b"one"]);
}

/// Kestrel says that it will stop with a GOAWAY whose number belongs to no request. RFC 9114, section
/// 5.2, has 2^62-4 for that. `h3` ends the connection there, with the answers on it.
#[test]
fn an_announced_goaway_leaves_the_answers_alone() {
    let server = Server::new(|_, mut reply, peer| {
        Box::pin(async move {
            // The control stream is the server's first one.
            let (side, dir) = (quinn_proto::Side::Server, quinn_proto::Dir::Uni);
            let control = quinn_proto::StreamId::new(side, dir, 0);
            let goaway = [7, 8, 255, 255, 255, 255, 255, 255, 255, 255];
            let sent = (peer.inner.borrow_mut().conn.send_stream(control)).write(&goaway);
            assert_eq!(sent, Ok(goaway.len()));
            until(|| peer.log.go.load(Relaxed)).await;
            head(&mut reply).await;
            let _ = reply.finish().await;
        })
    });
    let s = server.session();
    let (_, a) = post(&s, b"one");
    wait("unusable", || !s.usable());
    server.log.go.store(true, Relaxed);
    assert_eq!(event(&a), Ok(vec![]));
}

#[test]
fn cancel_refused_and_cut() {
    let server = Server::new(|_, mut reply, peer| {
        Box::pin(async move {
            match peer.log.requests.load(Relaxed) {
                1 => {
                    head(&mut reply).await;
                    loop {
                        match reply.send_data(Bytes::from_static(b"part")).await {
                            Ok(()) => {}
                            Err(::h3::error::StreamError::RemoteTerminate { code }) => {
                                return peer.log.codes.lock().unwrap().push(code);
                            }
                            Err(e) => panic!("{e}"),
                        }
                        let next = Instant::now() + Duration::from_millis(5);
                        until(|| Instant::now() >= next).await;
                    }
                }
                2 => reply.stop_stream(Code::H3_REQUEST_REJECTED),
                3 => reply.stop_stream(Code::H3_INTERNAL_ERROR),
                4 => reply.stop_stream(Code::H3_VERSION_FALLBACK),
                _ => {
                    let mut inner = peer.inner.borrow_mut();
                    let now = Instant::now();
                    inner.conn.close(now, VarInt::from_u32(0x102), Bytes::new());
                }
            }
        })
    });
    let s = server.session();
    let (id, a) = post(&s, b"");
    assert_eq!(event(&a), Ok(b"part".to_vec()));
    s.cancel(id);
    let codes = || server.log.codes.lock().unwrap().clone();
    wait("the cancellation", || !codes().is_empty());
    assert_eq!(codes(), [Code::H3_REQUEST_CANCELLED]);
    for error in [
        StreamError::Refused,
        StreamError::Reset,
        StreamError::RequireHttp1,
        StreamError::Lost,
    ] {
        assert_eq!(event(&post(&s, b"").1), Err(error));
    }
    wait("unusable", || !s.usable());
}

#[test]
fn silent_shutdown() {
    let server = Server::new(|_, reply, _| {
        Box::pin(async move {
            let _reply = reply;
            std::future::pending::<()>().await;
        })
    });
    for explicit in [true, false] {
        let s = server.session();
        let (_, a) = post(&s, b"");
        let n = server.log.requests.load(Relaxed);
        wait("the request", || {
            server.log.requests.load(Relaxed) > n - n % 2
        });
        if explicit {
            s.close()
        }
        drop(s);
        assert_eq!(event(&a), Err(StreamError::Lost));
    }
}

/// Both are allowed (RFC 9114, sections 4.1 and 7.2.1). `h3` takes the first for the end of the answer
/// and the second for the answer itself.
#[test]
fn empty_frames_and_early_answers_are_skipped() {
    let server = Server::new(|_, mut reply, _| {
        Box::pin(async move {
            for status in [103, 103, 200] {
                let head = Response::builder().status(status).body(()).unwrap();
                reply.send_response(head).await.unwrap();
            }
            for part in ["", "one", "", "", "two", ""] {
                reply.send_data(part.into()).await.unwrap();
            }
            let _ = reply.finish().await;
        })
    });
    let s = server.session();
    for _ in 0..2 {
        let (_, a) = post(&s, b"");
        let mut body = vec![];
        loop {
            match event(&a).unwrap() {
                part if part.is_empty() => break,
                part => body.extend(part),
            }
        }
        assert_eq!(body, b"onetwo");
    }
    assert!(s.usable());
    assert_eq!(server.log.accepted.load(Relaxed), 1);
}

/// `h3` only takes some frames at once and then asks for another round. What is behind them must not
/// wait until something else comes.
#[test]
fn many_reserved_frames_hold_nothing_up() {
    let server = Server::new(|_, mut reply, peer| {
        Box::pin(async move {
            head(&mut reply).await;
            // Type 0x21, without content, then a DATA frame.
            let frames = [&[0x21, 0].repeat(4000)[..], &[0, 3], b"end"].concat();
            let id = VarInt::try_from(reply.id().into_inner()).unwrap();
            {
                let mut inner = peer.inner.borrow_mut();
                let sent = inner.conn.send_stream(id.into()).write(&frames);
                assert_eq!(sent, Ok(frames.len()));
            }
            // The answer goes on, so that no end of it helps.
            until(|| peer.log.go.load(Relaxed)).await;
        })
    });
    let s = server.session();
    let (_, a) = post(&s, b"");
    assert_eq!(event(&a), Ok(b"end".to_vec()));
    server.log.go.store(true, Relaxed);
}

/// A real server does that in most first bursts. It ends its quick start for good when it hears of
/// the last packets some time before the others.
#[test]
fn an_overtaken_first_burst_is_acknowledged_together() {
    // A busy machine makes the others even later.
    let together = (0..5).any(|_| {
        let server = Server::new(|_, mut reply, _| {
            Box::pin(async move {
                head(&mut reply).await;
                let _ = reply.send_data(Bytes::from(vec![7; 100 << 10])).await;
                let _ = reply.finish().await;
            })
        });
        server.log.delay.store(120, Relaxed);
        let s = server.session();
        server.log.overtaken.store(6, Relaxed);
        let (_, a) = post(&s, b"");
        while event(&a).unwrap() != b"" {}
        assert_eq!(server.log.overtaken.load(Relaxed), 0);
        server.log.congested.load(Relaxed) == 0
    });
    assert!(together);
}

struct Count(Arc<AtomicUsize>);
impl Sink for Count {
    fn head(&mut self, _: StatusCode, _: HeaderMap, _: Duration) -> bool {
        true
    }
    fn data(&mut self, data: Bytes) -> bool {
        self.0.fetch_add(data.len(), Relaxed);
        true
    }
    fn end(&mut self, _: Result<(), StreamError>) {}
}
/// Every request gets an answer without an end.
fn endless() -> Server {
    Server::new(|_, mut reply, peer| {
        Box::pin(async move {
            head(&mut reply).await;
            let part = Bytes::from(vec![7; 4096]);
            while reply.send_data(part.clone()).await.is_ok() {
                peer.log.written.fetch_add(part.len(), Relaxed);
            }
        })
    })
}
fn endless_answer(s: &Session) -> (usize, Arc<AtomicUsize>) {
    let taken = Arc::new(AtomicUsize::new(0));
    let sink = Box::new(Count(taken.clone()));
    (s.request(request(false), None, sink).unwrap(), taken)
}
/// Waits until the server has so much under way, and no more than that for a while.
fn fills_window(server: &Server, taken: &AtomicUsize, before: usize, size: usize) {
    let (start, mut since) = (Instant::now(), None);
    // On a busy machine the server may only now use what it was allowed before.
    while since.is_none_or(|t: Instant| t.elapsed() < Duration::from_millis(300)) {
        // In this order an interruption can't make it look like too much.
        let written = server.log.written.load(SeqCst);
        let n = written.saturating_sub(taken.load(SeqCst) + before);
        if since.is_none() && (size / 4 * 3..size + 8192).contains(&n) {
            since = Some(Instant::now());
        } else if n > size + 8192 {
            since = None;
        }
        assert!(start.elapsed().as_secs() < 20, "{n} instead of {size}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn connection_window() {
    let server = endless();
    server.log.delay.store(50, Relaxed);
    let s = server.session();
    let (_, taken) = endless_answer(&s);
    let mib = 1 << 20;
    fills_window(&server, &taken, 0, mib);
    for size in [3 * mib, mib] {
        s.window(size as u32);
        fills_window(&server, &taken, 0, size);
    }
}

/// HTTP-D123: a server with more than the line brought until then may not send it all at once.
#[test]
fn a_window_that_follows_the_line() {
    for follows in [true, false] {
        // 1.6 MB/s, until it may go.
        let server = Server::new(|_, mut reply, peer| {
            Box::pin(async move {
                head(&mut reply).await;
                let part = Bytes::from(vec![7; 8192]);
                while reply.send_data(part.clone()).await.is_ok() {
                    let written = Instant::now();
                    peer.log.written.fetch_add(part.len(), SeqCst);
                    let pause = Duration::from_millis(5);
                    until(|| peer.log.go.load(Relaxed) || written.elapsed() >= pause).await;
                }
            })
        });
        server.log.delay.store(300, Relaxed);
        let s = server.session();
        s.window(4 << 20);
        if follows {
            s.follow();
        }
        let (_, taken) = endless_answer(&s);
        wait("data", || taken.load(Relaxed) > 1 << 20);
        server.log.go.store(true, Relaxed);
        // Nothing of that has arrived here yet.
        thread::sleep(Duration::from_millis(100));
        let ahead = server.log.written.load(SeqCst) - taken.load(SeqCst);
        assert_eq!(ahead < 5 << 19, follows, "{ahead}");
    }
}

/// HTTP-D122 and HTTP-D123.
#[test]
fn a_session_knows_when_the_line_is_busy() {
    let server = endless();
    server.log.rate.store(4_000, Relaxed);
    let s = server.session();
    s.window(4 << 20);
    s.follow();
    let (_, taken) = endless_answer(&s);
    assert_eq!(s.line().busy(), None);
    wait("data", || taken.load(Relaxed) > 5 << 20);
    assert_eq!(s.line().busy(), Some(true));
}

/// It may hold back the answer and still be quick with a ping.
#[test]
fn a_session_never_says_that_the_line_is_free() {
    let server = Server::new(|_, mut reply, _| {
        Box::pin(async move {
            head(&mut reply).await;
            let mut next = Instant::now();
            loop {
                let wait = |cx: &mut Context<'_>| {
                    cx.waker().wake_by_ref();
                    if Instant::now() < next {
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                };
                std::future::poll_fn(wait).await;
                next += Duration::from_millis(2);
                if reply.send_data(Bytes::from(vec![7; 4096])).await.is_err() {
                    break;
                }
            }
        })
    });
    let s = server.session();
    s.window(4 << 20);
    s.follow();
    let (_, taken) = endless_answer(&s);
    let from = Instant::now();
    while from.elapsed() < Duration::from_millis(1_500) {
        assert_ne!(s.line().busy(), Some(false));
        thread::sleep(Duration::from_millis(1));
    }
    assert!(taken.load(Relaxed) > 1 << 20);
}

#[test]
fn cancelled_answers_give_the_window_back() {
    let server = endless();
    server.log.delay.store(20, Relaxed);
    let s = server.session();
    for _ in 0..12 {
        let (id, taken) = endless_answer(&s);
        wait("data", || taken.load(Relaxed) > 300 << 10);
        s.cancel(id);
    }
    // Until the last cancellation has got there.
    thread::sleep(Duration::from_millis(100));
    let before = server.log.written.load(Relaxed);
    let (_, taken) = endless_answer(&s);
    fills_window(&server, &taken, before, 1 << 20);
}

fn wait_echo(s: &Session) -> Echo {
    let mut echo = None;
    wait("an echo", || {
        echo = s.echo();
        echo.is_some()
    });
    echo.unwrap()
}

#[test]
fn ping_time_and_replacement() {
    let server = endless();
    server.log.delay.store(40, Relaxed);
    let s = server.session();
    for busy in [false, true] {
        if busy {
            let (_, taken) = endless_answer(&s);
            wait("data", || taken.load(Relaxed) > 0);
        }
        for _ in 0..5 {
            s.watch();
            s.ping();
            thread::sleep(Duration::from_millis(10));
            // The answer to the first no longer counts.
            let second = Instant::now();
            s.ping();
            let echo = wait_echo(&s);
            assert!(echo.at.duration_since(second) >= Duration::from_millis(40));
            let limits = Duration::from_millis(38)..=echo.at.duration_since(second);
            assert!(limits.contains(&echo.took), "{:?}, busy: {busy}", echo.took);
            assert!(s.echo().is_none());
        }
    }
}

/// Timers of the connection say nothing about the server.
#[test]
fn a_silent_server_makes_a_pause() {
    let server = endless();
    let s = server.session();
    let (_, taken) = endless_answer(&s);
    wait("data", || taken.load(Relaxed) > 0);
    server.log.forgotten.store(1, Relaxed);
    thread::sleep(Duration::from_millis(50));
    s.watch();
    s.ping();
    for _ in 0..8 {
        thread::sleep(Duration::from_millis(100));
        s.window(2 << 20);
    }
    assert!(s.pause() >= Duration::from_millis(800), "{:?}", s.pause());
    assert!(s.echo().is_none());
}

/// RFC 9114, section 5.2: requests from the number in the GOAWAY on were not and won't be processed.
/// The server may say nothing more about them.
#[test]
fn a_goaway_ends_the_requests_it_leaves_out() {
    let server = Server::new(|_, mut reply, peer| {
        Box::pin(async move {
            peer.goaway.set(true);
            head(&mut reply).await;
            let _ = reply.finish().await;
        })
    });
    server.log.deaf.store(true, Relaxed);
    let s = server.session();
    // The second request is on its way when the server says goodbye.
    server.log.delay.store(200, Relaxed);
    let (_, a) = post(&s, b"one");
    wait("the first", || server.log.requests.load(Relaxed) == 1);
    thread::sleep(Duration::from_millis(50));
    assert!(s.usable());
    let (_, b) = post(&s, b"two");
    assert_eq!(event(&a), Ok(vec![]));
    wait("the goodbye", || !s.usable());
    let b = b.recv_timeout(Duration::from_secs(2));
    assert_eq!(b, Ok(Err(StreamError::GoAway)));
}

/// An answer that is given up must not keep its part of the connection's window.
#[test]
fn a_rejected_answer_gives_the_window_back() {
    let server = Server::new(|_, mut reply, peer| {
        Box::pin(async move {
            let first = peer.log.requests.load(Relaxed) == 1;
            let mut head = Response::builder().status(200);
            for _ in 0..if first { 129 } else { 1 } {
                head = head.header("x-field", "1");
            }
            let _ = reply.send_response(head.body(()).unwrap()).await;
            let size = if first { 4 << 20 } else { 100 };
            let _ = reply.send_data(vec![7; size].into()).await;
            let _ = reply.finish().await;
        })
    });
    let s = server.session();
    let (_, a) = post(&s, b"");
    assert_eq!(event(&a), Err(StreamError::Reset));
    // What the server had under way fills the window.
    thread::sleep(Duration::from_millis(200));
    let (_, b) = post(&s, b"");
    let b = b.recv_timeout(Duration::from_secs(2));
    assert_eq!(b, Ok(Ok(vec![7; 100])));
}
