// SPDX-License-Identifier: MPL-2.0
mod records;
pub(crate) use records::Records;
use std::io::{self, Read};

// A partial record cannot produce plaintext. Limit ciphertext before allocation.
pub(crate) fn read(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 5];
    input.read_exact(&mut header)?;
    let len = u16::from_be_bytes([header[3], header[4]]) as usize;
    if len > 16384 + 2048 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut record = vec![0; 5 + len];
    record[..5].copy_from_slice(&header);
    input.read_exact(&mut record[5..])?;
    Ok(record)
}

// Do not let complete_io consume a prefix of the next record. The receiving
// thread must start on a record boundary even with coalesced session tickets.
use std::io::Write;
use std::net::TcpStream;
pub(crate) struct Handshake<'a> {
    tcp: &'a TcpStream,
    record: io::Cursor<Vec<u8>>,
    until: std::time::Instant,
}
impl<'a> Handshake<'a> {
    #[cfg(all(test, feature = "http2"))]
    pub fn new(tcp: &'a TcpStream) -> Self {
        Self::with_deadline(
            tcp,
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
    }
    pub fn with_deadline(tcp: &'a TcpStream, until: std::time::Instant) -> Self {
        Self {
            tcp,
            until,
            record: io::Cursor::default(),
        }
    }
}
impl Read for Handshake<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if self.record.position() as usize == self.record.get_ref().len() {
            struct Timed<'a>(&'a TcpStream, std::time::Instant);
            impl Read for Timed<'_> {
                fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                    self.0
                        .set_read_timeout(Some(crate::dial::remaining(self.1)?))?;
                    self.0.read(out)
                }
            }
            self.record = io::Cursor::new(read(&mut Timed(self.tcp, self.until))?);
        }
        self.record.read(b)
    }
}
impl Write for Handshake<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.tcp
            .set_write_timeout(Some(crate::dial::remaining(self.until)?))?;
        self.tcp.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// HTTP-D91. rustls writes with `write_vectored`, which is `writev` for a socket. On Linux and Android
/// that raises SIGPIPE when the connection has been closed, and the signal ends a program that does not
/// ignore it, as most in C and C++. `write` asks the kernel for an error instead.
pub(crate) struct Quiet<S>(pub S);
impl<S: Read> Read for Quiet<S> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read(out)
    }
}
// Without a `write_vectored` of its own, each part goes through `write`.
impl<S: Write> Write for Quiet<S> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
pub(crate) fn certificate() -> (rustls::ServerConfig, Vec<u8>) {
    let names = [
        std::net::Ipv4Addr::LOCALHOST.to_string(),
        "localhost".into(),
    ];
    let cert = rcgen::generate_simple_self_signed(names).unwrap();
    let der = cert.cert.der().clone();
    let mut server = rustls::ServerConfig::builder_with_provider(crate::http::tls_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![der.clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
        )
        .unwrap();
    server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    (server, der.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests cannot see the signal, because Rust's own programs ignore it.
    #[test]
    fn a_closed_connection_raises_no_signal() {
        struct Socket(Vec<u8>);
        impl Write for Socket {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn write_vectored(&mut self, _: &[io::IoSlice<'_>]) -> io::Result<usize> {
                panic!("writev raises SIGPIPE")
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let config = rustls::ClientConfig::builder_with_provider(crate::http::tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let name = "localhost".try_into().unwrap();
        let mut tls = rustls::ClientConnection::new(config.into(), name).unwrap();
        let mut socket = Socket(Vec::new());
        while tls.wants_write() {
            assert!(tls.write_tls(&mut Quiet(&mut socket)).unwrap() > 0);
        }
        // The first record of a handshake.
        assert_eq!(socket.0[0], 22);
    }
}
