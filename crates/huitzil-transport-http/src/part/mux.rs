// SPDX-License-Identifier: MPL-2.0
//! Multiplexed HTTP/2 and HTTP/3 transport for `HttpPart` (HLS playlists and segments).
use super::HttpPart;
use crate::http::{InterruptInner, StatsInner};
use crate::own::Session;
use crate::redirect::{self, MAX_REDIRECTS};
use crate::{Backend, HttpClient, HttpErrorKind, HttpSource, Mode};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use huitzil_core::IoError;
use std::io;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::atomic::Ordering::{Acquire, Release};
use std::time::{Duration, Instant};
use ureq::http::Uri;

mod pool;
mod stream;
pub(crate) use pool::MuxPool;
use pool::{PartSession, stream_window};
pub(crate) use stream::MuxReader;
use stream::Stream;

fn dial_session(
    client: &HttpClient,
    host: &str,
    port: u16,
    allow_h3: bool,
    stream_window: u32,
    until: Instant,
    stats: &Arc<StatsInner>,
) -> io::Result<Option<Arc<PartSession>>> {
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

    if let Some(session) = client.mux.get(host, port, stream_window, want_h3) {
        return Ok(Some(session));
    }

    #[cfg(feature = "http3")]
    if let Some(offer) = h3_offer
        && let Ok(session) = dial_h3(client, host, port, offer.port, stream_window, until, stats)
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
    let session = Session::H2(crate::h2::Session::start(tcp, tls, rtt, stream_window)?);
    let session = Arc::new(PartSession::new(session, stream_window));
    client.mux.put(host.to_owned(), port, session.clone());
    Ok(Some(session))
}

#[cfg(feature = "http3")]
fn dial_h3(
    client: &HttpClient,
    host: &str,
    port: u16,
    h3_port: u16,
    stream_window: u32,
    until: Instant,
    stats: &Arc<StatsInner>,
) -> io::Result<Arc<PartSession>> {
    let addresses: Vec<_> = (host, h3_port).to_socket_addrs()?.collect();
    let tls = crate::own::quic_config(&client.network)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    let name = host.to_owned();
    let st = stats.clone();
    let res = client
        .network
        .dialer
        .open(host, h3_port, &addresses, until, move |addr, left| {
            let until = Instant::now() + left;
            crate::h3::connect(addr, &name, tls.clone(), until, st.clone(), stream_window)
        });
    match res {
        Ok((handshaken, took)) => {
            client
                .alternatives
                .connected(host, port, h3_port, took, Instant::now());
            let session = Session::H3(crate::h3::Session::start(handshaken)?);
            Ok(Arc::new(PartSession::new(session, stream_window)))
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
    stream_window: u32,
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
                if let Ok(session) =
                    dial_h3(&client, &host, port, h3_port, stream_window, until, &stats)
                {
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

    let stream_buffer = part.cfg.stream_buffer as usize;
    let stream_window = stream_window(part.cancel.capacity(stream_buffer));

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
        let Ok(Some(session)) = dial_session(
            &part.client,
            host,
            port,
            part.cfg.http3,
            stream_window,
            until,
            &part.stats,
        ) else {
            return Ok(None);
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
        let sent = Stream::send(session, req, &part.cancel, stream_buffer, &part.stats);
        let Some(stream) = sent else {
            return Ok(None);
        };
        let deadline = Instant::now() + read_timeout;
        let (status, headers) = loop {
            match stream.head() {
                Some(Ok(head)) => break head,
                Some(Err(_)) => return Ok(None),
                None => {}
            }
            if part.cancel.is_cancelled() {
                return Err(IoError::Aborted);
            }
            if interrupter.is_interrupted() {
                return Err(IoError::Interrupted);
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
        };
        #[cfg(feature = "http3")]
        if part.cfg.http3 && !stream.session.quic() {
            learn_alt_svc(
                &part.client,
                host,
                port,
                &headers,
                stream_window,
                &part.stats,
            );
        }
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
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
            part.stats.set_error(HttpErrorKind::Status(status.as_u16()));
            return Ok(None);
        }
        let size = headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let reader = MuxReader {
            stream,
            size,
            pos: 0,
            current: Bytes::new(),
            cancel: part.cancel.clone(),
            interrupter: interrupter.clone(),
            patience: read_timeout,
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
