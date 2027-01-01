// SPDX-License-Identifier: MPL-2.0
//! HTTP-D119. How fast parts come from a server, over TCP and over QUIC. A film compares the two when it ends
//! (HTTP-D86). For a list that is too late: each segment is one answer, and if the server holds every answer back,
//! what was loaded ahead is soon used up.
use super::{Alternatives, DAY, Entry, MutexGuard, Offer, position};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime};

/// Round trips in one measurement.
const ROUNDS: usize = 10;
/// So many in a row count, the best ones: behind a lost packet nothing arrives for a while.
const BEST: usize = 5;
/// Shorter rounds would say more about the threads than about the line.
const SHORTEST: Duration = Duration::from_millis(10);
/// A measurement begins with more than the small packets that belong to no answer.
const BEGIN: u64 = 1 << 10;
/// TCP brings this much before HTTP/3 is tried on a server that nothing is known about.
const FIRST: u64 = 1 << 20;
/// What TCP did longer ago says little about the line now.
const FRESH: Duration = Duration::from_secs(60);
/// So many measurements in a row have to be slow, and so many after a good one: lost packets make some slow.
const SLOW: (u8, u8) = (2, 8);
/// A single slow connection can have other reasons, so there is a second try after this time.
const PAUSE: Duration = Duration::from_secs(60);
/// Less than this says nothing about the speed.
const SHORT: u64 = 256 << 10;
/// With less to come it isn't worth asking for the rest over TCP, in bytes and in round trips.
const REST: (u64, u32) = (1 << 20, 16);
/// An answer trickles if for so many round trips, and for so long, less than `LITTLE` comes (HTTP-D121). After an
/// outage a connection is faster again by then.
const TRICKLE: (u32, Duration) = (8, Duration::from_millis(200));
/// In bytes. It also has to be less than a 16th of what TCP brings in that time, or the line is that slow.
const LITTLE: f64 = 131_072.;
/// If nothing at all comes for so many round trips, the line is down.
const SILENT: u32 = 4;

/// Bytes that a connection has received. Those of answers that wait for room here count too, and those of
/// answers that nobody wants any more: they take their share of the line.
struct Count {
    received: Arc<AtomicU64>,
    seen: u64,
    quic: bool,
}

/// Over TCP and over QUIC.
type Bytes = [u64; 2];

/// What has come since a moment.
struct Span {
    start: Instant,
    bytes: Bytes,
    /// Another answer was there too, over TCP or on a connection that was left.
    other: bool,
}

impl Span {
    /// `None` if it says nothing about either: the answer over TCP may still have waited for its server.
    fn quic(&self) -> Option<bool> {
        let [tcp, quic] = self.bytes;
        // Every connection also carries a little that belongs to no answer.
        let quic = tcp * 16 <= tcp + quic;
        (!quic || !self.other).then_some(quic)
    }
}

/// What comes while an answer over QUIC has no room here and another one has.
struct Trickle {
    since: Instant,
    last: Instant,
    bytes: u64,
}

/// Of one server.
#[derive(Default)]
pub(super) struct Parts {
    /// Connections that parts have used.
    counts: Vec<Count>,
    /// Answers that are coming and have room here, first all but those over QUIC that count.
    running: [u32; 2],
    /// Answers over QUIC that have no room here.
    full: u32,
    trickle: Option<Trickle>,
    round: Duration,
    /// Since the first of them was asked for.
    all: Option<Span>,
    /// This measurement, and what all the connections brought together in each round trip of it.
    span: Option<Span>,
    rounds: [u64; ROUNDS],
    /// Over TCP, since HTTP/3 had to wait for it.
    brought: u64,
    /// Bytes per second over TCP, and when that was.
    speed: Option<(f64, Instant)>,
    /// What TCP does at least. Its answers were over too soon for a measurement.
    least: Option<(f64, Instant)>,
    /// Bytes per second over QUIC.
    quic: f64,
    /// When that was found too slow: an answer with more than so many bytes to come is here sooner over TCP.
    most: u64,
    /// So many measurements in a row were clearly slower over QUIC, without getting faster.
    slower: u8,
    /// So many are enough.
    enough: u8,
    /// HTTP/3 was fast enough.
    good: bool,
    /// When it was found too slow. What is under way leaves the connections from before.
    left: Option<Instant>,
    /// Lists use TCP until then. They need two answers at once, and over QUIC those come one after the other there
    /// (HTTP-D120), or one that has no room here holds up the other (HTTP-D121).
    in_turn: Option<Instant>,
}

struct Measured {
    /// Bytes per second.
    rate: f64,
    quic: bool,
    /// Over all the round trips. Otherwise it is the least that it can do.
    whole: bool,
}

impl Parts {
    /// What came since the last time.
    fn news(&mut self) -> Bytes {
        let mut news = [0; 2];
        self.counts.retain_mut(|c| {
            let all = c.received.load(Relaxed);
            news[usize::from(c.quic)] += all - std::mem::replace(&mut c.seen, all);
            // The connection is gone.
            Arc::strong_count(&c.received) > 1
        });
        self.brought += news[0];
        if let Some(Span { bytes, .. }) = &mut self.all {
            *bytes = [bytes[0] + news[0], bytes[1] + news[1]];
        }
        if let Some(t) = &mut self.trickle {
            t.bytes += news[0] + news[1];
        }
        news
    }

    fn since(&self, start: Instant) -> Span {
        Span {
            start,
            bytes: [0; 2],
            other: self.running[0] > 0,
        }
    }

    /// `None` as long as a measurement goes on.
    fn add(&mut self, news: Bytes, clock: Instant) -> Option<Measured> {
        let bytes = news[0] + news[1];
        let took = |s: &Span| clock.saturating_duration_since(s.start).as_nanos();
        let round = self.round.as_nanos().max(1);
        let mut at = self.span.as_ref().map(|s| (took(s) / round) as usize);
        let mut measured = None;
        if at.is_none_or(|at| at >= ROUNDS) {
            // After a long silence it would say nothing.
            let span = self.span.take().filter(|_| at < Some(2 * ROUNDS));
            if let Some(quic) = span.and_then(|s| s.quic()) {
                let best = self.rounds.windows(BEST).map(|r| r.iter().sum::<u64>());
                let took = self.round * BEST as u32;
                measured = Some(Measured {
                    rate: best.max().unwrap_or_default() as f64 / took.as_secs_f64(),
                    quic,
                    whole: true,
                });
            }
            self.rounds = [0; ROUNDS];
            self.span = (bytes >= BEGIN).then(|| self.since(clock));
            at = Some(0);
        }
        self.rounds[at?] += bytes;
        let sum = &mut self.span.as_mut()?.bytes;
        *sum = [sum[0] + news[0], sum[1] + news[1]];
        measured
    }

    /// Some of an answer over QUIC has come. Returns bytes per second if it trickles. `tcp`: what TCP brings.
    fn trickles(&mut self, tcp: f64, clock: Instant) -> Option<f64> {
        let enough = (self.round * TRICKLE.0).max(TRICKLE.1);
        let silent = (self.round * SILENT).max(TRICKLE.1 / 2);
        let little = LITTLE.min(tcp * enough.as_secs_f64() / 16.);
        let since = |at| clock.saturating_duration_since(at);
        self.trickle
            .take_if(|t| since(t.last) > silent || t.bytes as f64 > little);
        if self.full == 0 {
            return None;
        }
        let t = self.trickle.get_or_insert(Trickle {
            since: clock,
            last: clock,
            bytes: 0,
        });
        t.last = clock;
        let took = since(t.since);
        (took >= enough).then(|| t.bytes as f64 / took.as_secs_f64())
    }

    /// An answer with more to come than that is here sooner over TCP. `quic`: bytes per second of each.
    fn worth_it(&self, quic: f64) -> u64 {
        (quic * (self.round * REST.1).as_secs_f64()) as u64
    }

    /// Nothing is coming any more.
    fn end(&mut self, clock: Instant) -> Option<Measured> {
        self.span = None;
        let all = self.all.take()?;
        let took = clock.saturating_duration_since(all.start).max(SHORTEST);
        let bytes = all.bytes[0] + all.bytes[1];
        Some(Measured {
            rate: bytes as f64 / took.as_secs_f64(),
            quic: all.quic().filter(|_| bytes >= SHORT)?,
            whole: false,
        })
    }

    /// TCP has to go first again.
    pub fn leave(&mut self, clock: Option<Instant>) {
        (self.slower, self.enough) = (0, SLOW.0);
        (self.brought, self.good) = (0, false);
        if clock.is_some() {
            self.left = clock;
            let [other, quic] = self.running;
            self.most = REST
                .0
                .max(self.worth_it(self.quic / f64::from(quic.max(1))));
            self.running = [other + quic, 0];
            for span in [&mut self.all, &mut self.span].into_iter().flatten() {
                span.other = true;
            }
        }
    }

    /// Lists leave QUIC, and with them each answer that has more than `most` to come.
    fn turns(&mut self, most: u64, clock: Instant) {
        self.leave(Some(clock));
        self.most = most;
        // Once can be bad luck. Both reasons may also show shortly after each other.
        let pause = match self.in_turn {
            Some(until) if clock < until => return,
            Some(_) => DAY,
            None => PAUSE,
        };
        self.in_turn = Some(clock + pause);
    }

    pub fn stays_on_tcp(&self) -> bool {
        self.in_turn.is_some() && !self.good
    }

    /// What answers on a connection say after it was left is known already.
    fn counts(&self, made: Instant) -> bool {
        self.left.is_none_or(|at| made > at)
    }

    /// From what the app has stored.
    pub fn known(good: bool) -> Self {
        Self {
            good,
            ..Default::default()
        }
    }
}

impl Entry {
    fn measured(&mut self, m: Measured, now: SystemTime, clock: Instant) {
        let resting = self.resting(now);
        let parts = &mut self.parts;
        let recent = |known: Option<(f64, Instant)>| {
            let fresh = |at| clock.saturating_duration_since(at) < FRESH;
            known.filter(|&(_, at)| fresh(at)).map(|(rate, _)| rate)
        };
        if !m.quic {
            if m.whole {
                let rate = recent(parts.speed).map_or(m.rate, |old| (old + m.rate) / 2.);
                parts.speed = Some((rate, clock));
            } else {
                parts.least = Some((m.rate, clock));
            }
            return;
        }
        // What is still under way then has been found slow already.
        if resting {
            return;
        }
        let slow = |tcp: f64| m.rate * 3. < tcp * 2.;
        let speed = parts.speed.map(|(rate, _)| rate).or(self.tcp);
        let least = parts.least.map(|(rate, _)| rate);
        if !speed.is_some_and(slow) && !least.is_some_and(slow) {
            parts.slower = 0;
            // The least that TCP can do doesn't show that HTTP/3 is as good.
            if let Some(speed) = speed {
                self.tcp.get_or_insert(speed);
                (self.slower, self.failure) = (0, None);
                (parts.good, parts.enough) = (true, SLOW.1);
            }
            return;
        }
        if !m.whole {
            return;
        }
        // A new connection on a full line can take seconds until it has its share.
        let faster = parts.slower > 0 && m.rate > parts.quic * 1.1;
        parts.quic = m.rate;
        parts.slower += u8::from(!faster);
        if parts.slower < parts.enough.max(SLOW.0) {
            return;
        }
        // If TCP was measured long ago, it may be the line that is slow now, and TCP shows that first.
        if recent(parts.speed).is_some_and(slow) || recent(parts.least).is_some_and(slow) {
            self.rests = now.checked_add(if self.slower > 0 { DAY } else { PAUSE });
            self.slower = self.slower.max(1);
        }
        parts.leave(Some(clock));
    }
}

impl Alternatives {
    /// Like `find`, for a part. `later`: playback only gets to it after some seconds.
    pub fn for_part(
        &self,
        host: &str,
        port: u16,
        later: bool,
        now: SystemTime,
        clock: Instant,
    ) -> Option<Offer> {
        let offer = self.find(host, port, now, clock)?;
        self.allowed(host, port, later, clock).then_some(offer)
    }

    /// Whether a part may use HTTP/3. Where nothing is known, or where it was too slow, TCP goes first, and
    /// then only a part may try it that playback gets to later.
    pub(super) fn allowed(&self, host: &str, port: u16, later: bool, clock: Instant) -> bool {
        let entries = self.entries();
        position(&entries, host, port).is_some_and(|i| {
            let parts = &entries[i].parts;
            parts.in_turn.is_none_or(|until| clock >= until)
                && (parts.good || (later && parts.brought >= FIRST))
        })
    }

    /// Parts use TCP for a while. What is under way isn't slow, so it stays where it is.
    pub fn answers_in_turn(&self, host: &str, port: u16, clock: Instant) {
        let mut entries = self.entries();
        if let Some(i) = position(&entries, host, port) {
            entries[i].parts.turns(u64::MAX, clock);
        }
    }

    /// HTTP/3 was measured there.
    #[cfg(test)]
    pub fn fast_enough(&self, host: &str, port: u16) {
        let mut entries = self.entries();
        let i = position(&entries, host, port).unwrap();
        (entries[i].parts.good, entries[i].parts.enough) = (true, SLOW.1);
    }

    /// No server rests any more.
    #[cfg(test)]
    pub fn rested(&self) {
        self.entries().iter_mut().for_each(|e| e.rests = None);
    }

    /// Whether a connection over QUIC that was made at this time was found too slow.
    pub fn outdated(&self, host: &str, port: u16, made: Instant) -> bool {
        let entries = self.entries();
        position(&entries, host, port).is_some_and(|i| !entries[i].parts.counts(made))
    }
}

/// Tells how one answer comes along.
pub(crate) struct Witness {
    known: Arc<Alternatives>,
    host: String,
    port: u16,
    /// What its connection has received.
    received: Arc<AtomicU64>,
    /// If that is over QUIC, when it was made.
    quic: Option<Instant>,
    round: Duration,
    /// It is among those that are running.
    counted: bool,
    /// It is among those that have no room.
    full: bool,
    /// When it was asked for, and what the connection had received by then. An answer can be here as a whole
    /// before anybody looks at its head.
    asked: Option<(Instant, u64)>,
    reported: Instant,
}

impl Witness {
    /// When the request goes out.
    pub fn new(
        known: &Arc<Alternatives>,
        (host, port): (&str, u16),
        (received, quic): (Arc<AtomicU64>, Option<Instant>),
        rtt: Duration,
        clock: Instant,
    ) -> Self {
        Self {
            known: known.clone(),
            host: host.into(),
            port,
            quic,
            round: rtt.max(SHORTEST),
            counted: false,
            full: false,
            asked: Some((clock, received.load(Relaxed))),
            received,
            reported: clock,
        }
    }

    fn entry<'a>(&self, entries: &'a mut MutexGuard<'_, Vec<Entry>>) -> Option<&'a mut Entry> {
        let i = position(entries, &self.host, self.port)?;
        entries.get_mut(i)
    }

    /// Whether there is room here for more of it.
    pub fn room(&mut self, room: bool, clock: Instant) {
        self.runs(room, clock);
        self.fills(!room);
    }

    /// How long ago the request went out, and what its connection has received since. Only before the first `runs`.
    pub fn since_asked(&self, clock: Instant) -> Option<(Duration, u64)> {
        let (asked, before) = self.asked?;
        let took = clock.saturating_duration_since(asked);
        Some((took, self.received.load(Relaxed) - before))
    }

    fn fills(&mut self, full: bool) {
        if self.quic.is_none() || self.full == full {
            return;
        }
        self.full = full;
        if let Some(entry) = self.entry(&mut self.known.entries()) {
            let all = &mut entry.parts.full;
            *all = all.saturating_add_signed(if full { 1 } else { -1 });
        }
    }

    /// It is coming, or nothing more comes for now: there is no room here, or it is over.
    pub fn runs(&mut self, runs: bool, clock: Instant) {
        if runs == self.counted {
            return;
        }
        if !runs {
            self.report(clock);
        }
        let now = (clock, self.received.load(Relaxed));
        let (asked, before) = self.asked.take().unwrap_or(now);
        let mut entries = self.known.entries();
        let Some(entry) = self.entry(&mut entries) else {
            return;
        };
        let parts = &mut entry.parts;
        parts.trickle = None;
        let kind = usize::from(self.quic.is_some_and(|made| parts.counts(made)));
        if runs {
            let first = parts.running == [0; 2];
            parts.running[kind] += 1;
            if first {
                // What came in between belongs to no answer.
                parts.counts.iter_mut().for_each(|c| {
                    let same = Arc::ptr_eq(&c.received, &self.received);
                    c.seen = if same {
                        before.max(c.seen)
                    } else {
                        c.received.load(Relaxed)
                    };
                });
                (parts.round, parts.span) = (self.round, None);
                parts.all = Some(parts.since(asked));
            }
            for span in [&mut parts.all, &mut parts.span].into_iter().flatten() {
                span.other |= kind == 0;
            }
            let same = |c: &Count| Arc::ptr_eq(&c.received, &self.received);
            if !parts.counts.iter().any(same) {
                parts.counts.push(Count {
                    received: self.received.clone(),
                    seen: before,
                    quic: self.quic.is_some(),
                });
            }
            // How long these bytes took isn't known, so they are no part of the first round trip.
            if first {
                parts.news();
            }
        } else {
            parts.running[kind] = parts.running[kind].saturating_sub(1);
            if parts.running == [0; 2]
                && let Some(m) = parts.end(clock)
            {
                entry.measured(m, SystemTime::now(), clock);
            }
        }
        drop(entries);
        self.counted = runs;
    }

    /// Some of it has come. If HTTP/3 is too slow here, an answer with more than so many bytes to come is here
    /// sooner over TCP.
    pub fn arrived(&mut self, clock: Instant) -> Option<u64> {
        // Often enough to tell the round trips apart.
        if clock.saturating_duration_since(self.reported) < self.round / 4 {
            return None;
        }
        self.report(clock)
    }

    fn report(&mut self, clock: Instant) -> Option<u64> {
        self.reported = clock;
        let mut entries = self.known.entries();
        let entry = self.entry(&mut entries).filter(|_| self.counted)?;
        let now = SystemTime::now();
        let news = entry.parts.news();
        if let Some(m) = entry.parts.add(news, clock) {
            entry.measured(m, now, clock);
        }
        if entry.resting(now) {
            entry.parts.brought = 0;
        }
        let parts = &mut entry.parts;
        let tcp = parts.speed.or(parts.least).map(|(rate, _)| rate);
        if self.quic.is_some()
            && let Some(tcp) = tcp.or(entry.tcp)
            && let Some(rate) = parts.trickles(tcp, clock)
        {
            parts.turns(parts.worth_it(rate), clock);
        }
        (!parts.counts(self.quic?)).then_some(parts.most)
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        self.runs(false, Instant::now());
        self.fills(false);
    }
}

#[cfg(test)]
mod tests;
