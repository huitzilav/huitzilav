// SPDX-License-Identifier: MPL-2.0
#![cfg(feature = "http")]
#[path = "http/server.rs"]
mod server;
use huitzil::ffi::*;
use server::{MKV, Server, range};
use std::{
    ffi::{CStr, CString, c_void},
    ptr::{self, null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
const TIMEOUT: Duration = Duration::from_secs(15);
type Ptr = *mut c_void;

fn start(url: &str, cfg: ClientConfig, mut r: HttpRequest) -> (*mut Client, *mut Http) {
    let cfg = ClientConfig {
        struct_size: size_of::<ClientConfig>() as _,
        ..cfg
    };
    let url = CString::new(url).unwrap();
    r.url = url.as_ptr();
    r.struct_size = size_of::<HttpRequest>() as _;
    let (mut c, mut h) = (null_mut(), null_mut());
    // SAFETY: Descriptors live through start. Tests keep callback data until destroy.
    unsafe {
        assert_eq!(huitzil_client_open(&cfg, &mut c), 0);
        assert_eq!(huitzil_http_start(c, &r, &mut h), 0);
    }
    (c, h)
}

fn download(url: &str, r: HttpRequest) -> *mut Http {
    let (c, h) = start(url, ClientConfig::default(), r);
    // SAFETY: No more calls on this client. The download keeps its own copy.
    unsafe { assert_eq!(huitzil_client_destroy(c), 0) }
    h
}
fn info(h: *mut Http) -> HttpInfo {
    let mut i = HttpInfo {
        struct_size: size_of::<HttpInfo>() as _,
        ..Default::default()
    };
    // SAFETY: Tests keep h alive and supply a writable descriptor.
    unsafe { assert_eq!(huitzil_http_get_info(h, &mut i), 0) }
    i
}
fn film(h: *mut Http) -> *mut Handle {
    let mut f = null_mut();
    // SAFETY: h is live and f receives a new handle.
    unsafe { assert_eq!(huitzil_open_http(h, null(), null(), &mut f), 0) }
    f
}
fn packet() -> Packet {
    Packet {
        struct_size: size_of::<Packet>() as _,
        ..Default::default()
    }
}

#[path = "http/playback.rs"]
mod playback;
#[cfg(feature = "hls")]
#[path = "http/playlist.rs"]
mod playlist;

fn failure(url: &str, error: u32, status: u32) {
    let h = download(
        url,
        HttpRequest {
            open_retry_ms: 100,
            ..Default::default()
        },
    );
    // SAFETY: All calls share a live handle until the final destroy.
    unsafe {
        assert_eq!(huitzil_http_wait(h, 15_000), HUITZIL_E_IO);
        let i = info(h);
        assert_eq!(
            (i.state, i.error, i.http_status, i.size),
            (HUITZIL_HTTP_FAILED, error, status, u64::MAX)
        );
        assert_eq!(
            huitzil_open_http(h, null(), null(), &mut null_mut()),
            HUITZIL_E_IO
        );
        assert_eq!(
            huitzil_http_read_at(h.cast(), 0, &mut 0, 1),
            i64::from(HUITZIL_E_IO)
        );
        assert_eq!(huitzil_http_destroy(h), 0);
    }
}

#[test]
fn opening_errors() {
    for (code, error, status) in [
        (404, HUITZIL_HTTP_STATUS, 404),
        (401, HUITZIL_HTTP_STATUS, 401),
        (200, HUITZIL_HTTP_NO_LENGTH, 0),
    ] {
        let server = Server::new(None, move |_, out| {
            write!(out, "HTTP/1.1 {code} Answer\r\nConnection: close\r\n\r\n")
        });
        failure(&server.url, error, status);
    }
    let server = Server::new(None, |_, _| Ok(()));
    let url = server.url.clone();
    drop(server);
    failure(&url, HUITZIL_HTTP_UNREACHABLE, 0);
}

#[test]
fn forward_only_and_playlist() {
    let server = Server::new(None, |_, out| range("", MKV, out));
    let h = download(&server.url, HttpRequest::default());
    let f = film(h);
    // SAFETY: Descriptors are initialized and each handle is destroyed once.
    unsafe {
        let mut desc = Format {
            struct_size: size_of::<Format>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_format_info(f, &mut desc), 0);
        assert_eq!(desc.seekable, 0);
        assert_eq!(huitzil_destroy(f), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
        let server = Server::new(None, |r, out| {
            range(
                r,
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n",
                out,
            )
        });
        let h = download(
            &server.url,
            HttpRequest {
                format: HUITZIL_FORMAT_MKV,
                ..Default::default()
            },
        );
        assert_eq!(
            huitzil_open_http(h, null(), null(), &mut null_mut()),
            HUITZIL_E_UNSUPPORTED
        );
        assert_eq!(huitzil_http_destroy(h), 0);
    }
}

fn header() -> Header {
    Header {
        name: c"X-Session".as_ptr(),
        value: c"renewed".as_ptr(),
    }
}
extern "C" fn login(p: Ptr, h: *mut Http) {
    // SAFETY: The download is live during login. A non-null context is a
    // sender kept by the caller until all callbacks have returned.
    unsafe {
        if p.is_null() {
            huitzil_http_set_headers(h, &header(), 1);
        } else {
            let _ = (*p.cast::<mpsc::Sender<()>>()).send(());
        }
    }
}

#[test]
fn renew_headers() {
    let s = Server::new(None, |r, out| {
        if r.contains("x-session: renewed") {
            range(r, MKV, out)
        } else {
            out.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
        }
    });
    for deferred in [false, true] {
        let (tx, rx) = mpsc::channel::<()>();
        let opaque = if deferred {
            ptr::from_ref(&tx).cast_mut().cast()
        } else {
            null_mut()
        };
        let h = download(
            &s.url,
            HttpRequest {
                login: Some(login),
                opaque,
                ..Default::default()
            },
        );
        // SAFETY: The sender and download live through the last callback.
        unsafe {
            if deferred {
                rx.recv_timeout(TIMEOUT).unwrap();
                assert_eq!(huitzil_http_set_headers(h, &header(), 1), 0);
            }
            assert_eq!(huitzil_http_wait(h, 15_000), 0);
            assert_eq!(huitzil_http_destroy(h), 0);
        }
    }
}

#[test]
fn redirect_drops_headers() {
    let target = Server::new(None, |r, out| {
        assert!(!r.contains("x-session"));
        range(r, MKV, out)
    });
    let url = target.url.clone();
    let s = Server::new(None, move |r, out| {
        assert!(r.contains("x-session: renewed"));
        write!(
            out,
            "HTTP/1.1 302 Found\r\nLocation: {url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    });
    let h = download(
        &s.url,
        HttpRequest {
            headers: &header(),
            header_count: 1,
            ..Default::default()
        },
    );
    // SAFETY: The header is copied by start. h is live until destroy.
    unsafe {
        assert_eq!(huitzil_http_wait(h, 15_000), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
    }
}

struct Block {
    started: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}
impl Block {
    fn new() -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (started, rx) = mpsc::channel();
        let (tx, resume) = mpsc::channel();
        (
            Self {
                started,
                resume: Mutex::new(resume),
            },
            rx,
            tx,
        )
    }
    fn wait(&self) {
        let _ = self.started.send(());
        let _ = self.resume.lock().unwrap().recv_timeout(TIMEOUT);
    }
}

extern "C" fn blocking_login(p: Ptr, _: *mut Http) {
    // SAFETY: The test keeps the block alive until destroy returns.
    unsafe { &*p.cast::<Block>() }.wait();
}
#[test]
fn destroy_waits_for_login() {
    let s = Server::new(None, |_, out| {
        out.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
    });
    let (block, started, resume) = Block::new();
    let h = download(
        &s.url,
        HttpRequest {
            login: Some(blocking_login),
            opaque: ptr::from_ref(&block).cast_mut().cast(),
            ..Default::default()
        },
    );
    started.recv_timeout(TIMEOUT).unwrap();
    // SAFETY: Close may race the callback. Only the new owner calls destroy.
    unsafe {
        assert_eq!(huitzil_http_close(h), 0);
        let handle = h as usize;
        let (tx, rx) = mpsc::channel();
        let job = thread::spawn(move || {
            tx.send(()).unwrap();
            let result = huitzil_http_destroy(handle as *mut Http);
            tx.send(()).unwrap();
            result
        });
        rx.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        drop(resume);
        assert_eq!(job.join().unwrap(), 0);
        assert!(started.try_recv().is_err());
    }
}

fn elapsed(label: &str, start: Instant) {
    let duration = start.elapsed();
    eprintln!("{label} took {duration:?}");
    assert!(duration < Duration::from_secs(1));
}
#[test]
fn cancel_open() {
    for destroy in [false, true] {
        let (block, started, resume) = Block::new();
        let server = Server::new(None, move |_, _| {
            block.wait();
            Ok(())
        });
        let h = download(&server.url, HttpRequest::default());
        started.recv_timeout(TIMEOUT).unwrap();
        // SAFETY: Close may race wait. Destroy has exclusive access in both cases.
        unsafe {
            assert_eq!(huitzil_http_wait(h, 0), HUITZIL_E_NOT_READY);
            let i = info(h);
            assert_eq!((i.state, i.size), (HUITZIL_HTTP_CONNECTING, u64::MAX));
            if destroy {
                let now = Instant::now();
                assert_eq!(huitzil_http_destroy(h), 0);
                elapsed("destroy", now);
            } else {
                let p = h as usize;
                let (tx, rx) = mpsc::channel();
                let job = thread::spawn(move || {
                    tx.send(()).unwrap();
                    huitzil_http_wait(p as *mut Http, 15_000)
                });
                rx.recv_timeout(TIMEOUT).unwrap();
                let now = Instant::now();
                assert_eq!(huitzil_http_close(h), 0);
                assert_eq!(job.join().unwrap(), HUITZIL_E_ABORTED);
                elapsed("close", now);
                assert_eq!(huitzil_http_close(h), 0);
                assert_eq!(info(h).state, HUITZIL_HTTP_CLOSED);
                assert_eq!(
                    huitzil_open_http(h, null(), null(), &mut null_mut()),
                    HUITZIL_E_ABORTED
                );
                assert_eq!(huitzil_http_destroy(h), 0);
            }
        }
        drop(resume);
    }
}

fn wave() -> Vec<u8> {
    let mut data = include_bytes!("../../../test-media/open/pcm.wav").to_vec();
    let i = data.windows(4).position(|w| w == b"data").unwrap() + 4;
    let size = 32_u32 << 20;
    data[4..8].copy_from_slice(&(size - 8).to_le_bytes());
    data[i..i + 4].copy_from_slice(&(size - i as u32 - 4).to_le_bytes());
    data.resize(size as usize, 0);
    data
}

#[test]
fn interrupt_read() {
    let data = wave();
    let (block, started, resume) = Block::new();
    let server = Server::new(None, move |r, out| {
        if let Some(start) = r.lines().find_map(|l| {
            l.strip_prefix("range: bytes=")?
                .split_once('-')?
                .0
                .parse::<usize>()
                .ok()
        }) && (4 << 20..28 << 20).contains(&start)
        {
            block.wait()
        }
        range(r, &data, out)
    });
    let h = download(
        &server.url,
        HttpRequest {
            buffer_bytes: 1 << 20,
            ..Default::default()
        },
    );
    let f = film(h);
    // SAFETY: The owner transfers the film to a reader until join. Only
    // interrupt runs concurrently, and the download stays alive throughout.
    unsafe {
        let mut t = Track {
            struct_size: size_of::<Track>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_track_info(f, 0, &mut t), 0);
        let us = (16_i64 << 20) * 1_000_000 / (i64::from(t.tb_den) * i64::from(t.channels) * 2);
        let handle = f as usize;
        let job = thread::spawn(move || {
            let f = handle as *mut Handle;
            assert_eq!(huitzil_seek(f, us, 0, &mut 0), 0);
            huitzil_read_packet(f, &mut packet())
        });
        started.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(info(h).state, HUITZIL_HTTP_READY);
        let now = Instant::now();
        assert_eq!(huitzil_interrupt(f), 0);
        assert_eq!(job.join().unwrap(), HUITZIL_E_ABORTED);
        elapsed("interrupt", now);
        assert_eq!(info(h).error, HUITZIL_HTTP_NO_ERROR);
        drop(resume);
        assert_eq!(huitzil_clear_interrupt(f), 0);
        let mut p = packet();
        assert_eq!(huitzil_read_packet(f, &mut p), 0);
        assert_eq!(huitzil_packet_free(f, &mut p), 0);
        assert_eq!(huitzil_destroy(f), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
    }
}

/// CAPI-D54: a skip back by 8 MiB loads the film again only if less than that was to be kept.
#[test]
fn what_was_read_stays_as_long_as_the_host_wants() {
    for (history_bytes, again) in [(0, false), (u64::MAX, false), (2 << 20, true)] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (data, log) = (wave(), asked.clone());
        let server = Server::new(None, move |r, out| {
            let from = r.lines().find_map(|l| {
                let (from, _) = l.strip_prefix("range: bytes=")?.split_once('-')?;
                from.parse::<usize>().ok()
            });
            log.lock().unwrap().extend(from);
            range(r, &data, out)
        });
        let h = download(
            &server.url,
            HttpRequest {
                buffer_bytes: 1 << 20,
                history_bytes,
                ..Default::default()
            },
        );
        let f = film(h);
        // SAFETY: One thread owns the film and the download, and frees each packet.
        unsafe {
            let mut t = Track {
                struct_size: size_of::<Track>() as _,
                ..Default::default()
            };
            assert_eq!(huitzil_track_info(f, 0, &mut t), 0);
            let (mut p, mut read) = (packet(), 0);
            while read < 14 << 20 {
                assert_eq!(huitzil_read_packet(f, &mut p), 0);
                read += p.size;
                assert_eq!(huitzil_packet_free(f, &mut p), 0);
            }
            asked.lock().unwrap().clear();
            let us = (6_i64 << 20) * 1_000_000 / (i64::from(t.tb_den) * i64::from(t.channels) * 2);
            assert_eq!(huitzil_seek(f, us, 0, &mut 0), 0);
            assert_eq!(huitzil_read_packet(f, &mut p), 0);
            assert_eq!(huitzil_packet_free(f, &mut p), 0);
            let near = |at: &usize| (5 << 20..8 << 20).contains(at);
            let asked = asked.lock().unwrap();
            assert_eq!(asked.iter().any(near), again, "{history_bytes}: {asked:?}");
            assert_eq!(huitzil_destroy(f), 0);
            assert_eq!(huitzil_http_destroy(h), 0);
        }
    }
}

struct Trust {
    called: AtomicBool,
    der: Vec<u8>,
    accept: bool,
}
extern "C" fn certificate(
    p: Ptr,
    host: *const std::ffi::c_char,
    chain: *const Bytes,
    count: u64,
) -> i32 {
    // SAFETY: The test keeps Trust until client destroy. The library lends
    // the host string and the certificate slices until this call returns.
    unsafe {
        let trust = &*p.cast::<Trust>();
        if count != 1
            || CStr::from_ptr(host).to_bytes()
                != std::net::Ipv4Addr::LOCALHOST.to_string().as_bytes()
            || std::slice::from_raw_parts((*chain).data, (*chain).size as usize) != trust.der
        {
            return 0;
        }
        trust.called.store(true, Ordering::Release);
        trust.accept as i32
    }
}

#[test]
fn certificates() {
    let cert = rcgen::generate_simple_self_signed(vec![std::net::Ipv4Addr::LOCALHOST.to_string()])
        .unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    // Use the same TLS provider as the reader.
    #[allow(deprecated)]
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![der.clone()], key.into())
    .unwrap();
    let s = Server::new(Some(Arc::new(tls)), |r, out| range(r, MKV, out));
    failure(&s.url, HUITZIL_HTTP_TLS, 0);
    let root = Bytes {
        data: der.as_ptr(),
        size: der.len() as _,
    };
    for (roots, accept) in [(true, false), (false, true), (false, false)] {
        let trust = Trust {
            called: AtomicBool::new(false),
            der: der.to_vec(),
            accept,
        };
        let cfg = ClientConfig {
            roots: if roots { &root } else { null() },
            root_count: roots as u64,
            opaque: ptr::from_ref(&trust).cast_mut().cast(),
            accept_certificate: Some(certificate),
            ..Default::default()
        };
        let (c, h) = start(&s.url, cfg, HttpRequest::default());
        // SAFETY: The trust decision and root bytes outlive the client.
        unsafe {
            let ok = roots || accept;
            assert_eq!(
                huitzil_http_wait(h, 15_000),
                if ok { 0 } else { HUITZIL_E_IO }
            );
            assert_eq!(info(h).error, if ok { 0 } else { HUITZIL_HTTP_TLS });
            assert_eq!(huitzil_client_destroy(c), 0);
            assert_eq!(trust.called.load(Ordering::Acquire), !roots);
            assert_eq!(huitzil_http_destroy(h), 0);
        }
    }
}

#[test]
fn no_login_after_destroy() {
    let refuse = Arc::new(AtomicBool::new(false));
    let denied = refuse.clone();
    let data = wave();
    let server = Server::new(None, move |r, out| {
        if denied.load(Ordering::Acquire) {
            out.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
        } else {
            range(r, &data, out)
        }
    });
    let (tx, rx) = mpsc::channel::<()>();
    let h = download(
        &server.url,
        HttpRequest {
            buffer_bytes: 1 << 20,
            login: Some(login),
            opaque: ptr::from_ref(&tx).cast_mut().cast(),
            login_timeout_ms: 20,
            ..Default::default()
        },
    );
    let f = film(h);
    // SAFETY: The film owns a view after destroy. Keep the sender to check
    // that later requests never reach the callback.
    unsafe {
        assert_eq!(huitzil_http_destroy(h), 0);
        refuse.store(true, Ordering::Release);
        assert_eq!(huitzil_seek(f, 80_000_000, 0, &mut 0), 0);
        assert_eq!(huitzil_read_packet(f, &mut packet()), HUITZIL_E_IO);
        assert_eq!(huitzil_destroy(f), 0);
        assert!(rx.try_recv().is_err());
    }
}
