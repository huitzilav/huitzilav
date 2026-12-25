// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::thread;

fn fragmented(pause: bool) -> (Input, thread::JoinHandle<()>, mpsc::Sender<()>) {
    let (server, cert) = crate::tls_record::certificate();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let cfg = HttpConfig::new(format!("https://{}/", listener.local_addr().unwrap()));
    let file = File {
        target: Target::new(cfg.url.parse().unwrap()).unwrap(),
        client: HttpClient::new(&crate::HttpClientConfig {
            tls_roots: crate::TlsRoots::Custom(vec![cert]),
            ..Default::default()
        })
        .unwrap(),
        cancel: Arc::new(CancelInner::new()),
        stats: Default::default(),
        cfg,
    };
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_nodelay(true).unwrap();
        let mut tls = rustls::ServerConnection::new(Arc::new(server)).unwrap();
        while tls.is_handshaking() {
            tls.complete_io(&mut peer).unwrap();
        }
        assert_eq!(tls.alpn_protocol(), Some(b"http/1.1".as_slice()));
        tls.writer().write_all(&[9; 257]).unwrap();
        let mut encrypted = vec![];
        while tls.wants_write() {
            tls.write_tls(&mut encrypted).unwrap();
        }
        peer.write_all(&encrypted[..8]).unwrap();
        if pause {
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
            return;
        }
        for chunk in encrypted[8..].chunks(23) {
            thread::sleep(Duration::from_millis(32));
            peer.write_all(chunk).unwrap();
        }
    });
    (Input::new(file.fresh().ok().unwrap()), worker, tx)
}

#[test]
fn fragmented_tls_record() {
    let (mut input, t, _tx) = fragmented(false);
    let mut bytes = [0; 257];
    input.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, [9; 257]);
    t.join().unwrap();
}
#[test]
fn deadline_inside_record() {
    let (mut input, t, tx) = fragmented(true);
    input.deadline = Some(Instant::now() + Duration::from_millis(100));
    let error = input.read(&mut [0; 1]).unwrap_err();
    tx.send(()).unwrap();
    t.join().unwrap();
    assert!(matches!(
        error.kind(),
        ErrorKind::TimedOut | ErrorKind::WouldBlock
    ));
}
