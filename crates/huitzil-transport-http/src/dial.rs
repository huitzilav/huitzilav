// SPDX-License-Identifier: MPL-2.0
//! HTTP-D66. One deadline for every address and the following handshake.
use std::io;
use std::net::SocketAddr;
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use std::collections::VecDeque;
use std::net::TcpStream;
const GAP: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(crate) struct Dialer(Mutex<VecDeque<(String, SocketAddr)>>);

impl Dialer {
    fn order(&self, host: &str, port: u16, addresses: &[SocketAddr]) -> Vec<SocketAddr> {
        let mut result = Vec::with_capacity(8);
        let recent = self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|(h, a)| h == host && a.port() == port)
            .map(|(_, a)| *a);
        if let Some(addr) = recent.filter(|a| addresses.contains(a)) {
            result.push(addr);
        }
        let mut v6 = addresses.first().is_some_and(SocketAddr::is_ipv6);
        while result.len() < 8 {
            let mut available = addresses.iter().copied().filter(|a| !result.contains(a));
            let Some(a) = available
                .clone()
                .find(|a| a.is_ipv6() == v6)
                .or_else(|| available.next())
            else {
                break;
            };
            result.push(a);
            v6 = !a.is_ipv6();
        }
        result
    }
    fn remember(&self, host: &str, addr: SocketAddr) {
        let mut list = self.0.lock().unwrap();
        list.retain(|(h, a)| h != host || a.port() != addr.port());
        list.push_front((host.to_owned(), addr));
        list.truncate(64);
    }
    pub fn connect(
        &self,
        host: &str,
        port: u16,
        addresses: &[SocketAddr],
        until: Instant,
    ) -> io::Result<(TcpStream, Duration)> {
        self.open(host, port, addresses, until, |a, left| {
            TcpStream::connect_timeout(&a, left)
        })
    }
    /// The same race for whatever `connect` opens.
    pub fn open<T: Send + 'static>(
        &self,
        host: &str,
        port: u16,
        addresses: &[SocketAddr],
        until: Instant,
        connect: impl Fn(SocketAddr, Duration) -> io::Result<T> + Send + Clone + 'static,
    ) -> io::Result<(T, Duration)> {
        let order = self.order(host, port, addresses);
        let (opened, addr, took) = race(order, until, connect)?;
        self.remember(host, addr);
        Ok((opened, took))
    }
}
pub(crate) fn remaining(until: Instant) -> io::Result<Duration> {
    until
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

fn race<T: Send + 'static>(
    addresses: Vec<SocketAddr>,
    until: Instant,
    connect: impl Fn(SocketAddr, Duration) -> io::Result<T> + Send + Clone + 'static,
) -> io::Result<(T, SocketAddr, Duration)> {
    let attempt = move |addr| {
        let start = Instant::now();
        let socket = connect(addr, remaining(until)?.min(Duration::from_secs(4)))?;
        remaining(until)?;
        Ok((socket, addr, start.elapsed()))
    };
    let (tx, rx) = mpsc::channel();
    let mut pending = 0;
    let mut index = 0;
    let mut failure = io::ErrorKind::ConnectionRefused.into();
    let mut next = Instant::now();
    let mut round = next;
    loop {
        let left = remaining(until)?;
        if index == addresses.len() {
            if pending == 0 {
                return Err(failure);
            }
            next = next.max(round + Duration::from_secs(1));
            if Instant::now() >= next {
                index = 0;
            }
        }
        if let Some(&addr) = addresses.get(index)
            && (pending == 0 || Instant::now() >= next)
        {
            let now = Instant::now();
            if index == 0 {
                round = now;
            }
            index += 1;
            next = now + GAP;
            let (tx, attempt) = (tx.clone(), attempt.clone());
            // Dropping the receiver on return also drops any late winning sockets.
            match thread::Builder::new()
                .name("hz-http-connect".into())
                .spawn(move || drop(tx.send(attempt(addr))))
            {
                Ok(_) => pending += 1,
                Err(e) => {
                    failure = e;
                    continue;
                }
            }
        }
        let wait = left.min(next.saturating_duration_since(Instant::now()));
        match rx.recv_timeout(wait) {
            Ok(Ok(winner)) => return Ok(winner),
            Ok(Err(e)) => {
                pending -= 1;
                failure = e;
                next = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return Err(failure),
        }
    }
}
#[cfg(test)]
mod tests;
