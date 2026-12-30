// SPDX-License-Identifier: MPL-2.0
//! Direct ureq connections use the same client state as the range reader.
//! ProbeTransport still owns the per-request hooks and the idle store.
use super::*;
use ureq::Error;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, LazyBuffers, NextTimeout, ShutdownHandle, Transport,
};

pub(crate) fn direct(
    network: &crate::Network,
    d: &ConnectionDetails<'_>,
) -> Result<Box<dyn Transport>, Error> {
    let t = Target::endpoint(d.uri.clone()).ok_or(Error::ConnectionFailed)?;
    let budget = Duration::from_millis(network.config.connect_timeout_ms.into());
    let until = Instant::now() + limit(d.timeout)?.unwrap_or(budget).min(budget);
    let (tcp, rtt) = network
        .dialer
        .connect(&t.host, t.port, &d.addrs, until)
        .map_err(|e| error(e, d.timeout))?;
    let shutdown: Arc<dyn ShutdownHandle> = Arc::new(tcp.try_clone()?);
    (d.register_shutdown)(Arc::downgrade(&shutdown))?;
    let conn =
        Conn::connected(&t, tcp, rtt, network, until, false).map_err(|e| error(e, d.timeout))?;
    Ok(Direct::boxed(conn, shutdown, d.config))
}

/// A connection for playlists and segments, by what the server chose to speak.
#[cfg(feature = "http2")]
pub(crate) enum PartDial {
    /// With the time of a round trip.
    Http2(crate::own::Session, Duration),
    /// As `direct` would have made it.
    Http1(Box<dyn Transport>),
}

/// Offers HTTP/2 and HTTP/1.1. `config` is that of the agent that gets an HTTP/1.1 connection.
#[cfg(feature = "http2")]
pub(crate) fn dial_part(
    network: &crate::Network,
    uri: &Uri,
    until: Instant,
    stream_window: u32,
    config: &ureq::config::Config,
) -> io::Result<PartDial> {
    let t = Target::endpoint(uri.clone()).ok_or(io::ErrorKind::InvalidInput)?;
    let addresses: Vec<_> = (t.host.as_str(), t.port).to_socket_addrs()?.collect();
    let (tcp, rtt) = network.dialer.connect(&t.host, t.port, &addresses, until)?;
    let shutdown = Arc::new(tcp.try_clone()?);
    let conn = Conn::connected(&t, tcp, rtt, network, until, true)?;
    if !conn.multiplexed() {
        return Ok(PartDial::Http1(Direct::boxed(conn, shutdown, config)));
    }
    let link = Arc::new(conn).into_session(stream_window);
    let link = link.map_err(|_| io::ErrorKind::NotConnected)?;
    Ok(PartDial::Http2(link.session, link.rtt))
}

struct Direct {
    conn: Conn,
    _shutdown: Arc<dyn ShutdownHandle>,
    buffers: LazyBuffers,
}
impl Direct {
    fn boxed(
        conn: Conn,
        shutdown: Arc<dyn ShutdownHandle>,
        config: &ureq::config::Config,
    ) -> Box<dyn Transport> {
        let (input, output) = (config.input_buffer_size(), config.output_buffer_size());
        Box::new(Self {
            conn,
            _shutdown: shutdown,
            buffers: LazyBuffers::new(input, output),
        })
    }
}
impl std::fmt::Debug for Direct {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Direct")
    }
}
fn limit(timeout: NextTimeout) -> Result<Option<Duration>, Error> {
    if timeout.after == Duration::ZERO.into() {
        return Err(Error::Timeout(timeout.reason));
    }
    Ok(timeout.not_zero().map(|v| *v))
}
fn error(e: io::Error, t: NextTimeout) -> Error {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout(t.reason),
        io::ErrorKind::InvalidData => Error::Tls("TLS error"),
        _ => e.into(),
    }
}
impl Transport for Direct {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }
    fn transmit_output(&mut self, amount: usize, t: NextTimeout) -> Result<(), Error> {
        let t = t.for_write();
        self.conn.tcp.set_write_timeout(limit(t)?)?;
        // ProbeTransport checks the current borrower's outage generation.
        #[cfg(any(debug_assertions, feature = "outage"))]
        {
            self.conn.outage = None;
        }
        self.conn
            .send(&self.buffers.output()[..amount])
            .map_err(|e| error(e, t))
    }
    fn await_input(&mut self, t: NextTimeout) -> Result<bool, Error> {
        let t = t.for_read();
        let tcp = &mut self.conn.tcp;
        let wait = limit(t)?;
        let start = Instant::now();
        tcp.set_read_timeout(wait)?;
        let out = self.buffers.input_append_buf();
        let n = loop {
            // rustls retains a partial record over the outer stop flag's short polls.
            #[cfg(feature = "tls")]
            let result = if let Some(tls) = &mut self.conn.tls {
                let mut tcp = crate::tls_record::Quiet(&*tcp);
                rustls::Stream::new(tls.get_mut().unwrap(), &mut tcp).read(out)
            } else {
                tcp.read(out)
            };
            #[cfg(not(feature = "tls"))]
            let result = tcp.read(out);
            match result {
                // HTTP-D89. A pause longer than the limit still gets one look at what came meanwhile.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    let left = wait.map(|w| w.saturating_sub(start.elapsed()));
                    tcp.set_read_timeout(left.map(|l| l.max(Duration::from_millis(1))))?;
                }
                result => break result.map_err(|e| error(e, t))?,
            }
        };
        self.buffers.input_appended(n);
        Ok(n > 0)
    }
    fn is_open(&mut self) -> bool {
        self.conn.healthy()
    }
    fn is_tls(&self) -> bool {
        #[cfg(feature = "tls")]
        {
            self.conn.tls.is_some()
        }
        #[cfg(not(feature = "tls"))]
        {
            false
        }
    }
}
