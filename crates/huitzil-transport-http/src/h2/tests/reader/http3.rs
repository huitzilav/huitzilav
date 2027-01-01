// SPDX-License-Identifier: MPL-2.0
//! When a film uses HTTP/3, next to a server that speaks HTTP/2 or HTTP/1.1 over TCP (HTTP-D84
//! and D85).
use super::parts::{LONG, check_part};
use super::*;
use crate::h3::tests::reader::{Film, Mode as Quic};
use crate::{HttpSource, TransportMonitor};
use huitzil_core::ByteSource;
use std::net::UdpSocket;
use std::time::SystemTime;

/// The same file over both.
struct Both {
    tcp: Server,
    quic: Film,
}
impl Both {
    fn new(tcp: Mode, quic: Quic) -> Self {
        let ((tls, theirs), (mut cfg, ours)) = (certificate(), certificate());
        if tcp == Mode::One {
            cfg.alpn_protocols.remove(0);
        }
        let client = HttpClientConfig {
            tls_roots: TlsRoots::Custom(vec![ours, theirs.clone()]),
            read_timeout_ms: 3000,
            stall_timeout_ms: 3000,
            ..Default::default()
        };
        let quic = Film::with_tls(quic, tls, theirs, client.clone());
        let tcp = Server::configured(tcp, cfg, client);
        tcp.log.http3.store(quic.server.addr.port(), Relaxed);
        Self { tcp, quic }
    }
    /// After a first film, which finds out that HTTP/3 works there.
    fn known(tcp: Mode, quic: Quic) -> (Self, Arc<SharedReader>) {
        let both = Self::new(tcp, quic);
        let r = both.tcp.open();
        wait("the handshake", || confirmed(&both.tcp));
        // On a busy machine, one of the film's own connections can come after that and use it too.
        assert_ne!(both.quic.server.log.accepted.load(Relaxed), 0);
        assert_eq!(both.quic.requests(), []);
        both.quic_first(true);
        (both, r)
    }
    fn quic_first(&self, yes: bool) {
        let known = &self.tcp.client.alternatives;
        known.quic_first.store(yes, Relaxed);
    }
    /// No answer to anything any more.
    fn block(&self) {
        self.quic.server.log.forgotten.store(usize::MAX, Relaxed);
    }
    fn over_tcp(&self) -> usize {
        let log = &self.tcp.log;
        log.requests.load(Relaxed) + log.classic.load(Relaxed)
    }
}
fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(8), "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}
fn address(server: &Server) -> (String, u16) {
    (server.addr.ip().to_string(), server.addr.port())
}
fn offered(server: &Server) -> Option<crate::alternatives::Offer> {
    let (host, port) = address(server);
    let known = &server.client.alternatives;
    known.find(&host, port, SystemTime::now(), Instant::now())
}
fn confirmed(server: &Server) -> bool {
    offered(server).is_some_and(|o| o.handshake.is_some())
}

#[test]
fn the_next_film_uses_http3() {
    for tcp in [Mode::Normal, Mode::One] {
        let (both, first) = Both::known(tcp, Quic::Normal);
        check(&first, 9 << 20, 300_000);
        assert_eq!(both.quic.requests(), [], "its connections are still good");
        let r = both.tcp.open();
        check(&r, 0, 300_000);
        check(&r, 20 << 20, 300_000);
        assert!(both.quic.requests().len() >= 3, "{tcp:?}");
        let stats = r.stats();
        assert!(stats.http3_bytes * 10 > stats.bytes_received * 9);
        assert_eq!(first.stats().http3_bytes, 0);
    }
}

#[test]
fn nothing_goes_over_udp_unless_it_may() {
    let both = Both::new(Mode::Normal, Quic::Normal);
    let mut cfg = HttpConfig::new(format!("https://{}/file", both.tcp.addr));
    (cfg.http2, cfg.own_connections) = (true, true);
    assert!(!cfg.http3);
    for _ in 0..2 {
        let r = SharedReader::new(&both.tcp.client, cfg.clone());
        assert_eq!(r.open(), Ok(SIZE));
        thread::sleep(Duration::from_millis(100));
        assert_eq!(r.stats().udp_packets_sent, 0);
    }
    assert!(offered(&both.tcp).is_none());
    assert_eq!(both.quic.server.log.accepted.load(Relaxed), 0);
}

/// The first film asks quietly, and the next one doesn't ask at all.
#[test]
fn a_network_without_udp_costs_nothing() {
    let nobody = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let server = Server::new(Mode::Normal);
    let port = nobody.local_addr().unwrap().port();
    server.log.http3.store(port, Relaxed);
    let first = server.open();
    wait("the first packet", || first.stats().udp_packets_sent > 0);
    let second = server.open();
    check(&second, 0, 300_000);
    wait("giving up", || offered(&server).is_none());
    let third = server.open();
    check(&third, 0, 300_000);
    assert_eq!(second.stats().udp_packets_sent, 0);
    assert_eq!(third.stats().udp_packets_sent, 0);
}

#[test]
fn udp_that_stopped_working_costs_a_moment() {
    quick(Duration::from_secs(1), || {
        let (both, _first) = Both::known(Mode::Normal, Quic::Normal);
        both.quic_first(false);
        both.block();
        let start = Instant::now();
        let r = both.tcp.open();
        check(&r, 0, 300_000);
        let took = start.elapsed();
        assert_eq!(both.quic.requests(), []);
        wait("giving up", || offered(&both.tcp).is_none());
        (took, ())
    });
}

#[test]
fn a_film_goes_on_when_udp_stops() {
    quick(Duration::from_secs(4), || {
        let (both, _first) = Both::known(Mode::Normal, Quic::Normal);
        let r = both.tcp.open();
        check(&r, 0, 300_000);
        let before = both.over_tcp();
        both.quic_first(false);
        both.block();
        let start = Instant::now();
        check(&r, 20 << 20, 3 << 20);
        let took = start.elapsed();
        assert!(both.over_tcp() > before);
        assert_eq!(both.tcp.log.classic.load(Relaxed), 0);
        wait("giving up", || offered(&both.tcp).is_none());
        (took, ())
    });
}

/// What goes wrong there says nothing about HTTP/2.
#[test]
fn http2_comes_after_http3() {
    for quic in [
        Quic::AlwaysRefuse(0),
        Quic::AlwaysRefuse(8 << 20),
        Quic::Misdirected(0),
        Quic::Misdirected(8 << 20),
    ] {
        let (both, _first) = Both::known(Mode::Normal, quic);
        let r = both.tcp.open();
        for at in [0, 12 << 20, 20 << 20] {
            check(&r, at, 300_000);
        }
        assert_ne!(both.quic.requests(), [], "{quic:?}");
        assert_eq!(both.tcp.log.classic.load(Relaxed), 0, "{quic:?}");
        assert!(offered(&both.tcp).is_none(), "{quic:?}");
    }
}

/// Redirects are followed over HTTP/1.1. The next film can use HTTP/2 all the same.
#[test]
fn a_redirect_over_http3_says_nothing_about_http2() {
    for from in [0, 8 << 20] {
        let (both, _first) = Both::known(Mode::Normal, Quic::Redirect(from));
        let r = both.tcp.open();
        check(&r, 0, 300_000);
        check(&r, 12 << 20, 300_000);
        assert_ne!(both.quic.requests(), []);
        let classic = || both.tcp.log.classic.load(Relaxed);
        r.close();
        // Its last requests can still be on their way.
        let mut before = 0;
        wait("the end of the first film", || {
            let last = std::mem::replace(&mut before, classic());
            thread::sleep(Duration::from_millis(100));
            last > 0 && last == classic()
        });
        let mut cfg = HttpConfig::new(format!("https://{}/file", both.tcp.addr));
        (cfg.http2, cfg.own_connections) = (true, true);
        let r = SharedReader::new(&both.tcp.client, cfg);
        assert_eq!(r.open(), Ok(SIZE));
        check(&r, 0, 300_000);
        assert_eq!(classic(), before, "{from}");
    }
}

/// Some networks slow UDP down.
#[test]
fn a_much_slower_http3_rests() {
    let (both, _first) = Both::known(Mode::Normal, Quic::Normal);
    let (host, port) = address(&both.tcp);
    let known = &both.tcp.client.alternatives;
    known.reached(&host, port, false, 1e12, SystemTime::now());
    // On a busy machine not every film shows its speed.
    let films = (1..10).find(|_| {
        let r = both.tcp.open();
        r.set_stream_buffer(16 << 20);
        check(&r, 0, 24 << 20);
        r.close();
        offered(&both.tcp).is_none()
    });
    assert!(films >= Some(2), "{films:?}");
}

/// A film over HTTP/3 has ended and left its connection for the next one.
fn after_a_film_over_quic() -> (Both, Arc<SharedReader>) {
    let (both, first) = Both::known(Mode::Normal, Quic::Normal);
    let r = both.tcp.open();
    check(&r, 0, 300_000);
    assert!(r.stats().http3_bytes > 0);
    r.close();
    (both, first)
}

#[test]
fn a_kept_connection_counts_for_the_film_that_uses_it() {
    one_of_three(|| {
        let (both, _first) = after_a_film_over_quic();
        let accepted = || both.quic.server.log.accepted.load(Relaxed);
        let before = accepted();
        let start = Instant::now();
        let r = both.tcp.open();
        let took = start.elapsed();
        check(&r, 0, 300_000);
        let s = r.stats();
        let new = accepted() - before;
        assert!(new == 0 || took >= SOON, "{new} after {took:?}");
        let counted =
            s.http3_bytes >= 300_000 && s.udp_packets_received > 200 && s.udp_packets_sent > 0;
        (new == 0 && counted, (new, took, s))
    });
}

/// It doesn't take the second after which a resting connection counts as dead (HTTP-D93).
#[test]
fn a_kept_connection_without_udp_costs_a_moment() {
    quick(Duration::from_secs(1), || {
        let (both, _first) = after_a_film_over_quic();
        both.quic_first(false);
        // The server confirms the first film's last packets late, which looks like an answer to a ping.
        thread::sleep(Duration::from_millis(100));
        both.block();
        let start = Instant::now();
        let r = both.tcp.open();
        let took = start.elapsed();
        // TCP doesn't wait for QUIC any more.
        let offer = offered(&both.tcp).unwrap();
        assert_eq!(offer.handshake, Some(Duration::ZERO));
        check(&r, 0, 300_000);
        check(&r, SIZE - 1000, 1000);
        assert_eq!((r.stats().http3_bytes, r.stats().retries), (0, 0));
        (took, ())
    });
}

#[test]
fn a_kept_connection_needs_the_setting() {
    let (both, _first) = after_a_film_over_quic();
    let mut cfg = HttpConfig::new(format!("https://{}/file", both.tcp.addr));
    (cfg.http2, cfg.own_connections) = (true, true);
    assert!(!cfg.http3);
    let r = SharedReader::new(&both.tcp.client, cfg);
    assert_eq!(r.open(), Ok(SIZE));
    check(&r, 0, 300_000);
    assert_eq!(r.stats().http3_bytes, 0);
}

#[test]
fn a_kept_connection_rests_with_the_server() {
    let (both, _first) = after_a_film_over_quic();
    let (host, port) = address(&both.tcp);
    let known = &both.tcp.client.alternatives;
    known.failed(&host, port, None, Instant::now());
    assert!(offered(&both.tcp).is_none());
    let r = both.tcp.open();
    check(&r, 0, 300_000);
    assert_eq!(r.stats().http3_bytes, 0);
}

#[test]
fn a_nonsense_handshake_time_is_harmless() {
    let both = Both::new(Mode::Normal, Quic::Normal);
    let (host, port) = address(&both.tcp);
    both.tcp
        .client
        .restore_http3_servers(vec![crate::Http3Server {
            host,
            port,
            http3_port: both.quic.server.addr.port(),
            until: SystemTime::now() + Duration::from_secs(3600),
            persist: true,
            handshake: Duration::MAX,
            tcp_speed: Some(u64::MAX),
            slower_films: u8::MAX,
            rests_until: Some(SystemTime::UNIX_EPOCH),
        }]);
    let r = both.tcp.open();
    check(&r, 0, 300_000);
}

fn read_all(source: &mut dyn huitzil_core::ByteSource, expected: &[u8]) {
    let mut got = Vec::with_capacity(expected.len());
    let mut buf = [0u8; 4096];
    let mut off = 0u64;
    loop {
        let n = source.read_at(off, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
        off += n as u64;
    }
    assert_eq!(got, expected);
}

#[test]
fn parts_reuse_http2_connection_concurrently() {
    use huitzil_core::ByteSource;
    let tcp = super::Server::new(Mode::Normal);
    let url = format!("https://{}/file", tcp.addr);
    let mut cfg = HttpConfig::new(url.clone());
    (cfg.own_connections, cfg.http2, cfg.http3) = (true, true, false);
    let reader = SharedReader::new(&tcp.client, cfg);

    let p1 = reader
        .part(
            &url,
            crate::Mode::Progressive,
            false,
            crate::Interrupter::new(),
        )
        .unwrap();
    let p2 = reader
        .part(
            &url,
            crate::Mode::Progressive,
            false,
            crate::Interrupter::new(),
        )
        .unwrap();
    let mut s1 = p1.open().unwrap();
    let mut s2 = p2.open().unwrap();
    assert_eq!(s1.size(), Some(16 << 10));
    assert_eq!(s2.size(), Some(16 << 10));
    let expected = bytes(0, 16 << 10);
    read_all(&mut s1, &expected);
    read_all(&mut s2, &expected);
    assert_eq!(
        tcp.log.accepted.load(Relaxed),
        1,
        "expected one shared HTTP/2 connection"
    );
    assert_eq!(tcp.log.requests.load(Relaxed), 2);
}

#[test]
fn parts_use_http2_and_upgrade_to_http3() {
    use huitzil_core::ByteSource;
    let both = Both::new(Mode::Normal, Quic::Normal);
    let url = format!("https://{}/file", both.tcp.addr);
    let mut cfg = HttpConfig::new(url.clone());
    (cfg.own_connections, cfg.http2, cfg.http3) = (true, true, true);
    let reader = SharedReader::new(&both.tcp.client, cfg);
    let expected = bytes(0, 16 << 10);

    // First part opens over HTTP/2 and learns Alt-Svc for HTTP/3.
    let p1 = reader
        .part(
            &url,
            crate::Mode::Progressive,
            false,
            crate::Interrupter::new(),
        )
        .unwrap();
    let mut s1 = p1.open().unwrap();
    assert_eq!(s1.size(), Some(16 << 10));
    read_all(&mut s1, &expected);
    drop(s1);

    // The next one tries HTTP/3 beside it, now that it is known to be fast enough (HTTP-D119).
    assert_eq!(part(&both), 0);
    assert!(!confirmed(&both.tcp));
    fast_enough(&both);
    assert_eq!(part(&both), 0);
    wait("part http3 probe", || confirmed(&both.tcp));

    // Next two parts upgrade to HTTP/3 and multiplex concurrently over one QUIC session.
    let p2 = reader
        .part(
            &url,
            crate::Mode::Progressive,
            false,
            crate::Interrupter::new(),
        )
        .unwrap();
    let p3 = reader
        .part(
            &url,
            crate::Mode::Progressive,
            false,
            crate::Interrupter::new(),
        )
        .unwrap();
    let mon2 = p2.monitor();
    let mon3 = p3.monitor();
    let mut s2 = p2.open().unwrap();
    let mut s3 = p3.open().unwrap();
    read_all(&mut s2, &expected);
    read_all(&mut s3, &expected);
    assert_eq!(mon2.stats().http3_bytes, 16 << 10);
    assert_eq!(mon3.stats().http3_bytes, 16 << 10);
    assert_eq!(
        both.tcp.log.requests.load(Relaxed),
        3,
        "subsequent parts stayed off TCP"
    );
}

/// As if parts had shown that already.
fn fast_enough(both: &Both) {
    let (host, port) = address(&both.tcp);
    both.tcp.client.alternatives.fast_enough(&host, port);
}
/// After the first parts, which find out that HTTP/3 works there.
fn after_a_part_over_quic() -> Both {
    after_a_part(Mode::Normal)
}
fn after_a_part(tcp: Mode) -> Both {
    let both = Both::new(tcp, Quic::Normal);
    part(&both);
    fast_enough(&both);
    part(&both);
    wait("the handshake", || confirmed(&both.tcp));
    assert!(part(&both) > 0);
    both
}
/// Reads one and returns what came over HTTP/3.
fn part(both: &Both) -> u64 {
    let url = format!("https://{}/file", both.tcp.addr);
    let mut cfg = HttpConfig::new(url.clone());
    (cfg.own_connections, cfg.http2, cfg.http3) = (true, true, true);
    let reader = SharedReader::new(&both.tcp.client, cfg);
    let mode = crate::Mode::Progressive;
    let part = reader.part(&url, mode, false, crate::Interrupter::new());
    let part = part.unwrap();
    let monitor = part.monitor();
    read_all(&mut part.open().unwrap(), &bytes(0, 16 << 10));
    monitor.stats().http3_bytes
}

/// HTTP-D109, with a connection that rested and with a new one.
#[test]
fn a_part_without_udp_costs_a_moment() {
    for kept in [true, false] {
        quick(Duration::from_secs(1), || {
            let both = after_a_part_over_quic();
            // The server confirms the last packets late, which looks like an answer to a ping.
            thread::sleep(Duration::from_millis(100));
            both.block();
            if !kept {
                both.tcp.client.mux.clear();
            }
            let start = Instant::now();
            assert_eq!(part(&both), 0);
            assert_eq!(part(&both), 0);
            let took = start.elapsed();
            assert_eq!(both.tcp.log.classic.load(Relaxed), 0);
            (took, ())
        });
    }
}

/// HTTP-D109: one doubt doesn't end HTTP/3 for good.
#[test]
fn parts_return_to_http3_after_a_doubt() {
    let both = after_a_part_over_quic();
    let (host, port) = address(&both.tcp);
    both.tcp.client.mux.clear();
    both.tcp.client.alternatives.doubt(&host, port);
    assert_eq!(part(&both), 0);
    wait("HTTP/3", || part(&both) > 0);
}

/// HTTP-D84 counts for parts too.
#[test]
fn a_part_uses_http3_only_if_it_may() {
    let both = after_a_part_over_quic();
    let (host, port) = address(&both.tcp);
    let known = &both.tcp.client.alternatives;
    known.failed(&host, port, None, Instant::now());
    assert_eq!(part(&both), 0);
}

/// HTTP-D119: a server whose answers are fast over TCP and held back over HTTP/3, when HTTP/3 was just tried.
struct HeldBack(Both);
impl HeldBack {
    fn new() -> Self {
        let it = Self(Both::new(Mode::Parts, Quic::Normal));
        it.whole("/one");
        assert_eq!(it.0.quic.server.log.accepted.load(Relaxed), 0);
        it.whole("/long");
        it.whole("/one");
        wait("the handshake", || confirmed(&it.0.tcp));
        assert_eq!(it.0.quic.requests(), []);
        it
    }
    fn open(&self, path: &str, resumes: bool, later: bool) -> (HttpSource, TransportMonitor) {
        self.open_with(path, |part| {
            if resumes {
                part.resume_after_cut();
            }
            // Only such a part tries HTTP/3.
            if later {
                part.leave_spares(&Default::default());
            }
        })
    }
    fn open_with(
        &self,
        path: &str,
        set: impl Fn(&mut crate::HttpPart),
    ) -> (HttpSource, TransportMonitor) {
        let url = format!("https://{}{path}", self.0.tcp.addr);
        let mut cfg = HttpConfig::new(url.clone());
        (cfg.http2, cfg.http3) = (true, true);
        if path == "/long/full" {
            cfg.stream_buffer = 1 << 20;
        }
        let reader = SharedReader::new(&self.0.tcp.client, cfg);
        let (mode, interrupter) = (crate::Mode::Progressive, crate::Interrupter::new());
        let mut part = reader.part(&url, mode, false, interrupter).unwrap();
        set(&mut part);
        let monitor = part.monitor();
        (part.open().unwrap(), monitor)
    }
    /// What came over HTTP/3 of a part that is needed now.
    fn whole(&self, path: &str) -> u64 {
        let (mut part, monitor) = self.open(path, true, false);
        let size = part.size().unwrap();
        check_part(&mut part, 0, size, true);
        monitor.stats().http3_bytes
    }
    /// Where the answers with the rest of something began.
    fn places(&self) -> Vec<u64> {
        self.0.tcp.log.parts.places.lock().unwrap().clone()
    }
    fn rests(&self) -> bool {
        offered(&self.0.tcp).is_none()
    }
}

#[test]
fn a_segment_that_is_held_back_goes_on_over_tcp() {
    let connections = || {
        let it = HeldBack::new();
        let (mut segment, monitor) = it.open("/long", true, true);
        check_part(&mut segment, 0, LONG, true);
        let s = monitor.stats();
        assert!(it.rests());
        let [from] = it.places()[..] else {
            panic!("{:?}", it.places());
        };
        // HTTP/3 went on until the rest was there.
        assert!((from..LONG - (1 << 20)).contains(&s.http3_bytes));
        assert_eq!(s.bytes_received, LONG + s.http3_bytes - from);
        assert_eq!((s.reconnects, monitor.last_error()), (0, None));
        assert_eq!(it.whole("/one"), 0);
        let log = &it.0.tcp.log;
        assert_eq!(log.classic.load(Relaxed), 0);
        log.accepted.load(Relaxed)
    };
    // All of that goes over the connection from before. On a busy machine one can seem dead (HTTP-D109).
    assert!((0..4).any(|_| connections() == 1));
}

/// Without `resume_after_cut`, and when the server sends something else.
#[test]
fn a_segment_that_cannot_move_stays() {
    let check = |path: &str| {
        let it = HeldBack::new();
        let (mut segment, monitor) = it.open(path, path != "/long", true);
        wait("the verdict", || it.rests());
        // The next part doesn't cut it.
        assert_eq!(it.whole("/one"), 0);
        check_part(&mut segment, 0, LONG, true);
        let s = monitor.stats();
        assert_eq!((s.bytes_received, s.http3_bytes), (LONG, LONG), "{path}");
        assert_eq!((s.reconnects, monitor.last_error()), (0, None), "{path}");
        assert_eq!(it.places().len(), usize::from(path == "/long/other"));
    };
    thread::scope(|all| {
        for path in ["/long", "/long/other", "/long/whole", "/long/never"] {
            all.spawn(move || check(path));
        }
    });
}

#[test]
fn a_rest_that_comes_late_is_not_needed() {
    let it = HeldBack::new();
    let (mut segment, monitor) = it.open("/long/late", true, true);
    let most = LONG - (512 << 10);
    wait("most of it", || monitor.stats().http3_bytes > most);
    it.0.tcp.log.parts.found.store(true, Relaxed);
    wait("the rest", || it.places().len() == 1);
    check_part(&mut segment, 0, LONG, true);
    let s = monitor.stats();
    assert_eq!((s.bytes_received, s.http3_bytes), (LONG, LONG));
}

#[test]
fn the_second_try_takes_a_new_connection() {
    let it = HeldBack::new();
    let (mut segment, _) = it.open("/long", true, true);
    check_part(&mut segment, 0, LONG, true);
    assert!(it.rests());
    let accepted = || it.0.quic.server.log.accepted.load(Relaxed);
    let before = accepted();
    it.0.tcp.client.alternatives.rested();
    assert_eq!(it.whole("/long"), 0);
    // On a busy machine TCP can be there first.
    wait("HTTP/3", || {
        let (mut next, monitor) = it.open("/one", true, true);
        let size = next.size().unwrap();
        check_part(&mut next, 0, size, true);
        monitor.stats().http3_bytes == size
    });
    assert!(accepted() > before);
}

/// HTTP-D120: a piece of a segment that is needed beside it, three times. Returns what came over HTTP/3 of each.
/// `first`: what happens before.
fn pieces(path: &str, first: impl Fn(&HeldBack)) -> (HeldBack, Vec<u64>) {
    const SOUND: std::ops::Range<u64> = LONG - 50_000..LONG;
    let it = HeldBack(after_a_part(Mode::Parts));
    first(&it);
    let mut over_quic = vec![];
    for _ in 0..3 {
        let (mut segment, _) = it.open(path, true, true);
        let (mut piece, monitor) = it.open_with(path, |part| part.only(SOUND, Some(LONG)));
        let mut data = vec![0; 50_000];
        let mut n = 0;
        while n < data.len() {
            n += piece.read_at(n as u64, &mut data[n..]).unwrap();
        }
        assert!(data == bytes(SOUND.start, SOUND.end));
        over_quic.push(monitor.stats().http3_bytes);
        check_part(&mut segment, 0, LONG, true);
    }
    (it, over_quic)
}

#[test]
fn a_piece_does_not_wait_for_its_segment() {
    let new = |it: &HeldBack| it.0.tcp.client.mux.clear();
    let only_http3 = |it: &HeldBack| {
        let (host, port) = address(&it.0.tcp);
        it.0.tcp.client.history.spoke_http2(&host, port, false);
        new(it);
    };
    // On a busy machine something else can be there first.
    let check = |path, first: &(dyn Fn(&HeldBack) + Sync), expected| {
        one_of_three(|| {
            let (it, over_quic) = pieces(path, first);
            let then = part(&it.0);
            // Films ask for one thing after the other anyway.
            let right = over_quic == [expected; 3] && (then > 0) == (expected > 0) && !it.rests();
            (right, (path, over_quic, then))
        });
    };
    thread::scope(|all| {
        all.spawn(|| check("/long/turns", &|_| (), 0));
        all.spawn(|| check("/long/turns", &new, 0));
        // Nothing is gained without HTTP/2.
        all.spawn(|| check("/long/turns", &only_http3, 50_000));
        // The segments before were there already.
        let one = |it: &HeldBack| assert!(it.whole("/long/beside") > 0);
        all.spawn(move || check("/long/made", &one, 0));
    });
}

#[test]
fn a_piece_that_comes_beside_its_segment() {
    // The second server needs a while for everything.
    thread::scope(|both| {
        for path in ["/long/beside", "/long/slow"] {
            both.spawn(move || {
                let (it, over_quic) = pieces(path, |_| ());
                assert_eq!(over_quic, [50_000; 3], "{path}");
                assert!(part(&it.0) > 0);
            });
        }
    });
}

/// HTTP-D121
#[test]
fn a_segment_that_trickles_goes_on_over_tcp() {
    one_of_three(|| {
        let it = HeldBack::new();
        fast_enough(&it.0);
        let (mut needed, monitor) = it.open("/long/full", true, true);
        // Nobody reads the next one yet, so soon there is no more room for it.
        let (mut next, _) = it.open("/long/full", true, true);
        let start = Instant::now();
        check_part(&mut needed, 0, LONG, true);
        let took = start.elapsed();
        check_part(&mut next, 0, LONG, true);
        // On a busy machine TCP can be there first, and then nothing has to move.
        let (over_quic, moved) = (monitor.stats().http3_bytes, it.places().len());
        let right = took < Duration::from_secs(2)
            && (1..LONG / 2).contains(&over_quic)
            && moved == 2
            && !it.rests()
            && it.whole("/one") == 0;
        (right, (took, over_quic, moved))
    });
}
