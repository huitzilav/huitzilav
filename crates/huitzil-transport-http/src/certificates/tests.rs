// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::{
    HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, HttpSource, Mode, SharedReader,
    TlsRoots,
};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::thread;

pub(crate) struct Check {
    pub calls: AtomicUsize,
    allow: bool,
    expected: Vec<u8>,
}
impl CertificateCheck for Check {
    fn accept(&self, host: &str, chain: &[&[u8]]) -> bool {
        self.calls.fetch_add(1, Relaxed);
        assert_eq!(host, Ipv4Addr::LOCALHOST.to_string());
        assert_eq!(chain.len(), 1);
        assert!(chain[0] == self.expected);
        self.allow
    }
}
fn authority(label: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, label);
    params
}
// Only the leaf goes on the wire. Omit its issuer when testing incomplete chains.
pub(crate) fn fixture(
    incomplete: bool,
    wrong_name: bool,
    bad_signature: bool,
    allow: bool,
) -> (rustls::ServerConfig, HttpClientConfig, Arc<Check>) {
    let ca_key = KeyPair::generate().unwrap();
    let ca = authority("root").self_signed(&ca_key).unwrap();
    let issuer_key = KeyPair::generate().unwrap();
    let issuer = authority("issuer")
        .signed_by(&issuer_key, &ca, &ca_key)
        .unwrap();
    let name = if wrong_name {
        Ipv6Addr::LOCALHOST.to_string()
    } else {
        Ipv4Addr::LOCALHOST.to_string()
    };
    let leaf_key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec![name]).unwrap();
    let leaf = if incomplete {
        params.signed_by(&leaf_key, &issuer, &issuer_key)
    } else {
        params.signed_by(&leaf_key, &ca, &ca_key)
    }
    .unwrap();
    let signing = if bad_signature {
        KeyPair::generate().unwrap()
    } else {
        leaf_key
    };
    let key = rustls::crypto::ring::sign::any_supported_type(
        &rustls::pki_types::PrivatePkcs8KeyDer::from(signing.serialize_der()).into(),
    )
    .unwrap();
    let cert = CertifiedKey::new(vec![leaf.der().clone()], key);
    let mut server = rustls::ServerConfig::builder_with_provider(crate::http::tls_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(cert)));
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    let check = Arc::new(Check {
        calls: AtomicUsize::new(0),
        allow,
        expected: leaf.der().to_vec(),
    });
    let cfg = HttpClientConfig {
        tls_roots: TlsRoots::Custom(vec![ca.der().to_vec()]),
        certificate_check: Some(check.clone()),
        ..Default::default()
    };
    (server, cfg, check)
}
fn serve(server: rustls::ServerConfig, test: impl FnOnce(HttpConfig)) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let server = Arc::new(server);
    let task = thread::spawn(move || {
        let mut workers = vec![];
        for tcp in listener.incoming().flatten() {
            if done.load(Relaxed) {
                break;
            }
            let server = server.clone();
            workers.push(thread::spawn(move||{
                let tls=rustls::ServerConnection::new(server).unwrap();
                let mut r=BufReader::new(rustls::StreamOwned::new(tls,tcp));
                let mut line=String::new();
                while r.read_line(&mut line).is_ok_and(|n|n>0){
                    if line=="\r\n"{
                        let _=r.get_mut().write_all(b"HTTP/1.1 206 OK\r\nContent-Range: bytes 0-0/1\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx");
                        break
                    }
                    line.clear();
                }
            }));
        }
        for t in workers {
            t.join().unwrap();
        }
    });
    let mut cfg = HttpConfig::new(format!("https://{addr}/"));
    cfg.own_connections = true;
    cfg.retry.max_attempts = 1;
    test(cfg);
    stop.store(true, Relaxed);
    drop(TcpStream::connect(addr));
    task.join().unwrap();
}
#[test]
fn incomplete_chain_and_parallel_dials() {
    for allow in [true, false] {
        let (server, client, check) = fixture(true, false, false, allow);
        serve(server, |mut cfg| {
            let shared = HttpClient::new(&client).unwrap();
            let r = SharedReader::new(&shared, cfg.clone());
            assert_eq!(
                r.open(),
                if allow {
                    Ok(1)
                } else {
                    Err(HttpErrorKind::Tls)
                }
            );
            r.close();
            if allow {
                assert_eq!(check.calls.load(Relaxed), 1)
            } else {
                assert!(check.calls.load(Relaxed) >= 3)
            }
            let before = check.calls.load(Relaxed);
            cfg.tls_roots = client.tls_roots;
            cfg.certificate_check = client.certificate_check;
            assert_eq!(HttpSource::open(cfg, Mode::Auto).is_ok(), allow);
            assert!(check.calls.load(Relaxed) > before);
        });
    }
}
#[test]
fn wrong_name_and_bad_handshake_signature() {
    for wrong_name in [true, false] {
        let (server, client, check) = fixture(!wrong_name, wrong_name, !wrong_name, !wrong_name);
        serve(server, |cfg| {
            let r = SharedReader::new(&HttpClient::new(&client).unwrap(), cfg);
            assert_eq!(r.open(), Err(HttpErrorKind::Tls));
            assert!(check.calls.load(Relaxed) > 0);
        });
    }
}
#[test]
fn trusted_chain_skips_callback() {
    let (server, client, check) = fixture(false, false, false, false);
    assert_eq!(client, client.clone());
    let mut other = client.clone();
    other.certificate_check = Some(Arc::new(Check {
        calls: Default::default(),
        allow: false,
        expected: vec![],
    }));
    assert_ne!(client, other);
    serve(server, |cfg| {
        let r = SharedReader::new(&HttpClient::new(&client).unwrap(), cfg);
        assert_eq!(r.open(), Ok(1));
        assert_eq!(check.calls.load(Relaxed), 0);
    });
}
