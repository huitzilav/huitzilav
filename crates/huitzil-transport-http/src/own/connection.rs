// SPDX-License-Identifier: MPL-2.0
use super::*;
mod transport;
pub(crate) use transport::direct;

use crate::gather::{Flow, Need, Needed};
#[cfg(feature = "tls")]
use crate::tls_record::Records;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use ureq::http::Uri;

pub(super) struct Target {
    pub uri: Uri,
    pub host: String,
    pub port: u16,
    pub tls: bool,
}
impl Target {
    /// `None` for an address with a login or an empty port, which ureq handles.
    pub fn new(uri: Uri) -> Option<Self> {
        let authority = uri.authority()?.as_str();
        let plain = Some(authority) == uri.host() || uri.port_u16().is_some();
        if authority.contains('@') || !plain {
            return None;
        }
        Self::endpoint(uri)
    }
    /// Where to connect, whatever else the address holds.
    fn endpoint(uri: Uri) -> Option<Self> {
        let tls = match uri.scheme_str()? {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let host = uri.host()?.trim_matches(['[', ']']).to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        Some(Self {
            host,
            port,
            tls,
            uri,
        })
    }
}

pub(crate) struct Conn {
    pub reused: bool,
    pub received: u64,
    tcp: TcpStream,
    #[cfg(feature = "tls")]
    tls: Option<Mutex<rustls::ClientConnection>>,
    #[cfg(feature = "tls")]
    write: Mutex<()>,
    #[cfg(any(debug_assertions, feature = "outage"))]
    outage: Option<crate::outage::Request>,
    stall: Duration,
    pub rtt: Duration,
    pub needed: Needed,
}

pub(super) struct Input {
    pub conn: Arc<Conn>,
    #[cfg(feature = "tls")]
    records: Option<Records>,
    flow: Flow,
    /// What the socket has as its limit for a read.
    limit: Option<Duration>,
    pub deadline: Option<Instant>,
    pub probing: bool,
}
impl File {
    pub(super) fn take(&self) -> Option<Arc<Conn>> {
        let mut c = self
            .client
            .idle
            .checkout(&self.key(), None, Conn::healthy)?;
        c.reused = true;
        #[cfg(any(debug_assertions, feature = "outage"))]
        {
            let _guard = crate::outage::Request::begin(&self.cancel).ok()?;
            c.outage = crate::outage::Request::current();
        }
        Some(Arc::new(c))
    }
}
impl Conn {
    pub(super) fn open(t: &Target, file: &File) -> Result<Arc<Self>, Failure> {
        Self::connect(t, file, false)
    }
    pub(super) fn connect(t: &Target, file: &File, _offer: bool) -> Dial {
        let cfg = &file.client.config;
        #[cfg(any(debug_assertions, feature = "outage"))]
        let _guard = crate::outage::Request::begin(&file.cancel).map_err(|_| Failure::Lost)?;
        let begin = Instant::now();
        let timeout = Duration::from_millis(cfg.connect_timeout_ms.into());
        let until = begin + timeout;
        let addresses: Vec<_> = (t.host.as_str(), t.port).to_socket_addrs()?.collect();
        let (tcp, rtt) = file
            .client
            .network
            .dialer
            .connect(&t.host, t.port, &addresses, until)?;
        Self::connected(t, tcp, rtt, &file.client.network, until, _offer)
            .map(Arc::new)
            .map_err(|e| match e.kind() {
                io::ErrorKind::InvalidData => Failure::Fatal(HttpErrorKind::Tls),
                _ => e.into(),
            })
    }
    fn connected(
        t: &Target,
        tcp: TcpStream,
        rtt: Duration,
        network: &crate::Network,
        until: Instant,
        _offer: bool,
    ) -> io::Result<Self> {
        crate::dial::remaining(until)?;
        let cfg = &network.config;
        tcp.set_nodelay(true)?;
        let stall = Duration::from_millis(
            if cfg.stall_timeout_ms == 0 {
                cfg.read_timeout_ms
            } else {
                cfg.stall_timeout_ms
            }
            .into(),
        );
        tcp.set_write_timeout(Some(stall))?;
        #[cfg(not(feature = "tls"))]
        if t.tls {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(feature = "tls")]
        let tls = if t.tls {
            let mut session = session(t, network, _offer).ok_or(io::ErrorKind::InvalidData)?;
            let mut transport = crate::tls_record::Handshake::with_deadline(&tcp, until);
            while session.is_handshaking() {
                session.complete_io(&mut transport)?;
            }
            crate::dial::remaining(until)?;
            tcp.set_write_timeout(Some(stall))?;
            Some(Mutex::new(session))
        } else {
            None
        };
        Ok(Self {
            reused: false,
            received: 0,
            tcp,
            rtt,
            stall,
            needed: Needed::default(),
            #[cfg(feature = "tls")]
            tls,
            #[cfg(feature = "tls")]
            write: Mutex::new(()),
            #[cfg(any(debug_assertions, feature = "outage"))]
            outage: crate::outage::Request::current(),
        })
    }
    // A TLS ticket may be waiting even though the application stream is empty.
    pub fn healthy(&mut self) -> bool {
        if self.tcp.set_nonblocking(true).is_err() {
            return false;
        }
        let result = self.probe();
        self.tcp.set_nonblocking(false).is_ok()
            && matches!(result, Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    }
    fn probe(&mut self) -> io::Result<usize> {
        #[cfg(feature = "tls")]
        if let Some(tls) = &mut self.tls {
            let tls = tls.get_mut().unwrap_or_else(|e| e.into_inner());
            for _ in 0..64 {
                match tls.reader().read(&mut [0]) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    result => return result,
                }
                if self.tcp.peek(&mut [0])? == 0 {
                    return Ok(0);
                }
                // Never pool a socket with a partially consumed ticket.
                let Ok(record) = crate::tls_record::read(&mut &self.tcp) else {
                    return Ok(0);
                };
                let mut bytes = &record[..];
                while !bytes.is_empty() {
                    if tls.read_tls(&mut bytes)? == 0 {
                        return Ok(0);
                    }
                    tls.process_new_packets().map_err(io::Error::other)?;
                }
            }
            return Ok(0);
        }
        self.tcp.peek(&mut [0])
    }
    pub fn stop(&self) {
        let _ = self.tcp.shutdown(Shutdown::Both);
    }
    pub fn check(&self) -> io::Result<()> {
        #[cfg(any(debug_assertions, feature = "outage"))]
        if self.outage.as_ref().is_some_and(|r| r.check().is_err()) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }
    pub fn send(&self, bytes: &[u8]) -> io::Result<()> {
        self.check()?;
        #[cfg(feature = "tls")]
        if let Some(tls) = &self.tls {
            let _writer = self.write.lock().unwrap_or_else(|e| e.into_inner());
            let mut s = tls.lock().unwrap_or_else(|e| e.into_inner());
            s.writer().write_all(bytes)?;
            return self.flush_tls(s);
        }
        (&self.tcp).write_all(bytes)
    }
    #[cfg(feature = "tls")]
    fn flush_tls(
        &self,
        mut s: std::sync::MutexGuard<'_, rustls::ClientConnection>,
    ) -> io::Result<()> {
        let mut bytes = Vec::new();
        while s.wants_write() {
            s.write_tls(&mut bytes)?;
        }
        drop(s);
        (&self.tcp).write_all(&bytes)
    }
    /// `limit` is what the socket already has, so that most reads need not set it.
    fn read_socket(
        &self,
        out: &mut [u8],
        deadline: Option<Instant>,
        limit: &mut Option<Duration>,
    ) -> io::Result<usize> {
        let start = Instant::now();
        let mut waited = Duration::ZERO;
        let mut least = Duration::ZERO;
        loop {
            self.check()?;
            let mut left = self.stall.saturating_sub(waited);
            if let Some(end) = deadline {
                left = left.min(end.saturating_duration_since(Instant::now()));
            }
            left = left.max(least);
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let interval = Duration::from_millis(25);
            let poll = cfg!(any(debug_assertions, feature = "outage")) && left > interval;
            let wait = Some(if poll { interval } else { left });
            if *limit != wait {
                self.tcp.set_read_timeout(wait)?;
                *limit = wait;
            }
            let result = (&self.tcp).read(out);
            self.check()?;
            least = Duration::ZERO;
            match &result {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    // HTTP-D89. A pause longer than the limit still gets one look at what came meanwhile.
                    least = Duration::from_millis(1);
                    waited = start.elapsed();
                }
                Err(e)
                    if poll
                        && matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                {
                    waited = start.elapsed();
                }
                _ => return result,
            }
        }
    }
}
#[cfg(feature = "tls")]
fn session(t: &Target, client: &crate::Network, _offer: bool) -> Option<rustls::ClientConnection> {
    // Share session tickets across files opened by this client (HTTP-D63).
    let slot = &client.own_tls;
    #[cfg(feature = "http2")]
    let slot = if _offer { &client.h2_tls } else { slot };
    let protocols: &[&[u8]] = if _offer {
        &[b"h2", b"http/1.1"]
    } else {
        &[b"http/1.1"]
    };
    let config = slot.get_or_init(|| tls_config(client, protocols, rustls::DEFAULT_VERSIONS));
    rustls::ClientConnection::new(config.clone()?, t.host.clone().try_into().ok()?).ok()
}

#[cfg(feature = "http2")]
pub(crate) fn h2_config(client: &crate::Network) -> Option<Arc<rustls::ClientConfig>> {
    let new = || tls_config(client, &[b"h2", b"http/1.1"], rustls::DEFAULT_VERSIONS);
    client.h2_tls.get_or_init(new).clone()
}

/// QUIC only has TLS 1.3. A film's login never goes out before the handshake is complete.
#[cfg(feature = "http3")]
pub(crate) fn quic_config(client: &crate::Network) -> Option<Arc<rustls::ClientConfig>> {
    let new = || tls_config(client, &[b"h3"], &[&rustls::version::TLS13]);
    client.h3_tls.get_or_init(new).clone()
}

#[cfg(feature = "tls")]
fn tls_config(
    client: &crate::Network,
    protocols: &[&[u8]],
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> Option<Arc<rustls::ClientConfig>> {
    let mut store = rustls::RootCertStore::empty();
    match &client.config.tls_roots {
        crate::TlsRoots::WebPki => store.roots = webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        crate::TlsRoots::Custom(certs) => {
            for der in certs {
                store.add(der.clone().into()).ok()?;
            }
        }
    }
    let builder = rustls::ClientConfig::builder_with_provider(crate::http::tls_provider())
        .with_protocol_versions(versions)
        .ok()?;
    let mut config = if let Some(check) = &client.config.certificate_check {
        let verifier =
            crate::certificates::verifier(store, check.clone(), client.accepted.clone())?;
        builder
            .dangerous()
            .with_custom_certificate_verifier(verifier)
    } else {
        builder.with_root_certificates(store)
    }
    .with_no_client_auth();
    config.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
    Some(Arc::new(config))
}
impl Input {
    pub fn clean(self) -> Option<Conn> {
        #[cfg(feature = "tls")]
        if self.records.is_some_and(|r| !r.is_empty()) {
            return None;
        }
        let mut c = Arc::try_unwrap(self.conn).ok()?;
        c.check().ok()?;
        if !c.healthy() {
            return None;
        }
        #[cfg(any(debug_assertions, feature = "outage"))]
        {
            c.outage = None;
        }
        Some(c)
    }
    pub fn new(conn: Arc<Conn>) -> Self {
        // A film that was closed with plenty in hand may have used it before.
        conn.needed.set(Need::Now);
        Self {
            probing: conn.reused,
            #[cfg(feature = "tls")]
            records: conn.tls.is_some().then(|| Records::new(conn.rtt)),
            flow: Flow::new(conn.rtt),
            conn,
            limit: None,
            deadline: None,
        }
    }
    /// Nothing was asked for on this connection for a while.
    pub fn rested(&mut self) {
        #[cfg(feature = "tls")]
        if let Some(r) = &mut self.records {
            r.flow.rested();
        }
        self.flow.rested();
    }
}
impl Read for Input {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let (c, limit, deadline) = (&*self.conn, &mut self.limit, self.deadline);
        #[cfg(feature = "tls")]
        if let (Some(tls), Some(records)) = (&c.tls, &mut self.records) {
            loop {
                let n = c.decrypt(tls, records, out)?;
                if let Some(n) = n {
                    return Ok(n);
                }
                // The absolute deadline of a head holds for all parts of a record.
                records.fill(c.needed.get(), |out| c.read_socket(out, deadline, limit))?;
            }
        }
        let room = out.len();
        self.flow
            .read(c.needed.get(), room, || c.read_socket(out, deadline, limit))
    }
}
#[cfg(feature = "tls")]
impl Conn {
    /// Fills `out` from the records that are here. `None`: they bring nothing for it.
    fn decrypt(
        &self,
        tls: &Mutex<rustls::ClientConnection>,
        records: &mut Records,
        out: &mut [u8],
    ) -> io::Result<Option<usize>> {
        let mut n = 0;
        while n < out.len() {
            // Requests go out in between.
            let mut s = tls.lock().unwrap_or_else(|e| e.into_inner());
            // Drain plaintext before offering rustls any more records.
            match s.reader().read(&mut out[n..]) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Ok(k) if k > 0 => {
                    n += k;
                    continue;
                }
                // The end is there again at the next call.
                _ if n > 0 => break,
                other => return other.map(Some),
            }
            let mut ready = records.ready()?;
            let before = ready.len();
            if before == 0 {
                break;
            }
            s.read_tls(&mut ready)?;
            let taken = before - ready.len();
            records.taken(taken);
            s.process_new_packets().map_err(io::Error::other)?;
            let flush = s.wants_write();
            drop(s);
            if flush {
                let _writer = self.write.lock().unwrap_or_else(|e| e.into_inner());
                self.flush_tls(tls.lock().unwrap_or_else(|e| e.into_inner()))?;
            }
        }
        Ok((n > 0).then_some(n))
    }
}

#[cfg(feature = "http2")]
impl Conn {
    pub(super) fn multiplexed(&self) -> bool {
        self.tls
            .as_ref()
            .is_some_and(|tls| tls.lock().unwrap().alpn_protocol() == Some(b"h2"))
    }
    pub(super) fn into_session(self: Arc<Self>) -> Result<super::streams::Link, Failure> {
        let c = Arc::try_unwrap(self).map_err(|_| Failure::Lost)?;
        let tls = c
            .tls
            .ok_or(Failure::Lost)?
            .into_inner()
            .map_err(|_| Failure::Lost)?;
        let session = crate::h2::Session::start(c.tcp, tls, c.rtt, crate::h2::STREAM_WINDOW)?;
        Ok(super::streams::Link {
            session: super::streams::Session::H2(session),
            rtt: c.rtt,
        })
    }
}
