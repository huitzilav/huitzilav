// SPDX-License-Identifier: MPL-2.0
//! HTTP-D67. Only certificate policy may be delegated to the host.
use crate::CertificateCheck;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use std::sync::{Arc, Mutex};

pub(crate) type Cache = Arc<Mutex<Option<Accepted>>>;
pub(crate) struct Accepted {
    host: String,
    chain: Vec<Vec<u8>>,
}
struct Verifier {
    normal: Arc<WebPkiServerVerifier>,
    check: Arc<dyn CertificateCheck>,
    accepted: Cache,
}
impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Verifier")
    }
}
pub(crate) fn verifier(
    roots: RootCertStore,
    check: Arc<dyn CertificateCheck>,
    accepted: Cache,
) -> Option<Arc<dyn ServerCertVerifier>> {
    let normal =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), crate::http::tls_provider())
            .build()
            .ok()?;
    Some(Arc::new(Verifier {
        normal,
        check,
        accepted,
    }))
}
impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let error = match self
            .normal
            .verify_server_cert(leaf, others, name, ocsp, now)
        {
            Ok(valid) => return Ok(valid),
            Err(e) => e,
        };
        let host = name.to_str();
        let chain: Vec<&[u8]> = std::iter::once(leaf)
            .chain(others)
            .map(|c| c.as_ref())
            .collect();
        // Both ALPN configurations share this lock. Parallel handshakes must
        // see the first decision before asking the host again.
        let mut last = self.accepted.lock().unwrap_or_else(|e| e.into_inner());
        if !last
            .as_ref()
            .is_some_and(|a| a.host == host && a.chain == chain)
        {
            if !self.check.accept(&host, &chain) {
                return Err(error);
            }
            *last = Some(Accepted {
                host: host.into_owned(),
                chain: chain.into_iter().map(<[u8]>::to_vec).collect(),
            });
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.normal.verify_tls12_signature(message, cert, sig)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.normal.verify_tls13_signature(message, cert, sig)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.normal.supported_verify_schemes()
    }
}
#[cfg(test)]
pub(crate) mod tests;
