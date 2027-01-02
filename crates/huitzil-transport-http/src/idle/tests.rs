// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::{HttpClientConfig, http::build_agent};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;

const LARGE: usize = 256 << 10;
type Response = ureq::http::Response<ureq::Body>;

struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
    closed: Arc<AtomicUsize>,
    spare: Arc<AtomicUsize>,
}

impl Server {
    fn new() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicUsize::new(0));
        let spare = Arc::new(AtomicUsize::new(0));
        let (done, count, seen) = (stop.clone(), closed.clone(), spare.clone());
        let accept = thread::spawn(move || {
            for (id, conn) in listener.incoming().enumerate() {
                if done.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = conn else { break };
                let (closed, spare) = (count.clone(), seen.clone());
                thread::spawn(move || {
                    let _ = serve(stream, id + 1, &spare);
                    closed.fetch_add(1, Ordering::Release);
                });
            }
        });
        Self {
            addr,
            stop,
            accept: Some(accept),
            closed,
            spare,
        }
    }
    fn url(&self, path: &str) -> String {
        format!("http://{}/{path}", self.addr)
    }
    fn request(&self, agent: &ureq::Agent, path: &str) -> Response {
        agent
            .get(self.url(path))
            .call()
            .unwrap_or_else(|_| panic!("test request failed"))
    }
    fn get(&self, agent: &ureq::Agent, path: &str) -> usize {
        consume(self.request(agent, path))
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(t) = self.accept.take() {
            t.join().unwrap();
        }
    }
}

fn serve(stream: TcpStream, id: usize, spare: &AtomicUsize) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let path = line.split_whitespace().nth(1).unwrap_or_default();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 {
                return Ok(());
            }
            if header == "\r\n" {
                break;
            }
        }
        let size = match path {
            "/large" => LARGE,
            "/medium" => LARGE / 2,
            _ => 1,
        };
        let status = if path == "/warm" {
            "206 Partial Content\r\nContent-Range: bytes 0-0/100"
        } else {
            "200 OK"
        };
        let close = if path == "/close" {
            "Connection: close\r\n"
        } else {
            ""
        };
        let mut wire =
            format!("HTTP/1.1 {status}\r\n{close}Content-Length: {size}\r\nX-Id: {id}\r\n\r\n")
                .into_bytes();
        wire.resize(wire.len() + size, id as u8);
        if path == "/extra" {
            wire.extend_from_slice(b"extra");
        }
        if path == "/warm" {
            spare.store(id, Ordering::Release);
        }
        reader.get_mut().write_all(&wire)?;
        if path == "/stale" {
            return Ok(());
        }
    }
}

fn consume(response: Response) -> usize {
    let Some(id) = response
        .headers()
        .get("x-id")
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    else {
        panic!("missing test connection id")
    };
    let mut data = Vec::new();
    assert!(
        response
            .into_body()
            .into_reader()
            .read_to_end(&mut data)
            .is_ok()
    );
    assert!(!data.is_empty() && data.iter().all(|b| *b == id as u8));
    id
}
fn agent() -> ureq::Agent {
    build_agent(&Default::default(), None).unwrap()
}
fn wait(ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(3);
    while !ready() {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn recent_large_and_coldest() {
    let s = Server::new();
    let a = agent();
    let first = s.request(&a, "large");
    let second = s.request(&a, "large");
    let small = s.get(&a, "small");
    let older = consume(first);
    let recent = consume(second);
    assert_ne!(older, recent);
    assert_eq!(s.get(&a, "small"), recent);
    let stats = Arc::new(crate::http::StatsInner::default());
    crate::http::warm_connection(
        a.clone(),
        crate::HttpConfig::new(s.url("warm")),
        stats.clone(),
        Arc::new(crate::http::CancelInner::new()),
        Arc::new(crate::http::InterruptInner::new()),
        0,
    );
    wait(|| stats.snapshot().warmup_bytes == 1);
    assert_eq!(s.spare.load(Ordering::Acquire), small);
    assert_eq!(s.get(&a, "small"), recent);
}

#[test]
fn cumulative_threshold_and_scope() {
    let s = Server::new();
    let a = agent();
    let held = s.request(&a, "small");
    let data = s.get(&a, "medium");
    assert_eq!(s.get(&a, "medium"), data);
    let cold = consume(held);
    assert_ne!(cold, data);
    let result = with_choice(Choice::Coldest, || {
        assert_eq!(s.get(&a, "small"), cold);
        a.get("invalid").call()
    });
    assert!(result.is_err());
    assert!(CHOICE.with_borrow(|c| matches!(c, Choice::Best)));
    assert_eq!(s.get(&a, "small"), data);
    assert!(std::panic::catch_unwind(|| with_choice(Choice::Coldest, || panic!("test"))).is_err());
    assert!(CHOICE.with_borrow(|c| matches!(c, Choice::Best)));
}

#[test]
fn clean_drop_only() {
    let s = Server::new();
    let a = agent();
    // Guards ureq's is_open-before-drop contract. A missing probe must lose reuse.
    assert_eq!(s.get(&a, "small"), 1);
    assert_eq!(s.get(&a, "small"), 1);
    drop(s.request(&a, "large"));
    assert_eq!(s.get(&a, "extra"), 2);
    assert_eq!(s.get(&a, "close"), 3);
    assert_eq!(s.get(&a, "stale"), 4);
    wait(|| s.closed.load(Ordering::Acquire) >= 4);
    assert_eq!(s.get(&a, "small"), 5);
}

#[test]
fn limits_and_hosts() {
    for cfg in [
        HttpClientConfig {
            max_idle_connections: 0,
            ..Default::default()
        },
        HttpClientConfig {
            max_idle_connections_per_host: 0,
            ..Default::default()
        },
        HttpClientConfig {
            max_idle_age_ms: 0,
            ..Default::default()
        },
        HttpClientConfig {
            max_idle_age_ms: 20,
            ..Default::default()
        },
    ] {
        let a = build_agent(&cfg, None).unwrap();
        let s = Server::new();
        assert_eq!(s.get(&a, "small"), 1);
        if cfg.max_idle_age_ms == 20 {
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(s.get(&a, "small"), 2);
    }
    let s = Server::new();
    let other = Server::new();
    let a = build_agent(
        &HttpClientConfig {
            max_idle_connections: 2,
            max_idle_connections_per_host: 1,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let cold = s.request(&a, "small");
    let hot = s.get(&a, "large");
    assert_ne!(consume(cold), hot);
    assert_eq!(other.get(&a, "small"), 1);
    assert_eq!(s.get(&a, "small"), hot);
    let third = Server::new();
    assert_eq!(third.get(&a, "small"), 1);
    assert_eq!(other.get(&a, "small"), 2);
    assert_eq!(s.get(&a, "small"), hot);
}

#[test]
fn last_client_closes_idle() {
    let s = Server::new();
    let client = crate::HttpClient::new(&Default::default()).unwrap();
    let other = client.clone();
    let idle = s.get(&client.agent, "small");
    drop(client);
    assert_eq!(s.get(&other.agent, "small"), idle);
    drop(other);
    wait(|| s.closed.load(Ordering::Acquire) == 1);
}

#[test]
fn active_response_retains_agent_until_return() {
    let s = Server::new();
    let a = agent();
    let held = s.request(&a, "large");
    s.get(&a, "small");
    drop(a);
    consume(held);
    wait(|| s.closed.load(Ordering::Acquire) == 2);
}

#[test]
fn schemes_and_proxies_are_distinct() {
    let authority = Authority::from_static("example.test");
    let direct = Key(Scheme::HTTP, authority.clone(), None);
    let tls = Key(Scheme::HTTPS, authority.clone(), None);
    let tunnel = Key(
        Scheme::HTTP,
        authority.clone(),
        Some(ureq::Proxy::new("http://proxy.test").unwrap()),
    );
    let other = Key(
        Scheme::HTTP,
        authority,
        Some(ureq::Proxy::new("http://other.test").unwrap()),
    );
    assert!(direct != tls && direct != tunnel && tunnel != other);
}

#[test]
fn concurrent_borrowers() {
    let s = Server::new();
    let a = agent();
    for _ in 0..8 {
        thread::scope(|scope| {
            // Hold every checkout until all four have arrived, then return concurrently.
            let reads: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| s.request(&a, "medium")))
                .collect();
            let held: Vec<_> = reads.into_iter().map(|t| t.join().unwrap()).collect();
            let returns: Vec<_> = held
                .into_iter()
                .map(|response| scope.spawn(|| consume(response)))
                .collect();
            let mut ids: Vec<_> = returns.into_iter().map(|t| t.join().unwrap()).collect();
            ids.sort_unstable();
            assert_eq!(ids, [1, 2, 3, 4]);
        });
    }
}

/// Always open, and notes when it is dropped.
fn dummy(received: u64, closed: Arc<AtomicBool>) -> Socket {
    use ureq::unversioned::transport::{Buffers, LazyBuffers, NextTimeout};
    #[derive(Debug)]
    struct Dummy(LazyBuffers, Arc<AtomicBool>);
    impl Drop for Dummy {
        fn drop(&mut self) {
            self.1.store(true, Ordering::Release);
        }
    }
    impl Transport for Dummy {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.0
        }
        fn is_open(&mut self) -> bool {
            true
        }
        fn await_input(&mut self, _: NextTimeout) -> Result<bool, ureq::Error> {
            unreachable!()
        }
        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), ureq::Error> {
            unreachable!()
        }
    }
    Socket {
        transport: Box::new(Dummy(LazyBuffers::new(32, 32), closed)),
        received,
    }
}

#[test]
fn unprobed_and_late_drops_close() {
    use crate::probe::ProbeTransport;
    for late in [false, true] {
        let store = Arc::new(Store::new(&Default::default()));
        let closed = Arc::new(AtomicBool::new(false));
        let socket = dummy(0, closed.clone());
        let key = Key(Scheme::HTTP, Authority::from_static("example.test"), None);
        let mut transport = ProbeTransport::new(&store, key, socket);
        if late {
            assert!(transport.is_open());
            drop(store);
        }
        drop(transport);
        assert!(closed.load(Ordering::Acquire));
    }
}

#[test]
fn a_segment_ahead_leaves_two_connections() {
    let s = Server::new();
    let a = agent();
    let spare = SpareConnections::default();
    let ahead = || with_choice(Choice::Ahead(spare.clone()), || s.request(&a, "small"));
    let held: Vec<_> = (0..3).map(|_| s.request(&a, "small")).collect();
    let mut held = held.into_iter().map(consume);
    assert_eq!(held.next(), Some(1));
    // 1 is left alone, and then 1 and 2.
    assert_eq!(consume(ahead()), 4);
    let fourth = s.request(&a, "small");
    assert_eq!(held.next(), Some(2));
    assert_eq!(consume(ahead()), 5);
    // There are more than two: the most recent one.
    assert_eq!(consume(ahead()), 5);
    let fifth = s.request(&a, "small");
    assert_eq!(consume(ahead()), 6);
    let sixth = s.request(&a, "small");
    // No more than three new ones, until playback begins somewhere else.
    assert_eq!(consume(ahead()), 2);
    spare.renew();
    assert_eq!(consume(ahead()), 7);
    // Another host has none that could be left.
    let other = Server::new();
    let request = || other.request(&a, "small");
    assert_eq!(
        consume(with_choice(Choice::Ahead(spare.clone()), request)),
        1
    );
    assert!(spare.open_another());
    let rest = [fourth, fifth, sixth].map(consume);
    assert_eq!(rest, [4, 5, 6]);
}

/// The one before it may be here already when a segment is asked for, or still on its way.
#[test]
fn a_film_gets_to_four_connections_in_any_case() {
    for complete in 0..4 {
        let (s, a) = (Server::new(), agent());
        let spare = SpareConnections::default();
        let ahead = || with_choice(Choice::Ahead(spare.clone()), || s.request(&a, "small"));
        assert_eq!(s.get(&a, "small"), 1);
        let mut film: Vec<_> = (0..complete).map(|_| consume(ahead())).collect();
        let mut reading = ahead();
        for _ in 0..6 {
            let next = ahead();
            film.push(consume(std::mem::replace(&mut reading, next)));
        }
        let next = ahead();
        // Two are in use. A skip finds two others.
        let skip = [s.request(&a, "small"), s.request(&a, "small")];
        film.extend([reading, next].map(consume));
        assert_eq!(film.iter().max(), Some(&4), "{complete}");
        assert!(skip.map(consume).iter().all(|n| *n <= 4), "{complete}");
    }
}

#[test]
fn a_segment_ahead_uses_one_that_rested() {
    let store = Store::new(&Default::default());
    let host = || Key(Scheme::HTTP, Authority::from_static("example.test"), None);
    for n in 1..=4 {
        store.put(host(), dummy(n, Arc::default()));
    }
    let spare = SpareConnections::default();
    let ahead = || {
        let socket = with_choice(Choice::Ahead(spare.clone()), || store.take(&host())).unwrap();
        let n = socket.received;
        store.put(host(), socket);
        n
    };
    assert_eq!(ahead(), 4);
    // Just over a third of 45 s. A computer that has just started can't go back that far.
    if let Some(then) = Instant::now().checked_sub(Duration::from_secs(16)) {
        store.entries.lock().unwrap()[0].since = then;
        // Then the most recent one is best again.
        assert_eq!((ahead(), ahead()), (1, 1));
    }
}

#[test]
fn a_host_with_one_idle_connection_keeps_one() {
    let cfg = HttpClientConfig {
        max_idle_connections_per_host: 1,
        ..Default::default()
    };
    let (s, a) = (Server::new(), build_agent(&cfg, None).unwrap());
    assert_eq!(s.get(&a, "small"), 1);
    let choice = Choice::Ahead(SpareConnections::default());
    assert_eq!(with_choice(choice, || s.get(&a, "small")), 1);
}

/// Which connection a request with this turn gets, on a thread of its own.
fn on_thread(
    client: &crate::HttpClient,
    url: String,
    turn: crate::ConnectionTurn,
) -> thread::JoinHandle<u8> {
    let client = client.clone();
    thread::spawn(move || {
        let mut cfg = crate::HttpConfig::new(url);
        cfg.turn = Some(turn);
        connection(&client, cfg)
    })
}
/// The server fills each answer with the connection's number.
fn connection(client: &crate::HttpClient, cfg: crate::HttpConfig) -> u8 {
    use huitzil_core::ByteSource;
    let mode = crate::Mode::Progressive;
    let mut source = crate::HttpSource::open_with_client(client, cfg, mode).unwrap();
    let mut data = [0; 2];
    assert_eq!(source.read_at(0, &mut data).unwrap(), 1);
    assert_eq!(source.read_at(1, &mut data).unwrap(), 0);
    data[0]
}

#[test]
fn a_later_first_request_gets_the_open_connection() {
    let s = Server::new();
    let client = crate::HttpClient::new(&Default::default()).unwrap();
    assert_eq!(
        connection(&client, crate::HttpConfig::new(s.url("small"))),
        1
    );
    let (first, second) = crate::ConnectionTurn::pair();
    let second = on_thread(&client, s.url("small"), second);
    thread::sleep(Duration::from_millis(3));
    // An answer larger than the buffer keeps the connection busy, however late the second request looks.
    let mut cfg = crate::HttpConfig::new(s.url("large"));
    cfg.stream_buffer = (LARGE / 4) as u32;
    cfg.turn = Some(first);
    let mode = crate::Mode::Progressive;
    let mut source = crate::HttpSource::open_with_client(&client, cfg, mode).unwrap();
    let mut data = [0];
    huitzil_core::ByteSource::read_at(&mut source, 0, &mut data).unwrap();
    assert_eq!((data[0], second.join().unwrap()), (1, 2));
}

#[test]
fn a_turn_does_not_outlast_its_partner() {
    let s = Server::new();
    let client = crate::HttpClient::new(&Default::default()).unwrap();
    assert_eq!(
        connection(&client, crate::HttpConfig::new(s.url("small"))),
        1
    );
    // The partner never starts, fails before it connects, or has been long done.
    let (first, second) = crate::ConnectionTurn::pair();
    let began = Instant::now();
    assert_eq!(
        on_thread(&client, s.url("small"), second.clone())
            .join()
            .unwrap(),
        1
    );
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(on_thread(&client, s.url("small"), first).join().unwrap(), 1);
    assert_eq!(
        on_thread(&client, s.url("small"), second).join().unwrap(),
        1
    );
}
