// SPDX-License-Identifier: MPL-2.0
//! Segments over HTTP/3. What doesn't depend on the protocol is in `h2::tests::reader::parts`.
use super::*;
use crate::h2::tests::reader::parts::{check_lost, check_part};
use crate::{
    HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, HttpSource, Interrupter, Mode,
    SharedReader, TlsRoots, TransportMonitor,
};

const SMALL: u64 = 16 << 10;

fn bytes(a: u64, b: u64) -> Bytes {
    (a..b).map(|n| (n ^ (n >> 9) ^ (n >> 17)) as u8).collect()
}

/// `/endless` promises 400 MiB, and `/short` more than it has.
async fn answer(request: Request<()>, mut reply: Reply, peer: Rc<Peer>) {
    let (promised, end) = match request.uri().path() {
        "/endless" => (400 << 20, 400 << 20),
        "/short" => (1000, 600),
        _ => (SMALL, SMALL),
    };
    let head = Response::builder()
        .status(200)
        .header("content-length", promised)
        .body(())
        .unwrap();
    let _ = reply.send_response(head).await;
    for at in (0..end).step_by(SMALL as usize) {
        let data = bytes(at, end.min(at + SMALL));
        let n = data.len();
        if reply.send_data(data).await.is_err() {
            return;
        }
        if end > SMALL {
            peer.log.written.fetch_add(n, Relaxed);
        }
    }
    let _ = reply.finish().await;
}

fn server() -> (Server, HttpClient) {
    let server = Server::new(|request, reply, peer| Box::pin(answer(request, reply, peer)));
    let client = HttpClient::new(&HttpClientConfig {
        tls_roots: TlsRoots::Custom(vec![server.root.clone()]),
        ..Default::default()
    })
    .unwrap();
    client.restore_http3_servers(vec![crate::Http3Server {
        host: server.addr.ip().to_string(),
        port: server.addr.port(),
        http3_port: server.addr.port(),
        until: std::time::SystemTime::now() + Duration::from_secs(3600),
        persist: true,
        handshake: Duration::from_millis(5),
        // Otherwise TCP would go first (HTTP-D119).
        tcp_speed: Some(1),
        slower_films: 0,
        rests_until: None,
    }]);
    (server, client)
}
fn part(server: &Server, client: &HttpClient, path: &str) -> (HttpSource, TransportMonitor) {
    let url = format!("https://{}{path}", server.addr);
    let mut cfg = HttpConfig::new(url.clone());
    (cfg.http2, cfg.http3, cfg.own_connections) = (true, true, true);
    cfg.stream_buffer = 1 << 20;
    let reader = SharedReader::new(client, cfg);
    let part = reader
        .part(&url, Mode::Progressive, false, Interrupter::new())
        .unwrap();
    let monitor = part.monitor();
    (part.open().unwrap(), monitor)
}

/// HTTP-D108.
#[test]
fn an_answer_that_nobody_reads_stays_within_its_buffer() {
    let (server, client) = server();
    let limit = 1 << 20;
    let (mut endless, monitor) = part(&server, &client, "/endless");
    for round in 0..3 {
        let small = &mut part(&server, &client, "/one").0;
        check_part(small, 0, SMALL, true);
        thread::sleep(Duration::from_millis(200));
        let (read, buffered) = (round * (3 << 20), monitor.stats().buffered_bytes);
        let sent = server.log.written.load(Relaxed) as u64;
        // What is taken from QUIC together counts once more, and what the server is about to send.
        assert!(sent <= read + limit + (160 << 10), "{round}: {sent}");
        assert!((1..=limit).contains(&buffered), "{round}: {buffered}");
        check_part(&mut endless, read, 3 << 20, false);
    }
    assert!(monitor.stats().http3_bytes >= 9 << 20);
    drop(endless);
    assert_eq!(monitor.stats().buffered_bytes, 0);
    assert_eq!(server.log.accepted.load(Relaxed), 1);
}

/// HTTP-D111.
#[test]
fn an_answer_that_ends_early_is_an_error() {
    let (server, client) = server();
    let (mut source, monitor) = part(&server, &client, "/short");
    let why = HttpErrorKind::StreamLost { at: 600 };
    check_lost(&mut source, &monitor, why);
}
