// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::mpsc;
use std::time::Duration;

use crate::tls_record::certificate;
type Peer = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;
fn pair() -> (Arc<Session>, Peer, String) {
    let (config, der) = certificate();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let tcp = TcpStream::connect(addr).unwrap();
    let (remote, _) = listener.accept().unwrap();
    remote
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der.into()).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(crate::http::tls_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"h2".to_vec()];
    let mut tls = rustls::ClientConnection::new(Arc::new(client), addr.ip().into()).unwrap();
    let handle = thread::spawn(move || {
        while tls.is_handshaking() {
            tls.complete_io(&mut &tcp).unwrap();
        }
        Session::start(tcp, tls, Duration::ZERO, STREAM_WINDOW).unwrap()
    });
    let mut peer = Peer::new(
        rustls::ServerConnection::new(Arc::new(config)).unwrap(),
        remote,
    );
    peer.read_exact(&mut [0; 24]).unwrap();
    frame(&mut peer, 4, 0, 0, &[0, 3, 0, 0, 0, 2]);
    (handle.join().unwrap(), peer, format!("https://{addr}/"))
}
// Write frames directly so a GOAWAY can name any last stream.
fn frame(peer: &mut Peer, kind: u8, flags: u8, id: u8, data: &[u8]) {
    let mut bytes = (data.len() as u32).to_be_bytes()[1..].to_vec();
    bytes.extend([kind, flags, 0, 0, 0, id]);
    bytes.extend(data);
    peer.write_all(&bytes).unwrap();
    peer.flush().unwrap();
}
fn read_frame(peer: &mut Peer) -> (u8, u8, Vec<u8>) {
    let mut h = [0; 9];
    peer.read_exact(&mut h).unwrap();
    let mut bytes = vec![0; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
    peer.read_exact(&mut bytes).unwrap();
    (h[3], h[8], bytes)
}
fn next(peer: &mut Peer, kind: u8) -> (u8, Vec<u8>) {
    loop {
        let (ty, id, bytes) = read_frame(peer);
        if ty == kind {
            return (id, bytes);
        }
    }
}
type Event = Result<Vec<u8>, StreamError>;
struct Capture(mpsc::Sender<Event>);
impl Sink for Capture {
    fn head(&mut self, status: StatusCode, _: HeaderMap, _: Duration) -> bool {
        status == 200
    }
    fn data(&mut self, b: Bytes) -> bool {
        self.0.send(Ok(b.to_vec())).is_ok()
    }
    fn end(&mut self, r: Result<(), StreamError>) {
        let _ = self.0.send(r.map(|_| vec![]));
    }
}
/// Takes nothing before `open`.
struct Held(Arc<AtomicBool>, Capture);
impl Sink for Held {
    fn head(&mut self, status: StatusCode, h: HeaderMap, d: Duration) -> bool {
        self.1.head(status, h, d)
    }
    fn room(&mut self) -> bool {
        self.0.load(Relaxed)
    }
    fn data(&mut self, b: Bytes) -> bool {
        self.1.data(b)
    }
    fn end(&mut self, r: Result<(), StreamError>) {
        self.1.end(r)
    }
}
fn post(session: &Session, url: &str) -> (usize, mpsc::Receiver<Event>) {
    let (tx, rx) = mpsc::channel();
    let id = session
        .request(
            Request::post(url).body(()).unwrap(),
            Some(Bytes::from_static(b"body")),
            Box::new(Capture(tx)),
        )
        .unwrap();
    (id, rx)
}
fn event(rx: &mpsc::Receiver<Event>) -> Event {
    rx.recv_timeout(Duration::from_secs(3)).unwrap()
}
#[test]
fn concurrent_post_goaway() {
    let (s, mut peer, url) = pair();
    let (_, a) = post(&s, &url);
    let (_, b) = post(&s, &url);
    assert_eq!(next(&mut peer, 0), (1, b"body".to_vec()));
    assert_eq!(next(&mut peer, 0), (3, b"body".to_vec()));
    frame(&mut peer, 7, 0, 0, &[0, 0, 0, 1, 0, 0, 0, 0]);
    assert_eq!(event(&b), Err(StreamError::GoAway));
    frame(&mut peer, 1, 5, 1, &[0x88]);
    assert_eq!(event(&a), Ok(vec![]));
    assert!(!s.usable());
}
#[test]
fn cancel_refused_and_cut() {
    let (s, mut peer, url) = pair();
    let (id, a) = post(&s, &url);
    next(&mut peer, 0);
    frame(&mut peer, 1, 4, 1, &[0x88]);
    frame(&mut peer, 0, 0, 1, b"part");
    assert_eq!(event(&a), Ok(b"part".to_vec()));
    assert_eq!(s.max_streams(), 2);
    let (_, b) = post(&s, &url);
    let (_, c) = post(&s, &url);
    assert_eq!(next(&mut peer, 0).0, 3);
    s.cancel(id);
    assert_eq!(next(&mut peer, 3), (1, 8u32.to_be_bytes().to_vec()));
    frame(&mut peer, 3, 0, 3, &7u32.to_be_bytes());
    assert_eq!(event(&b), Err(StreamError::Refused));
    drop(peer);
    assert_eq!(event(&c), Err(StreamError::Lost));
}
/// HTTP-D108: a server may close the connection once it has sent everything.
#[test]
fn a_complete_answer_waits_for_its_reader_after_the_end() {
    for complete in [true, false] {
        let (s, mut peer, url) = pair();
        let (open, (tx, rx)) = (Arc::new(AtomicBool::new(false)), mpsc::channel());
        let request = Request::get(&url).body(()).unwrap();
        s.request(request, None, Box::new(Held(open.clone(), Capture(tx))))
            .unwrap();
        next(&mut peer, 1);
        frame(&mut peer, 1, 4, 1, &[0x88]);
        frame(&mut peer, 0, 0, 1, b"one");
        frame(&mut peer, 0, u8::from(complete), 1, b"two");
        frame(&mut peer, 7, 0, 0, &[0, 0, 0, 1, 0, 0, 0, 0]);
        drop(peer);
        while s.usable() {
            thread::yield_now();
        }
        // The connection has ended by then.
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        open.store(true, Relaxed);
        s.wake();
        assert_eq!(event(&rx), Ok(b"one".to_vec()));
        assert_eq!(event(&rx), Ok(b"two".to_vec()));
        assert_eq!(event(&rx).is_ok(), complete);
    }
}
/// The next film starts on this connection and waits for its first bytes.
#[test]
fn a_kept_connection_is_no_longer_calm() {
    let (session, _peer, _) = pair();
    session.calm(true);
    assert_eq!(session.shared.meter.need(), crate::gather::Need::Later);
    assert!(session.idle(Instant::now() + Duration::from_secs(60)));
    assert_eq!(session.shared.meter.need(), crate::gather::Need::Waited);
}
#[test]
fn silent_shutdown() {
    for explicit in [true, false] {
        let (s, mut peer, url) = pair();
        let (_, a) = post(&s, &url);
        next(&mut peer, 0);
        if explicit {
            s.close()
        }
        drop(s);
        assert_eq!(event(&a), Err(StreamError::Lost));
    }
}
pub(crate) mod reader;

// A ping is a barrier for WINDOW_UPDATE frames already written by the driver.
fn allowance(peer: &mut Peer) -> usize {
    frame(peer, 6, 0, 0, &[7; 8]);
    let mut credit = 0;
    loop {
        match read_frame(peer) {
            (8, 0, data) => credit += u32::from_be_bytes(data.try_into().unwrap()) as usize,
            (6, 0, data) => {
                assert_eq!(data, [7; 8]);
                return credit;
            }
            _ => {}
        }
    }
}

#[test]
fn connection_window() {
    let (s, mut peer, url) = pair();
    let mib = 1 << 20;
    frame(&mut peer, 4, 1, 0, &[]);
    // The driver may answer the first ping before it asks for more.
    let (mut credit, until) = (65535, Instant::now() + Duration::from_secs(3));
    while credit < mib && Instant::now() < until {
        credit += allowance(&mut peer);
    }
    assert_eq!(credit, mib);
    let (_, rx) = post(&s, &url);
    next(&mut peer, 0);
    frame(&mut peer, 1, 4, 1, &[0x88]);
    s.window(4 << 20);
    let grant = next(&mut peer, 8);
    assert_eq!(grant, (0, (3u32 << 20).to_be_bytes().to_vec()));
    s.window(1 << 20);
    assert_eq!(allowance(&mut peer), 0);
    for i in 0..4 {
        for _ in 0..16 {
            frame(&mut peer, 0, 0, 1, &[5; 65536]);
        }
        let mut got = 0;
        while got < mib {
            got += event(&rx).unwrap().len();
        }
        assert_eq!(got, mib);
        let mut more = allowance(&mut peer);
        if i < 3 {
            assert_eq!(more, 0);
        } else {
            // The driver frees the last piece just after handing it over.
            let until = Instant::now() + Duration::from_secs(3);
            while more < mib / 2 && Instant::now() < until {
                more += allowance(&mut peer);
            }
            assert!((mib / 2..=mib).contains(&more));
        }
    }
}

fn wait_echo(s: &Session) -> Echo {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(e) = s.echo() {
            return e;
        }
        assert!(Instant::now() < until);
        thread::yield_now();
    }
}

#[test]
fn ping_time_and_replacement() {
    // The first pause begins with the connection.
    let start = Instant::now();
    let (s, mut peer, _) = pair();
    s.watch();
    s.ping();
    let (_, first) = next(&mut peer, 6);
    s.ping();
    frame(&mut peer, 6, 1, 0, &first);
    let (_, second) = next(&mut peer, 6);
    assert!(s.echo().is_none());
    let delay = Duration::from_millis(30);
    thread::sleep(delay);
    frame(&mut peer, 6, 1, 0, &second);
    let echo = wait_echo(&s);
    assert!(echo.took >= delay && echo.took <= echo.at.duration_since(start));
    assert!(s.pause() >= delay && s.pause() <= start.elapsed());
    assert!(s.echo().is_none());
}

#[test]
fn unanswered_ping_and_disconnect() {
    for close in [false, true] {
        let (s, mut peer, _) = pair();
        s.ping();
        next(&mut peer, 6);
        if close {
            drop(peer);
            let until = Instant::now() + Duration::from_secs(3);
            while s.usable() {
                assert!(Instant::now() < until);
                thread::yield_now();
            }
        } else {
            allowance(&mut peer);
            assert!(s.usable());
            s.close();
        }
        assert!(s.echo().is_none());
    }
}
