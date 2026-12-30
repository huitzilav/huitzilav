// SPDX-License-Identifier: MPL-2.0
//! Multiplexed HTTP/2 and HTTP/3 transport for `HttpPart` (HLS playlists and segments).
use super::HttpPart;
use crate::h2::{Sink, StreamError};
use crate::http::{CancelInner, InterruptInner, StatsInner};
use crate::own::Session;
use crate::redirect::{self, MAX_REDIRECTS};
use crate::{Backend, HttpClient, HttpErrorKind, HttpSource, Mode};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use huitzil_core::IoError;
use std::collections::VecDeque;
use std::io;
use std::net::ToSocketAddrs;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use ureq::http::Uri;

const MAX_ORIGINS: usize = 8;

/// Shared pool of live multiplexed HTTP/2 and HTTP/3 sessions for `HttpPart` requests.
#[derive(Default)]
pub(crate) struct MuxPool {
    entries: Mutex<Vec<((String, u16), Session)>>,
}

impl MuxPool {
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn get(&self, host: &str, port: u16, want_h3: bool) -> Option<Session> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(_, s)| s.usable());
        let pos = entries
            .iter()
            .position(|((h, p), _)| h.eq_ignore_ascii_case(host) && *p == port)?;
        let session = entries[pos].1.clone();
        if want_h3 && !session.quic() {
            return None;
        }
        Some(session)
    }

    fn put(&self, host: String, port: u16, session: Session) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|((h, p), s)| s.usable() && !(h.eq_ignore_ascii_case(&host) && *p == port));
        if entries.len() >= MAX_ORIGINS {
            entries.remove(0);
        }
        entries.push(((host, port), session));
    }
}

struct StreamState {
    head: Option<(StatusCode, HeaderMap)>,
    chunks: VecDeque<Bytes>,
    done: Option<Result<(), StreamError>>,
}

struct MuxSink {
    shared: Arc<(Mutex<StreamState>, Condvar)>,
}

impl Sink for MuxSink {
    fn head(&mut self, status: StatusCode, headers: HeaderMap, _: Duration) -> bool {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.head = Some((status, headers));
        cv.notify_all();
        status == StatusCode::OK
    }
    fn data(&mut self, data: Bytes) -> bool {
        if data.is_empty() {
            return true;
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.chunks.push_back(data);
        cv.notify_all();
        true
    }
    fn end(&mut self, result: Result<(), StreamError>) {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.done = Some(result);
        cv.notify_all();
    }
}

pub(crate) struct MuxReader {
    session: Session,
    stream_id: usize,
    shared: Arc<(Mutex<StreamState>, Condvar)>,
    pos: u64,
    current: Bytes,
    finished: bool,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    interrupter: Arc<InterruptInner>,
    read_timeout: Duration,
}

impl Drop for MuxReader {
    fn drop(&mut self) {
        if !self.finished {
            self.session.cancel(self.stream_id);
        }
    }
}

impl MuxReader {
    pub fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, IoError> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.cancel.is_cancelled() {
            return Err(IoError::Aborted);
        }
        if self.interrupter.is_interrupted() {
            return Err(IoError::Interrupted);
        }
        if offset != self.pos {
            return Err(IoError::Other(format!(
                "non-sequential read at {offset} (expected {})",
                self.pos
            )));
        }
        if self.current.is_empty() {
            let deadline = Instant::now() + self.read_timeout;
            let (lock, cv) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(chunk) = st.chunks.pop_front() {
                    let n = chunk.len() as u64;
                    self.stats.bytes_received.fetch_add(n, Relaxed);
                    #[cfg(feature = "http3")]
                    if self.session.quic() {
                        self.stats.http3_bytes.fetch_add(n, Relaxed);
                    }
                    self.current = chunk;
                    break;
                }
                if let Some(res) = st.done {
                    self.finished = true;
                    return match res {
                        Ok(()) => Ok(0),
                        Err(_) => Err(IoError::Other("multiplexed stream lost".into())),
                    };
                }
                if self.cancel.is_cancelled() {
                    return Err(IoError::Aborted);
                }
                if self.interrupter.is_interrupted() {
                    return Err(IoError::Interrupted);
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(IoError::Other("multiplexed read timed out".into()));
                };
                let wait = rem.min(Duration::from_millis(25));
                st = cv
                    .wait_timeout(st, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        let n = out.len().min(self.current.len());
        out[..n].copy_from_slice(&self.current[..n]);
        let _ = self.current.split_to(n);
        self.pos += n as u64;
        Ok(n)
    }
}

fn dial_session(
    client: &HttpClient,
    host: &str,
    port: u16,
    allow_h3: bool,
    until: Instant,
    stats: &Arc<StatsInner>,
) -> io::Result<Option<Session>> {
    #[cfg(feature = "http3")]
    let h3_offer = if allow_h3 {
        client
            .alternatives
            .find(host, port, std::time::SystemTime::now(), Instant::now())
            .filter(|o| o.handshake.is_some())
    } else {
        None
    };
    #[cfg(not(feature = "http3"))]
    let _ = (allow_h3, stats);

    #[cfg(feature = "http3")]
    let want_h3 = h3_offer.is_some();
    #[cfg(not(feature = "http3"))]
    let want_h3 = false;

    if let Some(session) = client.mux.get(host, port, want_h3) {
        return Ok(Some(session));
    }

    #[cfg(feature = "http3")]
    if let Some(offer) = h3_offer
        && let Ok(session) = dial_h3(client, host, port, offer.port, until, stats)
    {
        client.mux.put(host.to_owned(), port, session.clone());
        return Ok(Some(session));
    }

    // Dial TCP + TLS with ALPN h2, http/1.1.
    let addresses: Vec<_> = (host, port).to_socket_addrs()?.collect();
    let (tcp, rtt) = client
        .network
        .dialer
        .connect(host, port, &addresses, until)?;
    tcp.set_nodelay(true)?;
    let cfg = crate::own::h2_config(&client.network)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    let server_name = host
        .to_owned()
        .try_into()
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut tls = rustls::ClientConnection::new(cfg, server_name)
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut transport = crate::tls_record::Handshake::with_deadline(&tcp, until);
    while tls.is_handshaking() {
        tls.complete_io(&mut transport)?;
    }
    if tls.alpn_protocol() != Some(b"h2") {
        return Ok(None);
    }
    let session = Session::H2(crate::h2::Session::start(tcp, tls, rtt)?);
    client.mux.put(host.to_owned(), port, session.clone());
    Ok(Some(session))
}

#[cfg(feature = "http3")]
fn dial_h3(
    client: &HttpClient,
    host: &str,
    port: u16,
    h3_port: u16,
    until: Instant,
    stats: &Arc<StatsInner>,
) -> io::Result<Session> {
    let addresses: Vec<_> = (host, h3_port).to_socket_addrs()?.collect();
    let tls = crate::own::quic_config(&client.network)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    let name = host.to_owned();
    let st = stats.clone();
    let res = client
        .network
        .dialer
        .open(host, h3_port, &addresses, until, move |addr, left| {
            crate::h3::connect(addr, &name, tls.clone(), Instant::now() + left, st.clone())
        });
    match res {
        Ok((handshaken, took)) => {
            client
                .alternatives
                .connected(host, port, h3_port, took, Instant::now());
            let s = crate::h3::Session::start(handshaken)?;
            Ok(Session::H3(s))
        }
        Err(e) => {
            client
                .alternatives
                .failed(host, port, Some(h3_port), Instant::now());
            Err(e)
        }
    }
}

#[cfg(feature = "http3")]
fn learn_alt_svc(
    client: &HttpClient,
    host: &str,
    port: u16,
    headers: &HeaderMap,
    stats: &Arc<StatsInner>,
) {
    let values = headers.get_all("alt-svc").iter().map(|v| v.as_bytes());
    let age = headers
        .get("age")
        .and_then(|v| v.to_str().ok()?.trim().parse().ok())
        .unwrap_or(0);
    let now_sys = std::time::SystemTime::now();
    let now = Instant::now();
    client.alternatives.learn(host, port, values, age, now_sys);
    if let Some(h3_port) = client.alternatives.unproven(host, port, now_sys, now) {
        let client = client.clone();
        let host = host.to_owned();
        let stats = stats.clone();
        let _ = std::thread::Builder::new()
            .name("hz-h3-probe".into())
            .spawn(move || {
                let until = Instant::now() + crate::alternatives::PATIENCE;
                if let Ok(session) = dial_h3(&client, &host, port, h3_port, until, &stats) {
                    client.mux.put(host, port, session);
                }
            });
    }
}

/// Try opening an `HttpPart` over a shared multiplexed HTTP/2 or HTTP/3 session.
/// Returns `Ok(None)` when the request should fall back to the HTTP/1.1 `ureq` path.
pub(super) fn try_open(part: &HttpPart) -> Result<Option<HttpSource>, IoError> {
    if part.mode != Mode::Progressive || !part.cfg.http2 || part.cfg.proxy.is_some() {
        return Ok(None);
    }
    let interrupter = part
        .cfg
        .interrupter
        .as_ref()
        .map(|i| i.inner.clone())
        .unwrap_or_else(|| Arc::new(InterruptInner::new()));
    let mut current_uri: Uri = match part.cfg.url.parse() {
        Ok(u) => u,
        Err(_) => return Ok(None),
    };
    let origin_uri = part
        .cancel
        .part
        .as_ref()
        .map(|p| p.uri.clone())
        .unwrap_or_else(|| current_uri.clone());
    let mut trusted = redirect::allow_hop(&origin_uri, &origin_uri, &current_uri, true);
    if let Some(p) = &part.cancel.part {
        if !trusted {
            p.trusted.store(false, Release);
        }
        trusted &= p.trusted.load(Acquire);
    }
    let auth = if part.cancel.shared {
        part.cancel.request_login().snapshot().1
    } else {
        part.cfg
            .auth
            .as_ref()
            .map(|a| a.headers())
            .unwrap_or_default()
    };
    let connect_timeout = Duration::from_millis(u64::from(part.cfg.connect_timeout_ms).max(1));
    let read_timeout = Duration::from_millis(u64::from(part.cfg.read_timeout_ms).max(1));

    for _ in 0..=MAX_REDIRECTS {
        if part.cancel.is_cancelled() {
            return Err(IoError::Aborted);
        }
        if interrupter.is_interrupted() {
            return Err(IoError::Interrupted);
        }
        if current_uri.scheme_str() != Some("https") {
            return Ok(None);
        }
        let Some(host) = current_uri.host() else {
            return Ok(None);
        };
        let port = current_uri.port_u16().unwrap_or(443);
        let until = Instant::now() + connect_timeout;
        let session =
            match dial_session(&part.client, host, port, part.cfg.http3, until, &part.stats) {
                Ok(Some(s)) => s,
                Ok(None) | Err(_) => return Ok(None),
            };
        let mut req = Request::builder()
            .method("GET")
            .uri(current_uri.to_string());
        for (k, v) in part.cfg.headers.iter().chain(&auth) {
            if (trusted || k.eq_ignore_ascii_case("user-agent"))
                && let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                )
            {
                req = req.header(name, val);
            }
        }
        let Ok(req) = req.body(()) else {
            return Ok(None);
        };
        let shared = Arc::new((
            Mutex::new(StreamState {
                head: None,
                chunks: VecDeque::new(),
                done: None,
            }),
            Condvar::new(),
        ));
        let sink = Box::new(MuxSink {
            shared: shared.clone(),
        });
        part.stats.requests.fetch_add(1, Relaxed);
        let Ok(stream_id) = session.request(req, None, sink) else {
            return Ok(None);
        };
        let deadline = Instant::now() + read_timeout;
        let (status, headers) = {
            let (lock, cv) = &*shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(h) = st.head.take() {
                    break h;
                }
                if st.done.is_some() {
                    return Ok(None);
                }
                if part.cancel.is_cancelled() {
                    session.cancel(stream_id);
                    return Err(IoError::Aborted);
                }
                if interrupter.is_interrupted() {
                    session.cancel(stream_id);
                    return Err(IoError::Interrupted);
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    session.cancel(stream_id);
                    return Ok(None);
                };
                let wait = rem.min(Duration::from_millis(25));
                st = cv
                    .wait_timeout(st, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        #[cfg(feature = "http3")]
        if part.cfg.http3 && !session.quic() {
            learn_alt_svc(&part.client, host, port, &headers, &part.stats);
        }
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            session.cancel(stream_id);
            let Some(loc) = headers.get("location").and_then(|v| v.to_str().ok()) else {
                return Ok(None);
            };
            let Some(next) = redirect::resolve(&current_uri, loc) else {
                return Ok(None);
            };
            if !redirect::allow_hop(&origin_uri, &current_uri, &next, true) {
                trusted = false;
                if let Some(p) = &part.cancel.part {
                    p.trusted.store(false, Release);
                }
            }
            current_uri = next;
            continue;
        }
        if status != StatusCode::OK {
            session.cancel(stream_id);
            part.stats.set_error(HttpErrorKind::Status(status.as_u16()));
            return Ok(None);
        }
        let size = headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let reader = MuxReader {
            session,
            stream_id,
            shared,
            pos: 0,
            current: Bytes::new(),
            finished: false,
            stats: part.stats.clone(),
            cancel: part.cancel.clone(),
            interrupter: interrupter.clone(),
            read_timeout,
        };
        return Ok(Some(HttpSource {
            final_url: current_uri.to_string(),
            size,
            seekable: false,
            backend: Backend::Multiplexed(reader),
            stats: part.stats.clone(),
            cancel: part.cancel.clone(),
            interrupter,
        }));
    }
    Ok(None)
}
