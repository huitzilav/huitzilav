// SPDX-License-Identifier: MPL-2.0
//! A new connection for a film, before anything was asked on it.
use super::*;

pub(super) enum Dialed {
    Tcp(Arc<Conn>),
    #[cfg(feature = "http3")]
    Quic(crate::h3::Handshaken),
}
pub(super) type Offered = Result<Dialed, Failure>;

impl Dialed {
    /// Over TCP the server chooses the protocol during the TLS handshake.
    pub fn multiplexed(&self) -> bool {
        match self {
            Self::Tcp(c) => c.multiplexed(),
            #[cfg(feature = "http3")]
            Self::Quic(_) => true,
        }
    }
    pub fn into_link(self) -> Result<Link, Failure> {
        match self {
            Self::Tcp(c) => c.into_session(crate::h2::STREAM_WINDOW),
            #[cfg(feature = "http3")]
            Self::Quic(h) => Ok(Link {
                rtt: h.rtt,
                session: Session::H3(crate::h3::Session::start(h)?),
            }),
        }
    }
    /// For HTTP/1.1, if the server speaks nothing else over TCP.
    pub fn classic(self) -> Option<Arc<Conn>> {
        match self {
            Self::Tcp(c) if !c.multiplexed() => Some(c),
            _ => None,
        }
    }
}

/// Over QUIC only if the server is known to offer HTTP/3 and UDP is known to get through.
pub(super) fn negotiate(file: &Arc<File>) -> Offered {
    #[cfg(feature = "http3")]
    if let Some(offer) = file.http3()
        && let Some(handshake) = offer.handshake
    {
        return super::quic::race(file, offer.port, handshake);
    }
    over_tcp(file)
}
pub(super) fn over_tcp(file: &File) -> Offered {
    Conn::connect(&file.target, file, true).map(Dialed::Tcp)
}
