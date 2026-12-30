// SPDX-License-Identifier: MPL-2.0
//! Opens the socket and does the handshake.
use super::START;
use super::quic::QuicInner;
use crate::http::StatsInner;
use bytes::BytesMut;
use quinn_proto::crypto::rustls::QuicClientConfig;
use quinn_proto::{
    ClientConfig, Connection, ConnectionError, ConnectionHandle, DatagramEvent, Endpoint,
    EndpointConfig, Event, IdleTimeout, StreamEvent, TransportConfig, VarInt,
};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, atomic::Ordering::Relaxed};
use std::time::{Duration, Instant};

const RECV_BUF: usize = 2 << 20;
/// `H3_NO_ERROR`
const NO_ERROR: VarInt = VarInt::from_u32(0x100);
const WSAEMSGSIZE: i32 = 10040;
const WSAECONNRESET: i32 = 10054;

/// Errors from `UdpSocket::recv` that are transient or per-datagram and must not
/// end a QUIC connection (including Windows ICMP port-unreachable and oversize datagrams).
pub(super) fn ignore_udp_recv_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
    ) || matches!(e.raw_os_error(), Some(WSAECONNRESET | WSAEMSGSIZE))
}

/// Says goodbye if nobody uses it, so that the server doesn't keep it for its idle time.
pub(crate) struct Handshaken {
    parts: Option<Box<Parts>>,
    pub rtt: Duration,
}
pub(super) struct Parts<W = Arc<UdpSocket>> {
    pub(super) endpoint: Endpoint,
    pub(super) ch: ConnectionHandle,
    pub(super) inner: QuicInner,
    pub(super) udp: W,
    pub(super) remote: SocketAddr,
    pub(super) now: Instant,
    pub(super) stats: Arc<StatsInner>,
}
impl Handshaken {
    pub(super) fn into_parts(mut self) -> Parts {
        *self.parts.take().unwrap()
    }
}
impl Drop for Handshaken {
    fn drop(&mut self) {
        if let Some(mut p) = self.parts.take() {
            let (now, conn) = (Instant::now().max(p.now), &mut p.inner.conn);
            conn.close(now, NO_ERROR, Default::default());
            flush_tx(conn, &p.udp, now, &mut Vec::with_capacity(2048), &p.stats);
        }
    }
}

fn open_udp(remote: SocketAddr) -> io::Result<UdpSocket> {
    let domain = if remote.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(RECV_BUF);
    let bind: SocketAddr = if remote.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    sock.bind(&bind.into())?;
    sock.connect(&remote.into())?;
    Ok(sock.into())
}

fn is_tls_error(reason: &ConnectionError) -> bool {
    match reason {
        ConnectionError::TransportError(e) => {
            let code = u64::from(e.code);
            (0x100..=0x1ff).contains(&code)
        }
        ConnectionError::ConnectionClosed(c) => {
            let code = u64::from(c.error_code);
            (0x100..=0x1ff).contains(&code)
        }
        _ => false,
    }
}

/// Where datagrams go. A fuzz target has no socket.
pub(super) trait Wire {
    fn send(&self, data: &[u8]) -> io::Result<usize>;
}
impl Wire for UdpSocket {
    fn send(&self, data: &[u8]) -> io::Result<usize> {
        UdpSocket::send(self, data)
    }
}
impl Wire for Arc<UdpSocket> {
    fn send(&self, data: &[u8]) -> io::Result<usize> {
        UdpSocket::send(self, data)
    }
}

pub(super) fn send_datagram(udp: &impl Wire, data: &[u8], stats: &StatsInner) {
    if udp.send(data).is_ok() {
        stats.udp_packets_sent.fetch_add(1, Relaxed);
    }
}

pub(super) fn flush_tx(
    conn: &mut Connection,
    udp: &impl Wire,
    now: Instant,
    buf: &mut Vec<u8>,
    stats: &StatsInner,
) {
    loop {
        buf.clear();
        let Some(t) = conn.poll_transmit(now, 1, buf) else {
            break;
        };
        send_datagram(udp, &buf[..t.size], stats);
    }
}

pub(super) fn pump_endpoint(endpoint: &mut Endpoint, ch: ConnectionHandle, conn: &mut Connection) {
    while let Some(ev) = conn.poll_endpoint_events() {
        if let Some(cev) = endpoint.handle_event(ch, ev) {
            conn.handle_event(cev);
        }
    }
}

pub(super) fn client_config(
    tls: Arc<rustls::ClientConfig>,
    stream_window: u32,
) -> io::Result<ClientConfig> {
    let mut transport = TransportConfig::default();
    transport
        .receive_window(VarInt::from_u32(START))
        .stream_receive_window(VarInt::from_u32(stream_window))
        .max_idle_timeout(Some(
            IdleTimeout::try_from(Duration::from_secs(60)).unwrap(),
        ))
        .keep_alive_interval(None)
        // Everything that leaves here is small.
        .mtu_discovery_config(None)
        .enable_segmentation_offload(false);
    let crypto =
        QuicClientConfig::try_from(tls).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut cfg = ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(Arc::new(transport));
    Ok(cfg)
}

pub(crate) fn connect(
    remote: SocketAddr,
    server_name: &str,
    tls: Arc<rustls::ClientConfig>,
    until: Instant,
    stats: Arc<StatsInner>,
    stream_window: u32,
) -> io::Result<Handshaken> {
    let udp = open_udp(remote)?;
    let cfg = client_config(tls, stream_window)?;

    let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, false, None);
    let mut now = Instant::now();
    let (ch, conn) = endpoint
        .connect(now, cfg, remote, server_name)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let mut tx_buf = Vec::with_capacity(2048);
    let mut rx_buf = vec![0u8; 65535];
    let mut inner = QuicInner::new(conn);

    loop {
        flush_tx(&mut inner.conn, &udp, now, &mut tx_buf, &stats);
        pump_endpoint(&mut endpoint, ch, &mut inner.conn);
        let mut connected = false;
        while let Some(ev) = inner.conn.poll() {
            match ev {
                Event::Connected => connected = true,
                Event::Stream(StreamEvent::Opened { dir }) => inner.drain_opened(dir),
                Event::ConnectionLost { reason } => {
                    return Err(if is_tls_error(&reason) {
                        io::Error::from(io::ErrorKind::InvalidData)
                    } else {
                        io::Error::new(io::ErrorKind::ConnectionRefused, reason.to_string())
                    });
                }
                _ => {}
            }
        }
        if connected {
            let rtt = inner.conn.rtt();
            let parts = Some(Box::new(Parts {
                endpoint,
                ch,
                inner,
                udp: Arc::new(udp),
                remote,
                now,
                stats,
            }));
            return Ok(Handshaken { parts, rtt });
        }
        now = Instant::now().max(now);
        if now >= until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let deadline = inner.conn.poll_timeout().map_or(until, |t| t.min(until));
        let wait = deadline
            .saturating_duration_since(now)
            .max(Duration::from_millis(1));
        udp.set_read_timeout(Some(wait))?;
        match udp.recv(&mut rx_buf) {
            Ok(n) => {
                stats.udp_packets_received.fetch_add(1, Relaxed);
                now = Instant::now().max(now);
                tx_buf.clear();
                match endpoint.handle(
                    now,
                    remote,
                    None,
                    None,
                    BytesMut::from(&rx_buf[..n]),
                    &mut tx_buf,
                ) {
                    Some(DatagramEvent::ConnectionEvent(_, ev)) => inner.conn.handle_event(ev),
                    Some(DatagramEvent::Response(t)) => {
                        send_datagram(&udp, &tx_buf[..t.size], &stats);
                    }
                    _ => {}
                }
            }
            Err(e) if ignore_udp_recv_error(&e) => {
                now = Instant::now().max(now);
                if inner.conn.poll_timeout().is_some_and(|t| t <= now) {
                    inner.conn.handle_timeout(now);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 100 Mbit/s bring 200 KB in 16 ms, and Windows has 64 KiB if nobody asks for more.
    #[test]
    fn a_burst_fits_into_the_socket() {
        let udp = open_udp((Ipv4Addr::LOCALHOST, 9).into()).unwrap();
        let size = socket2::SockRef::from(&udp).recv_buffer_size().unwrap();
        assert!(size >= 200_000, "{size}");
    }

    #[test]
    fn transient_udp_recv_errors_are_ignored() {
        for kind in [
            io::ErrorKind::Interrupted,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionReset,
        ] {
            assert!(ignore_udp_recv_error(&io::Error::from(kind)));
        }
        assert!(ignore_udp_recv_error(&io::Error::from_raw_os_error(
            WSAECONNRESET
        )));
        assert!(ignore_udp_recv_error(&io::Error::from_raw_os_error(
            WSAEMSGSIZE
        )));
        assert!(!ignore_udp_recv_error(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }
}
