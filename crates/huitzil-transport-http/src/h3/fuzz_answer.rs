// SPDX-License-Identifier: MPL-2.0
//! What a server can send over HTTP/3, after decryption. Both ends run in one thread, with time
//! that is made up and without a socket.
use super::connect::{Parts, Wire, client_config, flush_tx, pump_endpoint};
use super::driver::Driver;
use super::quic::QuicInner;
use super::*;
use ::http::{HeaderMap, StatusCode};
use bytes::BytesMut;
use quinn_proto::crypto::rustls::QuicServerConfig;
use quinn_proto::{
    ClientConfig, ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig, ServerConfig,
    StreamId, VarInt, WriteError,
};
use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::task::Wake;

/// Errors a server gives, the last one unknown.
const CODES: [u32; 8] = [0x100, 0x101, 0x102, 0x105, 0x10b, 0x10c, 0x110, 0x3fff];
/// How a status stands in a header block, with the table of RFC 9204.
const STATUS: [(u16, &[u8]); 6] = [
    (103, &[0xd8]),
    (200, &[0xd9]),
    (206, &[0xff, 0x02]),
    (404, &[0xdb]),
    (421, &[0xff, 0x06]),
    (503, &[0xdc]),
];
const MOST_REQUESTS: usize = 4;
const MOST_BYTES: usize = 512 << 10;
/// More rounds than this without coming to rest would be an endless loop.
const MOST_ROUNDS: usize = 2000;
/// An answer that didn't move in so many pauses of 30 ms never will. The connection itself lasts for
/// 30 s, and its end would hide that.
const MOST_PAUSES: usize = 100;

/// Both sides of a connection, but for the handshake.
pub struct Http3 {
    client: ClientConfig,
    server: Arc<ServerConfig>,
}
impl Http3 {
    /// A certificate for `localhost` and its key.
    pub fn new(certificate: Vec<u8>, key: Vec<u8>) -> Self {
        let network = crate::Network::new(&crate::HttpClientConfig {
            tls_roots: crate::TlsRoots::Custom(vec![certificate.clone()]),
            ..Default::default()
        });
        let mut tls = rustls::ServerConfig::builder_with_provider(crate::http::tls_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.into()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
            )
            .unwrap();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        // One run must not depend on the one before.
        tls.send_tls13_tickets = 0;
        let crypto = Arc::new(QuicServerConfig::try_from(tls).unwrap());
        Self {
            client: client_config(
                crate::own::quic_config(&network).unwrap(),
                crate::h2::STREAM_WINDOW,
            )
            .unwrap(),
            server: Arc::new(ServerConfig::with_crypto(crypto)),
        }
    }

    /// Each operation is a byte for what and on which request, and a byte or more about how.
    pub fn answer(&self, data: &[u8]) {
        let Some((&start, mut rest)) = data.split_first() else {
            return;
        };
        let (client, server, now) = self.handshake();
        let wire = client.udp.clone();
        let shared = Shared::new();
        let (batches, input) = mpsc::sync_channel(BATCHES);
        let cx = &mut Context::from_waker(Waker::noop());
        let mut driver = Driver::new(&shared, client, input);
        let mut http = driver.begin(cx).expect("nothing can fail yet");
        let mut run = Run {
            server,
            shared: &shared,
            wire,
            batches,
            now,
            moved: now,
            round: &mut |cx| (driver.round(&mut http, cx), driver.timer()),
            timer: None,
            woken: Arc::default(),
            requests: vec![],
            control: None,
            goaway: None,
            clean: true,
            over: None,
            bytes: 0,
        };
        if start & 1 == 0 {
            run.settings();
        }
        run.request(0);
        run.only_a_head();
        while let Some((&op, more)) = rest.split_first() {
            rest = run.step(op, more);
        }
        run.rest();
        run.check();
        let (requests, over) = (run.requests, run.over);
        driver.end(over.unwrap_or(StreamError::Lost));
        for r in requests {
            let seen = r.seen.lock().unwrap();
            assert!(r.cancelled || seen.stopped || seen.end.is_some());
        }
    }

    fn handshake(&self) -> (Parts<Queue>, Peer, Instant) {
        let options = Arc::new(EndpointConfig::default());
        let (us, them): (SocketAddr, SocketAddr) =
            (([192, 0, 2, 1], 5000).into(), ([192, 0, 2, 2], 443).into());
        // Ahead of the real time, which can't get in the way then.
        let now = Instant::now() + Duration::from_secs(3600);
        let mut client = Endpoint::new(options.clone(), None, false, Some([1; 32]));
        let mut server = Endpoint::new(options, Some(self.server.clone()), false, Some([2; 32]));
        let (ch, conn) = client
            .connect(now, self.client.clone(), them, "localhost")
            .unwrap();
        let mut client = Parts {
            endpoint: client,
            ch,
            inner: QuicInner::new(conn),
            udp: Queue::default(),
            remote: them,
            now,
            stats: Default::default(),
        };
        let mut out = vec![];
        flush_tx(
            &mut client.inner.conn,
            &client.udp,
            now,
            &mut out,
            &client.stats,
        );
        let first = client.udp.take().pop().unwrap();
        out.clear();
        let Some(DatagramEvent::NewConnection(incoming)) =
            server.handle(now, us, None, None, first, &mut out)
        else {
            panic!("no connection");
        };
        let (ch, conn) = server.accept(incoming, now, &mut out, None).ok().unwrap();
        let mut server = Peer {
            endpoint: server,
            ch,
            inner: QuicInner::new(conn),
            remote: us,
        };
        for _ in 0..8 {
            for data in server.send(now) {
                let event = client
                    .endpoint
                    .handle(now, them, None, None, data, &mut out);
                if let Some(DatagramEvent::ConnectionEvent(_, event)) = event {
                    client.inner.conn.handle_event(event);
                }
            }
            pump_endpoint(&mut client.endpoint, client.ch, &mut client.inner.conn);
            flush_tx(
                &mut client.inner.conn,
                &client.udp,
                now,
                &mut out,
                &client.stats,
            );
            client
                .udp
                .take()
                .into_iter()
                .for_each(|d| server.receive(d, now));
        }
        assert!(!client.inner.conn.is_handshaking() && !server.inner.conn.is_handshaking());
        (client, server, now)
    }
}

#[derive(Clone, Default)]
struct Queue(Rc<RefCell<Vec<BytesMut>>>);
impl Queue {
    fn take(&self) -> Vec<BytesMut> {
        self.0.take()
    }
}
impl Wire for Queue {
    fn send(&self, data: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().push(data.into());
        Ok(data.len())
    }
}

struct Peer {
    endpoint: Endpoint,
    ch: ConnectionHandle,
    inner: QuicInner,
    remote: SocketAddr,
}
impl Peer {
    fn receive(&mut self, data: BytesMut, now: Instant) {
        let event = (self.endpoint).handle(now, self.remote, None, None, data, &mut vec![]);
        if let Some(DatagramEvent::ConnectionEvent(_, event)) = event {
            self.inner.conn.handle_event(event);
        }
        self.inner.poll_events();
    }
    fn send(&mut self, now: Instant) -> Vec<BytesMut> {
        let conn = &mut self.inner.conn;
        if conn.poll_timeout().is_some_and(|t| t <= now) {
            conn.handle_timeout(now);
        }
        pump_endpoint(&mut self.endpoint, self.ch, conn);
        let mut all = vec![];
        let mut out = Vec::with_capacity(2048);
        while let Some(t) = conn.poll_transmit(now, 1, &mut out) {
            all.push(out[..t.size].into());
            out.clear();
        }
        self.inner.poll_events();
        all
    }
}

/// What the reader gets.
#[derive(Default)]
struct Seen {
    status: Option<u16>,
    body: Vec<u8>,
    end: Option<Result<(), StreamError>>,
    /// It wants no more than this.
    enough: Option<usize>,
    stopped: bool,
}
struct Recorder(Arc<Mutex<Seen>>);
impl Sink for Recorder {
    fn head(&mut self, status: StatusCode, _: HeaderMap, _: Duration) -> bool {
        let mut s = self.0.lock().unwrap();
        assert!(s.status.is_none() && s.end.is_none() && !s.stopped);
        s.status = Some(status.as_u16());
        true
    }
    fn data(&mut self, data: Bytes) -> bool {
        let mut s = self.0.lock().unwrap();
        assert!(s.status.is_some() && s.end.is_none() && !s.stopped);
        s.body.extend(&data);
        s.stopped = s.enough.is_some_and(|n| s.body.len() >= n);
        !s.stopped
    }
    fn end(&mut self, result: Result<(), StreamError>) {
        let mut s = self.0.lock().unwrap();
        assert!(s.end.is_none() && !s.stopped);
        assert!(s.status.is_some() || result.is_err());
        s.end = Some(result);
    }
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Stage {
    Start,
    Body,
    Trailers,
    Finished,
    /// Anything may come of it.
    Broken,
}
struct Asked {
    id: usize,
    seen: Arc<Mutex<Seen>>,
    /// None if the connection didn't take it any more.
    stream: Option<StreamId>,
    /// Still to be written.
    left: Vec<u8>,
    /// There is something to write, or the end.
    open: bool,
    stage: Stage,
    status: u16,
    body: Vec<u8>,
    cancelled: bool,
}

/// Whether the reader's thread was woken, so that it wouldn't sleep before the next round.
#[derive(Default)]
struct Woken(AtomicBool);
impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Relaxed);
    }
}

/// Why the connection is over, and when the reader does something again by itself.
type Round<'a> = &'a mut dyn FnMut(&mut Context<'_>) -> (Option<StreamError>, Option<Instant>);
struct Run<'a> {
    server: Peer,
    shared: &'a Shared,
    wire: Queue,
    batches: SyncSender<Batch>,
    now: Instant,
    /// When something last went over the wire.
    moved: Instant,
    round: Round<'a>,
    timer: Option<Instant>,
    woken: Arc<Woken>,
    requests: Vec<Asked>,
    control: Option<StreamId>,
    goaway: Option<u8>,
    /// The server kept to the protocol, but for single answers.
    clean: bool,
    over: Option<StreamError>,
    bytes: usize,
}

fn varint(n: u64, out: &mut Vec<u8>) {
    match n {
        0..0x40 => out.push(n as u8),
        0x40..0x4000 => out.extend((n as u16 | 0x4000).to_be_bytes()),
        _ => out.extend((n as u32 | 0x8000_0000).to_be_bytes()),
    }
}
fn frame(kind: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    varint(kind, &mut out);
    varint(payload.len() as u64, &mut out);
    out.extend(payload);
    out
}
/// Fields that stand in the table, or don't.
fn fields(arg: u8, out: &mut Vec<u8>) {
    if arg & 1 != 0 {
        out.push(0xe0);
    }
    if arg & 2 != 0 {
        out.extend(b"\x23x-a");
        out.push(arg >> 2);
        out.extend(std::iter::repeat_n(b'v', usize::from(arg >> 2)));
    }
}

impl Run<'_> {
    fn settings(&mut self) {
        let id = self.server.inner.conn.streams().open(Dir::Uni).unwrap();
        self.control = Some(id);
        self.write(id, &[0, 4, 0]);
    }

    fn write(&mut self, id: StreamId, data: &[u8]) {
        // Too much for the window at once is of no interest there.
        let _ = self.server.inner.conn.send_stream(id).write(data);
    }

    fn request(&mut self, enough: u8) {
        if self.requests.len() == MOST_REQUESTS || self.over.is_some() {
            return;
        }
        let seen = Arc::new(Mutex::new(Seen {
            enough: (enough > 0).then(|| usize::from(enough) * 64),
            ..Default::default()
        }));
        let id = self.requests.len() + 1;
        let request = Request::get("https://localhost/film")
            .header("range", "bytes=0-65535")
            .body(())
            .unwrap();
        self.command(Command::Send(Box::new(Pending {
            id,
            request,
            body: None,
            sink: Box::new(Recorder(seen.clone())),
        })));
        // It may have to wait for the first burst.
        for _ in 0..20 {
            self.turn(usize::MAX);
            if !self.server.inner.remote_bidi.is_empty() {
                break;
            }
        }
        self.requests.push(Asked {
            id,
            seen,
            stream: self.server.inner.remote_bidi.pop_front(),
            left: vec![],
            open: false,
            stage: Stage::Start,
            status: 0,
            body: vec![],
            cancelled: false,
        });
    }

    /// Some servers take anything after the HEADERS frame, even a reserved frame, for a body.
    fn only_a_head(&mut self) {
        let id = self.requests[0].stream.unwrap();
        let mut stream = self.server.inner.conn.recv_stream(id);
        let mut chunks = stream.read(true).unwrap();
        let mut sent = vec![];
        while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
            sent.extend(chunk.bytes);
        }
        let _ = chunks.finalize();
        // Type 1, and a length in one byte or two.
        let (head, size) = match sent[1] {
            n @ 0..0x40 => (2, usize::from(n)),
            n => (3, (usize::from(n & 0x3f) << 8) + usize::from(sent[2])),
        };
        assert_eq!((sent[0], sent.len()), (1, head + size));
    }

    fn command(&self, c: Command) {
        self.shared
            .commands
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .push_back(c);
    }

    /// Whether there is more to do at once. At most `piece` bytes of each answer leave.
    fn turn(&mut self, piece: usize) -> bool {
        let closed = self.server.inner.conn.is_closed();
        for r in &mut self.requests {
            if closed || r.stream.is_none() {
                // It can't leave any more.
                r.left.clear();
                r.open = false;
            }
            // An empty write would send a frame each time.
            let Some(id) = r.stream.filter(|_| r.open) else {
                continue;
            };
            let n = r.left.len().min(piece);
            let mut stream = self.server.inner.conn.send_stream(id);
            match stream.write(&r.left[..n]) {
                Ok(n) => drop(r.left.drain(..n)),
                Err(WriteError::Blocked) => {}
                // Nobody wants the rest.
                Err(_) => r.left.clear(),
            }
            r.open = !r.left.is_empty();
            if !r.open && r.stage == Stage::Finished {
                let _ = stream.finish();
            }
        }
        self.exchange()
    }

    /// Both sides send what they have. Returns whether there is more to do at once.
    fn exchange(&mut self) -> bool {
        let datagrams = self.server.send(self.now);
        let mut moved = !datagrams.is_empty();
        let batch = Batch {
            at: self.now,
            datagrams,
        };
        if self.over.is_some() {
            // Nobody takes them any more.
            return false;
        }
        self.batches.send(batch).unwrap();
        let waker = Waker::from(self.woken.clone());
        (self.over, self.timer) = (self.round)(&mut Context::from_waker(&waker));
        self.now += Duration::from_millis(1);
        for data in self.wire.take() {
            moved = true;
            self.server.receive(data, self.now);
        }
        if moved {
            self.moved = self.now;
        }
        self.woken.0.swap(false, Relaxed) || moved
    }

    /// Nobody writes more of an answer for so long, but both sides keep to their timers.
    fn wait(&mut self, time: Duration) {
        let until = self.now + time;
        while self.now < until && self.over.is_none() {
            if self.exchange() {
                continue;
            }
            let timers = (self.timer.into_iter()).chain(self.server.inner.conn.poll_timeout());
            self.now = timers.fold(until, Instant::min).max(self.now);
        }
    }

    /// Until everything has arrived. Some acknowledgements wait for a timer.
    fn rest(&mut self) {
        let mut pauses = 0;
        for _ in 0..MOST_ROUNDS {
            if self.turn(usize::MAX) {
                pauses = 0;
                continue;
            }
            if self.over.is_some() {
                return;
            }
            // The longest delay of an acknowledgement is 25 ms.
            self.now += Duration::from_millis(30);
            if !self.turn(usize::MAX) && self.requests.iter().all(|r| r.left.is_empty()) {
                return;
            }
            pauses += 1;
            if pauses > MOST_PAUSES {
                break;
            }
        }
        panic!(
            "it goes on for ever: {:?}",
            self.requests
                .iter()
                .map(|r| r.left.len())
                .collect::<Vec<_>>()
        );
    }

    fn step<'d>(&mut self, op: u8, rest: &'d [u8]) -> &'d [u8] {
        let Some((&arg, rest)) = rest.split_first() else {
            return rest;
        };
        if self.over.is_some() {
            return &[];
        }
        let i = usize::from(op >> 4) % self.requests.len();
        match op & 15 {
            0 => {
                self.turn(if arg == 0 { usize::MAX } else { arg.into() });
            }
            1..=4 => self.good(i, op & 15, arg),
            5 => self.reset(i, arg),
            6 => {
                if let Some(id) = self.requests[i].stream {
                    let code = CODES[usize::from(arg) % CODES.len()];
                    let _ = (self.server.inner.conn.recv_stream(id)).stop(code.into());
                }
            }
            7 => {
                let code = CODES[usize::from(arg) % CODES.len()];
                (self.server.inner.conn).close(self.now, code.into(), Bytes::new());
                self.clean = false;
            }
            8 => {
                self.command(Command::Cancel(self.requests[i].id));
                self.requests[i].cancelled = true;
            }
            9 => self.request(arg),
            10 => self.goaway(arg),
            11..=13 => return self.raw(i, op & 15, arg, rest),
            // The reader would give a sign of life after that, by the real time.
            14 if self.now < self.moved + Duration::from_secs(20) => {
                self.wait(Duration::from_millis(8 * u64::from(arg)));
            }
            14 => {}
            _ => {
                let window = START >> (arg & 7);
                self.shared.window.store(window, Relaxed);
                self.shared.ping.lock().unwrap().wanted |= arg & 8 != 0;
            }
        }
        rest
    }

    /// A frame that is right, if it is in the right place.
    fn good(&mut self, i: usize, what: u8, arg: u8) {
        let r = &mut self.requests[i];
        if r.stage >= Stage::Finished || self.bytes > MOST_BYTES {
            return;
        }
        let fits = match (what, r.stage) {
            (1, Stage::Start) => {
                let (status, field) = STATUS[usize::from(arg >> 5) % STATUS.len()];
                let mut block = vec![0, 0];
                block.extend(field);
                fields(arg & 31, &mut block);
                r.left.extend(frame(1, &block));
                if status >= 200 {
                    (r.stage, r.status) = (Stage::Body, status);
                }
                true
            }
            (1, stage) => {
                let mut block = vec![0, 0];
                fields(arg | 2, &mut block);
                r.left.extend(frame(1, &block));
                r.stage = Stage::Trailers;
                stage == Stage::Body
            }
            (2, stage) => {
                let n = usize::from(arg) * usize::from(arg);
                self.bytes += n;
                let from = r.body.len();
                r.body
                    .extend((from..from + n).map(|k| (k ^ (k >> 8) ^ i) as u8));
                r.left.extend(frame(0, &r.body[from..]));
                stage == Stage::Body
            }
            (3, _) => {
                // Reserved, so that nobody relies on knowing all of them.
                let kind = 0x21 + 0x1f * u64::from(arg);
                r.left.extend(frame(kind, &vec![arg; arg.into()]));
                true
            }
            (_, stage) => {
                r.stage = Stage::Finished;
                if stage == Stage::Start {
                    // `h3` gives up the whole connection then, not only this answer.
                    self.clean = false;
                    r.stage = Stage::Broken;
                    r.left.clear();
                    let id = r.stream;
                    if let Some(id) = id {
                        let _ = self.server.inner.conn.send_stream(id).finish();
                    }
                }
                true
            }
        };
        self.requests[i].open = true;
        if !fits {
            self.requests[i].stage = Stage::Broken;
            self.clean = false;
        }
    }

    fn reset(&mut self, i: usize, arg: u8) {
        let r = &mut self.requests[i];
        if r.stage >= Stage::Finished {
            return;
        }
        (r.stage, r.left) = (Stage::Broken, vec![]);
        if let Some(id) = r.stream {
            let code = VarInt::from(CODES[usize::from(arg) % CODES.len()]);
            let _ = self.server.inner.conn.send_stream(id).reset(code);
        }
    }

    fn goaway(&mut self, arg: u8) {
        let Some(id) = self.control else { return };
        let arg = arg % 16;
        self.clean &= self.goaway.is_none_or(|before| arg <= before);
        self.goaway = Some(arg);
        self.write(id, &frame(7, &[4 * arg]));
    }

    /// Bytes as they are in the input: in an answer, on a new stream or on the control stream.
    fn raw<'d>(&mut self, i: usize, what: u8, arg: u8, rest: &'d [u8]) -> &'d [u8] {
        let (bytes, rest) = rest.split_at(rest.len().min(arg.into()));
        self.clean = false;
        match what {
            11 => {
                let r = &mut self.requests[i];
                r.left.extend(bytes);
                r.open = !r.left.is_empty();
                r.stage = Stage::Broken;
            }
            12 => {
                if let Some(id) = self.server.inner.conn.streams().open(Dir::Uni) {
                    self.write(id, bytes);
                    if arg & 1 != 0 {
                        let _ = self.server.inner.conn.send_stream(id).finish();
                    }
                }
            }
            _ => {
                if let Some(id) = self.control {
                    self.write(id, bytes);
                }
            }
        }
        rest
    }

    /// Everything that was sent has arrived.
    fn check(&self) {
        if !self.clean {
            return;
        }
        assert!(self.over.is_none() || self.goaway.is_some(), "it was over");
        for r in self.requests.iter().filter(|r| !r.cancelled) {
            let seen = r.seen.lock().unwrap();
            let known = r.stream.is_some() && r.stage != Stage::Broken;
            // An answer that has begun goes on all the same.
            let left_out = (self.goaway.zip(r.stream))
                .is_some_and(|(n, id)| u64::from(id) >= 4 * u64::from(n))
                && seen.status.is_none();
            if seen.stopped {
                assert!(r.stage == Stage::Broken || r.body.starts_with(&seen.body));
            } else if left_out {
                assert!(seen.end.is_some_and(|e| e.is_err()), "nobody ends it");
            } else if known {
                assert_eq!(seen.status, (r.stage > Stage::Start).then_some(r.status));
                assert!(
                    seen.body == r.body,
                    "{} of {}",
                    seen.body.len(),
                    r.body.len()
                );
                assert_eq!(seen.end, (r.stage == Stage::Finished).then_some(Ok(())));
            } else {
                assert!(seen.end.is_some_and(|e| e.is_err()), "{:?}", seen.end);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_of_all_kinds() {
        let c = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
        let http3 = Http3::new(c.cert.der().to_vec(), c.key_pair.serialize_der());
        // Two whole answers, one of them in pieces, then one that is cut off.
        http3.answer(&[
            0, 0x01, 0x22, 0x02, 200, 0x00, 9, 0x09, 0, 0x11, 0x41, 0x12, 100, 0x03, 7, 0x02, 90,
            0x04, 0, 0x00, 0, 0x11, 9, 0x14, 0, 0x09, 0, 0x21, 1, 0x22, 40, 0x25, 5,
        ]);
        // A GOAWAY that leaves out both requests, one of them with an answer that has begun.
        http3.answer(&[
            0, 0x01, 0x22, 0x09, 0, 0x3a, 0, 0x0e, 0x10, 0x0f, 0x2a, 0x02, 0x59, 0x20, 4, 0,
        ]);
        let mut n = 1_u64;
        let mut next = || {
            n = n
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (n >> 33) as u8
        };
        for _ in 0..300 {
            let len = next() / 2;
            http3.answer(&(0..len).map(|_| next()).collect::<Vec<_>>());
        }
    }
}
