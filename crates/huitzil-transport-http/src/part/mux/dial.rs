// SPDX-License-Identifier: MPL-2.0
//! Finding or making the connection for a part (HTTP-D107, HTTP-D109, HTTP-D110).
use super::pool::PartSession;
use crate::idle::{Key, Socket};
use crate::own::{self, PartDial};
use crate::{HttpClient, HttpPart};
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use ureq::http::Uri;
#[cfg(feature = "http3")]
use {
    crate::alternatives::{Offer, Witness},
    crate::http::StatsInner,
    crate::own::Session,
    http::HeaderMap,
    std::net::ToSocketAddrs,
    std::time::SystemTime,
};

/// Where a request goes, and what its connection has to be like.
#[derive(Clone)]
pub(super) struct Target {
    client: HttpClient,
    uri: Uri,
    host: String,
    port: u16,
    stream_window: u32,
    #[cfg(feature = "http3")]
    http3: bool,
    /// Playback only gets to it after some seconds.
    #[cfg(feature = "http3")]
    later: bool,
    #[cfg(feature = "http3")]
    stats: Arc<StatsInner>,
}

impl Target {
    /// `None` for what is not HTTPS.
    pub fn new(part: &HttpPart, uri: &Uri, stream_window: u32) -> Option<Self> {
        if uri.scheme_str() != Some("https") {
            return None;
        }
        Some(Self {
            client: part.client.clone(),
            uri: uri.clone(),
            host: uri.host()?.trim_matches(['[', ']']).to_ascii_lowercase(),
            port: uri.port_u16().unwrap_or(443),
            stream_window,
            #[cfg(feature = "http3")]
            http3: part.cfg.http3,
            #[cfg(feature = "http3")]
            later: part.spare.is_some(),
            #[cfg(feature = "http3")]
            stats: part.stats.clone(),
        })
    }

    /// The connection that is there, or a new one. True if others have used it before.
    pub fn session(&self) -> Option<(Arc<PartSession>, bool)> {
        #[cfg(feature = "http3")]
        let mut late = None;
        #[cfg(feature = "http3")]
        self.part_with_quic();
        #[cfg(feature = "http3")]
        if let Some(offer) = self.offer().filter(|o| o.settled()) {
            if let Some(session) = self.kept(true) {
                return Some((session, true));
            }
            match self.quic_first(&offer) {
                Ok(session) => return Some((session, false)),
                Err(handshake) => late = Some(handshake),
            }
        }
        if let Some(session) = self.pooled() {
            return Some((session, true));
        }
        let session = match self.dial() {
            Ok(session) => session?,
            // Perhaps only UDP gets through.
            #[cfg(feature = "http3")]
            Err(_) => return Some((late?.recv().ok()?.ok()?, false)),
            #[cfg(not(feature = "http3"))]
            Err(_) => return None,
        };
        self.keep(&session);
        Some((session, false))
    }

    /// The one that is there, over HTTP/3 if it may be.
    pub fn pooled(&self) -> Option<Arc<PartSession>> {
        #[cfg(feature = "http3")]
        if self.offer().is_some()
            && let Some(session) = self.kept(true)
        {
            return Some(session);
        }
        self.kept(false)
    }

    pub fn kept(&self, quic: bool) -> Option<Arc<PartSession>> {
        let pool = &self.client.mux;
        pool.get(&self.host, self.port, self.stream_window, quic)
    }

    pub fn keep(&self, session: &Arc<PartSession>) {
        let host = self.host.clone();
        self.client.mux.put(host, self.port, session.clone());
    }

    /// Dials next to a connection that says nothing. What comes of it is not in the pool yet.
    pub fn beside(&self, silent: &PartSession) -> Receiver<Option<Arc<PartSession>>> {
        #[cfg(feature = "http3")]
        if silent.quic() {
            // It may be UDP that no longer gets through.
            self.client.alternatives.doubt(&self.host, self.port);
        }
        #[cfg(not(feature = "http3"))]
        let _ = silent;
        let (tx, rx) = mpsc::channel();
        let target = self.clone();
        let _ = std::thread::Builder::new()
            .name("hz-part-dial".into())
            .spawn(move || tx.send(target.dial().ok().flatten()));
        rx
    }

    /// Over TCP. `None` if the server doesn't speak HTTP/2, which is remembered (HTTP-D64). The
    /// connection is for the fallback then, so that it wasn't made in vain.
    fn dial(&self) -> io::Result<Option<Arc<PartSession>>> {
        let known = &self.client.history;
        if known.http2(&self.host, self.port) == Some(false) {
            return Ok(None);
        }
        let network = &self.client.network;
        let until = Instant::now() + self.timeout();
        let buffers = self.client.agent.config();
        let dialed = own::dial_part(network, &self.uri, until, self.stream_window, buffers)?;
        known.spoke_http2(&self.host, self.port, matches!(dialed, PartDial::Http2(..)));
        Ok(match dialed {
            PartDial::Http2(session, rtt) => {
                Some(PartSession::new(session, rtt, self.stream_window))
            }
            PartDial::Http1(transport) => {
                if let Some(key) = Key::direct(&self.uri) {
                    let received = 0;
                    let socket = Socket {
                        transport,
                        received,
                    };
                    self.client.http1.put(key, socket);
                }
                None
            }
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.client.config.connect_timeout_ms.max(1).into())
    }
}

#[cfg(feature = "http3")]
type QuicDial = io::Result<Arc<PartSession>>;

#[cfg(feature = "http3")]
impl Target {
    /// Who tells how fast an answer comes over this connection (HTTP-D119).
    pub fn witness(&self, session: &PartSession) -> Option<Witness> {
        let known = &self.client.alternatives;
        let (host, clock) = ((&*self.host, self.port), Instant::now());
        let connection = (session.counter(), session.quic().then_some(session.made));
        let new = || Witness::new(known, host, connection, session.rtt, clock);
        self.http3.then(new)
    }

    /// Nobody needs a connection that was found too slow. The next try gets a new one.
    fn part_with_quic(&self) {
        let known = &self.client.alternatives;
        if self.http3
            && let Some(session) = self.kept(true)
            && known.outdated(&self.host, self.port, session.made)
        {
            session.leave();
        }
    }

    /// The server sends its answers over HTTP/3 one after the other, and somebody needs two at once (HTTP-D120).
    pub fn answers_in_turn(&self) {
        let known = &self.client.alternatives;
        known.answers_in_turn(&self.host, self.port, Instant::now());
    }

    /// For the rest of an answer that is too slow over HTTP/3.
    pub fn over_tcp(&self) -> Option<Arc<PartSession>> {
        self.kept(false).or_else(|| {
            let session = self.dial().ok()??;
            self.keep(&session);
            Some(session)
        })
    }

    /// Without waiting for it. The connection is in the pool then.
    pub fn dial_tcp(&self) {
        let target = self.clone();
        let _ = std::thread::Builder::new()
            .name("hz-part-dial".into())
            .spawn(move || target.over_tcp());
    }

    /// Whether and where this part may use HTTP/3 (HTTP-D84, HTTP-D119, HTTP-D120).
    fn offer(&self) -> Option<Offer> {
        let (now, clock) = (SystemTime::now(), Instant::now());
        let known = &self.client.alternatives;
        known
            .for_part(&self.host, self.port, self.later, now, clock)
            .filter(|_| self.http3)
    }

    /// QUIC gets the head start over TCP that films give it (HTTP-D85). If it needs longer, it is in
    /// doubt until its handshake is over, and later parts can use what comes of it.
    fn quic_first(&self, offer: &Offer) -> Result<Arc<PartSession>, Receiver<QuicDial>> {
        let (tx, rx) = mpsc::channel();
        let (target, port) = (self.clone(), offer.port);
        let _ = std::thread::Builder::new()
            .name("hz-part-quic".into())
            .spawn(move || {
                let before = target.kept(false).map(|s| (s.received(), s));
                let dialed = target.dial_quic(port);
                // Without TCP the line may just be down.
                if dialed.is_err() && target.tcp_works(before) {
                    target.quic_failed(port);
                }
                tx.send(dialed)
            });
        let head_start = offer.handshake.unwrap_or_default() * 3 / 2;
        let (least, most) = (Duration::from_millis(25), Duration::from_millis(250));
        if let Ok(Ok(session)) = rx.recv_timeout(head_start.clamp(least, most)) {
            return Ok(session);
        }
        self.client.alternatives.doubt(&self.host, self.port);
        Err(rx)
    }

    fn dial_quic(&self, port: u16) -> QuicDial {
        let (quic, took) = self.shake_hands(port)?;
        let rtt = quic.rtt;
        let session = Session::H3(crate::h3::Session::start(quic)?);
        let session = PartSession::new(session, rtt, self.stream_window);
        self.keep(&session);
        let known = &self.client.alternatives;
        known.connected(&self.host, self.port, port, took, Instant::now());
        Ok(session)
    }

    fn quic_failed(&self, port: u16) {
        let known = &self.client.alternatives;
        known.failed(&self.host, self.port, Some(port), Instant::now());
    }

    /// A connection that was there before, with what it had received, only counts if more came since.
    fn tcp_works(&self, before: Option<(u64, Arc<PartSession>)>) -> bool {
        let new = |s: Arc<PartSession>| {
            before.is_none_or(|(had, old)| !Arc::ptr_eq(&s, &old) || s.received() > had)
        };
        self.kept(false).is_some_and(new)
            || self.client.history.http2(&self.host, self.port) == Some(false)
    }

    fn shake_hands(&self, port: u16) -> io::Result<(crate::h3::Handshaken, Duration)> {
        let addresses: Vec<_> = (&*self.host, port).to_socket_addrs()?.collect();
        let network = &self.client.network;
        let tls = own::quic_config(network).ok_or(io::ErrorKind::InvalidData)?;
        let until = Instant::now() + self.timeout().min(crate::alternatives::PATIENCE);
        let (name, stats, window) = (self.host.clone(), self.stats.clone(), self.stream_window);
        network
            .dialer
            .open(&self.host, port, &addresses, until, move |addr, left| {
                let until = Instant::now() + left;
                crate::h3::connect(addr, &name, tls.clone(), until, stats.clone(), window)
            })
    }

    /// Takes note of an offer of HTTP/3, and tries it in the background if it is new or in doubt.
    pub fn learn(&self, headers: &HeaderMap) {
        if !self.http3 {
            return;
        }
        let values = headers.get_all("alt-svc").iter().map(|v| v.as_bytes());
        let age = headers
            .get("age")
            .and_then(|v| v.to_str().ok()?.trim().parse().ok())
            .unwrap_or(0);
        let now = SystemTime::now();
        let known = &self.client.alternatives;
        known.learn(&self.host, self.port, values, age, now);
        let Some(port) = known.unsettled(&self.host, self.port, now, Instant::now()) else {
            return;
        };
        let target = self.clone();
        let _ = std::thread::Builder::new()
            .name("hz-h3-probe".into())
            .spawn(move || {
                if target.dial_quic(port).is_err() {
                    target.quic_failed(port);
                }
            });
    }
}
