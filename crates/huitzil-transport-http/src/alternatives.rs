// SPDX-License-Identifier: MPL-2.0
//! HTTP-D84. Keep the time of a failure even when the server repeats or withdraws its offer.
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use crate::Http3Server;

mod parts;
#[cfg(feature = "http3")]
pub(crate) use parts::Witness;

const LIMIT: usize = 64;
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(86400);
/// An offer counts no longer than this, whatever the server says.
const MONTH: Duration = Duration::from_secs(30 * 86400);
/// A handshake over QUIC that takes longer doesn't get through.
pub(crate) const PATIENCE: Duration = Duration::from_secs(4);

/// What is known about HTTP/3 on a server right now.
pub(crate) struct Offer {
    pub port: u16,
    /// The last successful handshake, if this offer is confirmed.
    pub handshake: Option<Duration>,
}

impl Offer {
    /// It has worked, and nothing has raised a doubt since.
    pub fn settled(&self) -> bool {
        self.handshake.is_some_and(|took| !took.is_zero())
    }
}

struct Service {
    port: u16,
    until: SystemTime,
    persist: bool,
    handshake: Option<Duration>,
    /// Somebody is finding out whether it works.
    asked: bool,
}

#[derive(Default)]
struct Entry {
    host: String,
    port: u16,
    service: Option<Service>,
    failure: Option<(Instant, Duration)>,
    /// Bytes per second over TCP.
    tcp: Option<f64>,
    /// So many films in a row were clearly slower than that.
    slower: u8,
    /// HTTP/3 is not worth it here until then.
    rests: Option<SystemTime>,
    parts: parts::Parts,
}

impl Entry {
    fn waiting(&self, clock: Instant) -> bool {
        self.failure
            .is_some_and(|(at, wait)| clock.saturating_duration_since(at) < wait)
    }
    fn resting(&self, now: SystemTime) -> bool {
        self.rests.is_some_and(|until| until > now)
    }
}

#[derive(Default)]
pub(crate) struct Alternatives {
    entries: Mutex<Vec<Entry>>,
    /// TCP waits as long as it takes, however busy the machine is that runs the tests.
    #[cfg(test)]
    pub quic_first: std::sync::atomic::AtomicBool,
}

fn position(entries: &[Entry], host: &str, port: u16) -> Option<usize> {
    entries
        .iter()
        .position(|e| e.port == port && e.host == host)
}

// Keep withdrawals too. A later restore must not undo them.
fn touch<'a>(entries: &'a mut Vec<Entry>, host: &str, port: u16) -> &'a mut Entry {
    if let Some(i) = position(entries, host, port) {
        entries[..=i].rotate_right(1);
    } else {
        entries.truncate(LIMIT - 1);
        entries.insert(
            0,
            Entry {
                host: host.into(),
                port,
                ..Default::default()
            },
        );
    }
    &mut entries[0]
}

impl Alternatives {
    fn entries(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every Alt-Svc field of one answer, in order, and its Age in seconds.
    pub fn learn<'a>(
        &self,
        host: &str,
        port: u16,
        values: impl Iterator<Item = &'a [u8]>,
        age: u64,
        now: SystemTime,
    ) {
        let Some(mut service) = parse(values, host, age, now) else {
            return;
        };
        let mut entries = self.entries();
        let entry = touch(&mut entries, host, port);
        if let (Some(old), Some(new)) = (&entry.service, &mut service)
            && old.port == new.port
        {
            (new.handshake, new.asked) = (old.handshake, old.asked);
        }
        entry.service = service;
    }

    /// None if nothing is known, it has expired, or it failed a short while ago.
    pub fn find(&self, host: &str, port: u16, now: SystemTime, clock: Instant) -> Option<Offer> {
        let mut entries = self.entries();
        let i = position(&entries, host, port)?;
        let entry = &entries[i];
        let service = entry.service.as_ref()?;
        if service.until <= now || entry.waiting(clock) || entry.resting(now) {
            return None;
        }
        let offer = Offer {
            port: service.port,
            handshake: service.handshake,
        };
        entries[..=i].rotate_right(1);
        Some(offer)
    }

    /// The port to try if it isn't known yet whether that works. Only one caller gets it, who then
    /// reports `connected` or `failed`.
    pub fn unproven(&self, host: &str, port: u16, now: SystemTime, clock: Instant) -> Option<u16> {
        self.ask(host, port, now, clock, |handshake| handshake.is_none())
    }

    /// The same for parts, also after `doubt`. They make no connections over QUIC until that is settled.
    pub fn unsettled(&self, host: &str, port: u16, now: SystemTime, clock: Instant) -> Option<u16> {
        if !self.allowed(host, port, true, clock) {
            return None;
        }
        self.ask(host, port, now, clock, |handshake| {
            handshake.is_none_or(|took| took.is_zero())
        })
    }

    fn ask(
        &self,
        host: &str,
        port: u16,
        now: SystemTime,
        clock: Instant,
        open: impl Fn(Option<Duration>) -> bool,
    ) -> Option<u16> {
        let mut entries = self.entries();
        let i = position(&entries, host, port)?;
        let entry = &mut entries[i];
        if entry.waiting(clock) || entry.resting(now) {
            return None;
        }
        let service = entry.service.as_mut()?;
        if service.until <= now || !open(service.handshake) || service.asked {
            return None;
        }
        service.asked = true;
        Some(service.port)
    }

    /// Several connections are made at once. One that gets through late says nothing after others
    /// have failed, or about another HTTP/3 port that the server has named since.
    pub fn connected(&self, host: &str, port: u16, http3: u16, took: Duration, clock: Instant) {
        let mut entries = self.entries();
        let entry = touch(&mut entries, host, port);
        if entry.waiting(clock) {
            return;
        }
        if let Some(service) = entry.service.as_mut().filter(|s| s.port == http3) {
            (service.handshake, service.asked) = (Some(took), false);
        }
    }

    /// A connection over QUIC has fallen silent. TCP doesn't wait for the next one, until a
    /// handshake has worked again.
    pub fn doubt(&self, host: &str, port: u16) {
        let mut entries = self.entries();
        let entry = entries
            .iter_mut()
            .find(|e| e.port == port && e.host == host);
        if let Some(took) = entry
            .and_then(|e| e.service.as_mut())
            .and_then(|s| s.handshake.as_mut())
        {
            *took = Duration::ZERO;
        }
    }

    /// Wait an hour after one failure and a day after each further one before a film was fine.
    /// Whoever tried an HTTP/3 port that is no longer the one offered says nothing about this one.
    pub fn failed(&self, host: &str, port: u16, http3: Option<u16>, clock: Instant) {
        let mut entries = self.entries();
        let known = position(&entries, host, port).map(|i| &entries[i]);
        let another = |s: &Service| http3.is_some_and(|tried| tried != s.port);
        if known.is_some_and(|e| e.waiting(clock) || e.service.as_ref().is_some_and(another)) {
            return;
        }
        let entry = touch(&mut entries, host, port);
        let wait = if entry.failure.is_some() { DAY } else { HOUR };
        entry.failure = Some((clock, wait));
        if let Some(service) = &mut entry.service {
            (service.handshake, service.asked) = (None, false);
        }
    }

    /// How fast a film was, in bytes per second. Some networks slow UDP down, and some servers have
    /// little of each answer or connection under way over HTTP/3. So after two films in a row that
    /// reached less than two thirds of what TCP does, HTTP/3 rests for a day. One film says little
    /// where packets get lost.
    pub fn reached(&self, host: &str, port: u16, quic: bool, rate: f64, now: SystemTime) {
        let mut entries = self.entries();
        let Some(i) = position(&entries, host, port) else {
            return;
        };
        let entry = &mut entries[i];
        if !quic {
            entry.tcp = Some(entry.tcp.map_or(rate, |old| (old + rate) / 2.));
        } else if entry.tcp.is_none_or(|tcp| rate * 3. >= tcp * 2.) {
            // A handshake alone doesn't show that it works.
            (entry.slower, entry.failure) = (0, None);
        } else {
            entry.slower += 1;
        }
        if entry.slower >= 2 {
            // After that day one more is enough.
            entry.slower = 1;
            entry.rests = now.checked_add(DAY);
            entry.parts.leave(None);
        }
    }

    /// Only persistent offers carry over. The new network can have different timings.
    pub fn network_changed(&self) {
        self.entries().retain_mut(|entry| {
            (entry.failure, entry.tcp, entry.slower) = (None, None, 0);
            (entry.rests, entry.parts) = (None, Default::default());
            entry.service.as_mut().is_some_and(|service| {
                (service.handshake, service.asked) = (None, false);
                service.persist
            })
        });
    }

    pub fn export(&self, now: SystemTime) -> Vec<Http3Server> {
        self.entries()
            .iter()
            .filter_map(|entry| {
                let service = entry.service.as_ref().filter(|s| s.until > now)?;
                let handshake = service.handshake?;
                Some(Http3Server {
                    host: entry.host.clone(),
                    port: entry.port,
                    http3_port: service.port,
                    until: service.until,
                    persist: service.persist,
                    handshake,
                    // Without it, lists begin over TCP after a restart.
                    tcp_speed: (entry.tcp.filter(|_| !entry.parts.stays_on_tcp()))
                        .map(|rate| rate as u64),
                    slower_films: entry.slower,
                    rests_until: entry.rests.filter(|_| entry.resting(now)),
                })
            })
            .collect()
    }

    pub fn restore(&self, servers: impl IntoIterator<Item = Http3Server>, now: SystemTime) {
        // Saved entries are already newest first. This run's entries are newer still.
        let mut entries = self.entries();
        let capped = |t: SystemTime, most| now.checked_add(most).map_or(t, |cap| cap.min(t));
        for server in servers {
            if entries.len() == LIMIT {
                break;
            }
            if server.host.is_empty()
                || server.port == 0
                || server.http3_port == 0
                || server.until <= now
                || position(&entries, &server.host, server.port).is_some()
            {
                continue;
            }
            entries.push(Entry {
                host: server.host,
                port: server.port,
                service: Some(Service {
                    port: server.http3_port,
                    until: capped(server.until, MONTH),
                    persist: server.persist,
                    handshake: Some(server.handshake.min(PATIENCE)),
                    asked: false,
                }),
                tcp: server.tcp_speed.map(|rate| rate as f64),
                slower: server.slower_films.min(1),
                rests: server.rests_until.map(|t| capped(t, DAY)),
                // Whoever stored a speed over TCP has compared with it, mostly.
                parts: parts::Parts::known(
                    server.tcp_speed.is_some()
                        && server.slower_films == 0
                        && server.rests_until.is_none(),
                ),
                ..Default::default()
            });
        }
    }
}

// Outer None means there was no valid field. A valid list can withdraw an old offer.
fn parse<'a>(
    mut values: impl Iterator<Item = &'a [u8]>,
    host: &str,
    age: u64,
    now: SystemTime,
) -> Option<Option<Service>> {
    let first = values.next()?;
    let mut joined = Vec::new();
    for field in values {
        if joined.is_empty() {
            joined.extend_from_slice(first);
        }
        joined.push(b',');
        joined.extend_from_slice(field);
    }
    let list = if joined.is_empty() { first } else { &joined };
    if ows(list)
        .strip_prefix(b"clear")
        .is_some_and(|rest| ows(rest).is_empty())
    {
        return Some(None);
    }
    let mut quoted = false;
    let mut escaped = false;
    let members = list.split(|&byte| {
        if escaped {
            escaped = false;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if quoted && byte == b'\\' {
            escaped = true;
        }
        byte == b',' && !quoted
    });
    let mut valid = false;
    for bytes in members {
        let Some(member) = member(bytes) else {
            continue;
        };
        valid = true;
        // Keep enough digits to subtract even the largest Age before capping.
        let seconds = member
            .ma
            .saturating_sub(u128::from(age))
            .min(u128::from(MONTH.as_secs())) as u64;
        if seconds > 0
            && let Some(port) = member.http3_port(host)
            && let Some(until) = now.checked_add(Duration::from_secs(seconds))
        {
            return Some(Some(Service {
                port,
                until,
                persist: member.persist,
                handshake: None,
                asked: false,
            }));
        }
    }
    valid.then_some(None)
}

struct Member<'a> {
    protocol: &'a [u8],
    authority: Vec<u8>,
    ma: u128,
    persist: bool,
}

impl Member<'_> {
    fn http3_port(&self, host: &str) -> Option<u16> {
        if !matches!(self.protocol, b"h3" | b"%683" | b"h%33" | b"%68%33") {
            return None;
        }
        let (name, port) = std::str::from_utf8(&self.authority)
            .ok()?
            .rsplit_once(':')?;
        if !name.is_empty() {
            let name = if host.contains(':') {
                name.strip_prefix('[')?.strip_suffix(']')?
            } else {
                name
            };
            if !name.eq_ignore_ascii_case(host) {
                return None;
            }
        }
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        port.parse().ok().filter(|&n| n != 0)
    }
}

fn ows(input: &[u8]) -> &[u8] {
    let mut rest = input;
    while let [b' ' | b'\t', tail @ ..] = rest {
        rest = tail;
    }
    rest
}

fn token<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let n = input
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(&b))
        .count();
    let (value, rest) = input.split_at(n);
    *input = rest;
    (n != 0).then_some(value)
}

// Unescape quoted pairs before interpreting the authority or a parameter.
fn quoted(input: &mut &[u8]) -> Option<Vec<u8>> {
    let mut rest = input.strip_prefix(b"\"")?;
    let mut out = Vec::new();
    loop {
        let (&byte, next) = rest.split_first()?;
        rest = next;
        let byte = match byte {
            b'"' => {
                *input = rest;
                return Some(out);
            }
            b'\\' => {
                let (&escaped, next) = rest.split_first()?;
                rest = next;
                escaped
            }
            b => b,
        };
        if byte != b'\t' && byte.is_ascii_control() {
            return None;
        }
        out.push(byte);
    }
}

fn decimal(bytes: &[u8]) -> Option<u128> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(bytes.iter().fold(0u128, |n, b| {
        n.saturating_mul(10).saturating_add(u128::from(b - b'0'))
    }))
}

fn member(input: &[u8]) -> Option<Member<'_>> {
    let mut rest = ows(input);
    let protocol = token(&mut rest)?;
    rest = rest.strip_prefix(b"=")?;
    let authority = quoted(&mut rest)?;
    let mut ma = None;
    let mut persist = None;
    while !ows(rest).is_empty() {
        rest = ows(ows(rest).strip_prefix(b";")?);
        let name = token(&mut rest)?;
        rest = rest.strip_prefix(b"=")?;
        let unescaped;
        let value = if rest.starts_with(b"\"") {
            unescaped = quoted(&mut rest)?;
            &unescaped[..]
        } else {
            token(&mut rest)?
        };
        if ma.is_none() && name.eq_ignore_ascii_case(b"ma") {
            ma = Some(decimal(value)?);
        } else if persist.is_none() && name.eq_ignore_ascii_case(b"persist") {
            persist = Some(value == b"1");
        }
    }
    Some(Member {
        protocol,
        authority,
        ma: ma.unwrap_or(u128::from(DAY.as_secs())),
        persist: persist.unwrap_or(false),
    })
}

#[cfg(test)]
mod tests;
