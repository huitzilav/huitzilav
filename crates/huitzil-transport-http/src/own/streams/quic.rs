// SPDX-License-Identifier: MPL-2.0
//! HTTP-D84 and D85. When a film uses HTTP/3, and what happens where UDP doesn't get through.
use super::dialed::{Dialed, Offered, over_tcp};
use super::*;
use crate::alternatives::{Offer, PATIENCE};
use crate::h3::Handshaken;
use std::net::ToSocketAddrs;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::SystemTime;
use ureq::http::HeaderMap;

/// How long TCP waits for QUIC. On a line that hasn't changed, QUIC needs two thirds of it.
const HEAD_START: [Duration; 2] = [Duration::from_millis(25), Duration::from_millis(250)];
/// Less says nothing about how fast a protocol is.
const ENOUGH: u64 = 8 << 20;

impl File {
    fn may_quic(&self) -> bool {
        self.cfg.http3 && self.cfg.http2 && self.target.tls
    }
    /// What this server offers, unless it failed a short while ago.
    pub(in crate::own) fn http3(&self) -> Option<Offer> {
        if !self.may_quic() {
            return None;
        }
        let t = &self.target;
        (self.client.alternatives).find(&t.host, t.port, SystemTime::now(), Instant::now())
    }
    /// Whether the next connections try it.
    pub(in crate::own) fn over_quic(&self) -> bool {
        self.http3().is_some_and(|o| o.handshake.is_some())
    }
    /// Learns from the first answer about a file whether the server has HTTP/3, and finds out
    /// whether UDP gets through while nobody waits for it.
    pub(in crate::own) fn heard(self: &Arc<Self>, headers: &HeaderMap) {
        if !self.may_quic() {
            return;
        }
        let t = &self.target;
        let values = headers.get_all("alt-svc").iter().map(|v| v.as_bytes());
        let age = headers
            .get("age")
            .and_then(|v| v.to_str().ok()?.trim().parse().ok());
        let (age, now) = (age.unwrap_or(0), SystemTime::now());
        self.client
            .alternatives
            .learn(&t.host, t.port, values, age, now);
        let port = (self.client.alternatives).unproven(&t.host, t.port, now, Instant::now());
        if let Some(port) = port {
            let file = self.clone();
            let started = spawn(move || {
                if connect(&file, port).is_err() {
                    file.http3_failed(Some(port));
                }
            });
            if started.is_err() {
                self.http3_failed(Some(port));
            }
        }
    }
    /// At the end of a film that came over one protocol, at so many bytes per second (HTTP-D86).
    pub(in crate::own) fn reached(&self, rate: f64) {
        let all = self.stats.bytes_received.load(Relaxed);
        let quic = self.stats.http3_bytes.load(Relaxed);
        let mixed = quic > all / 10 && quic < all / 10 * 9;
        if !self.may_quic() || all < ENOUGH || mixed {
            return;
        }
        let (t, now) = (&self.target, SystemTime::now());
        let known = &self.client.alternatives;
        known.reached(&t.host, t.port, quic > all / 2, rate, now);
    }
    pub(super) fn quic_in_doubt(&self) {
        let t = &self.target;
        self.client.alternatives.doubt(&t.host, t.port);
    }
    /// No further attempt for a while. TCP still works there. The port is that of a handshake.
    pub(super) fn http3_failed(&self, port: Option<u16>) {
        let t = &self.target;
        self.client
            .alternatives
            .failed(&t.host, t.port, port, Instant::now());
    }
}

fn connect(file: &File, port: u16) -> Result<Handshaken, Failure> {
    #[cfg(any(debug_assertions, feature = "outage"))]
    let _guard = crate::outage::Request::begin(&file.cancel).map_err(|_| Failure::Lost)?;
    let (t, network) = (&file.target, &file.client.network);
    let until = Instant::now() + PATIENCE;
    let addresses: Vec<_> = (t.host.as_str(), port).to_socket_addrs()?.collect();
    let tls = connection::quic_config(network).ok_or(Failure::Lost)?;
    let (name, stats) = (t.host.clone(), file.stats.clone());
    let (quic, took) =
        network
            .dialer
            .open(&t.host, port, &addresses, until, move |addr, left| {
                crate::h3::connect(
                    addr,
                    &name,
                    tls.clone(),
                    Instant::now() + left,
                    stats.clone(),
                    crate::h2::STREAM_WINDOW,
                )
            })?;
    let known = &file.client.alternatives;
    known.connected(&t.host, t.port, port, took, Instant::now());
    Ok(quic)
}

/// Shows whether QUIC failed where TCP works. When neither does, it is the line.
#[derive(Default)]
struct Verdict {
    no_quic: AtomicBool,
    tcp: AtomicBool,
}
impl Verdict {
    /// Called after setting one of them, so whoever comes last sees both.
    fn speak(&self, file: &File, port: u16) {
        if self.no_quic.load(SeqCst) && self.tcp.load(SeqCst) {
            file.http3_failed(Some(port));
        }
    }
}

/// QUIC first, TCP a little later or once QUIC has failed. Whoever is ready first is taken.
pub(super) fn race(file: &Arc<File>, port: u16, handshake: Duration) -> Offered {
    let [least, most] = HEAD_START;
    let head_start = (handshake * 3 / 2).clamp(least, most);
    #[cfg(test)]
    let head_start = match file.client.alternatives.quic_first.load(Relaxed) {
        true => 2 * PATIENCE,
        false => head_start,
    };
    let verdict = Arc::new(Verdict::default());
    let (tx, rx) = mpsc::channel();
    let (f, v, sender) = (file.clone(), verdict.clone(), tx.clone());
    spawn(move || {
        let quic = connect(&f, port);
        if quic.is_err() {
            v.no_quic.store(true, SeqCst);
            v.speak(&f, port);
        }
        drop(sender.send(quic.map(Dialed::Quic).map_err(|_| None)));
    })?;
    // What TCP says about the server counts, not the failed attempt.
    let mut error = Failure::Lost;
    let mut waiting = Some(tx);
    loop {
        let result = match waiting {
            Some(_) => rx.recv_timeout(head_start).ok(),
            None => rx.recv().ok(),
        };
        match result {
            Some(Ok(dialed)) => return Ok(dialed),
            Some(Err(Some(e))) => error = e,
            None if waiting.is_none() => return Err(error),
            _ => {}
        }
        let Some(sender) = waiting.take() else {
            continue;
        };
        let (f, v) = (file.clone(), verdict.clone());
        spawn(move || {
            let tcp = over_tcp(&f);
            if tcp.is_ok() {
                v.tcp.store(true, SeqCst);
                v.speak(&f, port);
            }
            drop(sender.send(tcp.map_err(Some)));
        })?;
    }
}
