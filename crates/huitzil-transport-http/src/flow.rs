// SPDX-License-Identifier: MPL-2.0
//! How much a server needs to have under way for the line to stay busy (HTTP-D123). Whatever it has beyond that waits
//! in a queue, and everything that is asked for later comes behind it.
use crate::h2::START;
use std::time::{Duration, Instant};

/// The server hears of free room late and then has between two thirds and all of it. Answers also take longer on a busy
/// line than the shortest round trip.
const MARGIN: f64 = 2.0;
/// While every round trip brings more than the one before.
const RISING: f64 = 3.0;
/// For servers and lines that send in bursts, on top of the round trip.
const SLACK: Duration = Duration::from_millis(15);
const LEAST: u32 = 256 << 10;
/// Shorter than that says little about the speed.
const SHORTEST: Duration = Duration::from_millis(10);
/// When to look at the distance for the first time, and how often after that.
const FIRST: Duration = Duration::from_secs(2);
const OFTEN: Duration = Duration::from_secs(10);
/// Beside others, who take our part of the line during each look.
const SELDOM: Duration = Duration::from_secs(30);
/// If a ping takes so many times longer than our own queue explains, or the speed has fallen below this part of the best
/// one, the next look may come so much earlier.
const LONGER: f64 = 1.25;
const FALLEN: f64 = 0.7;
const EARLIER: Duration = Duration::from_secs(9);
/// How much may be under way beside others: more than routers hold back as a rule, and what one look can wait for.
const BESIDE: Duration = Duration::from_secs(3);
/// How often to send a ping while something comes.
const PINGS: Duration = Duration::from_millis(500);
/// The least that is under way during a look.
const LITTLE: u32 = 64 << 10;
/// A look that takes longer is given up.
const LONGEST: Duration = Duration::from_secs(10);

pub(crate) struct Flow {
    /// The round trip without a queue of our own, but with that of others on the same line.
    round: Duration,
    /// The shortest one, or that of the handshake.
    nearest: Duration,
    /// The shortest answer to a ping.
    shortest: Duration,
    /// The distance as far as it is known: that of the handshake until the first look. Something in between may have
    /// answered that.
    distance: Duration,
    /// Since when the speed is being measured, and what had been received by then.
    since: (Instant, u64),
    /// When something last came, and what had been received by then.
    last: (Instant, u64),
    /// Bytes per second.
    speed: f64,
    rising: bool,
    /// The highest speed since the last look.
    best: f64,
    look: Option<Look>,
    /// Others fill the queue of the line. What we have under way then decides how much of the line is ours, and a skip
    /// has to wait behind them in any case.
    crowded: bool,
    /// When the next look is due.
    next: Instant,
    /// When the last ping was sent, and whether another one is due.
    pinged: Instant,
    due: bool,
    /// When the one was sent that isn't answered yet.
    asked: Option<Instant>,
    busy: Option<bool>,
}

/// How far away the server is can only be seen with so little under way that it leaves no queue.
struct Look {
    since: Instant,
    /// What had been received by then.
    before: u64,
    /// What had been received when the ping was sent.
    received: u64,
}

impl Flow {
    pub fn new(way: Duration, now: Instant) -> Self {
        Self {
            round: way,
            nearest: way,
            shortest: Duration::MAX,
            distance: way,
            since: (now, 0),
            last: (now, 0),
            speed: 0.0,
            rising: true,
            best: 0.0,
            look: None,
            crowded: false,
            next: now + FIRST,
            pinged: now,
            due: false,
            asked: None,
            busy: None,
        }
    }

    /// Whether it needs the answer to a ping.
    pub fn asks(&self) -> bool {
        self.look.is_some() || self.due
    }

    /// A ping goes out, for this or for anything else.
    pub fn asked(&mut self, now: Instant) {
        self.asked = Some(now);
    }

    pub fn ping(&mut self, sent: Instant, took: Duration) {
        let now = sent + took;
        (self.pinged, self.due, self.asked) = (sent, false, None);
        // No queue makes it shorter.
        self.round = self.round.min(took);
        self.nearest = self.nearest.min(took);
        self.shortest = self.shortest.min(took);
        self.distance = self.distance.min(took);
        let window = self.window();
        if took > self.late() {
            self.busy = Some(true);
        } else if self.look.is_none() {
            // If nothing came meanwhile, the line had nothing to do.
            let quick = took <= self.distance.mul_f64(LONGER) + SLACK / 3;
            self.busy = (quick && self.last.0 > sent).then_some(false);
        }
        let Some(look) = &mut self.look else {
            // With all of the window under way, and nothing else on the line, it takes as long as the line needs for that.
            let ours = f64::from(window) / self.speed;
            if self.speed > 0.0 && took.as_secs_f64() > LONGER * ours && now + EARLIER >= self.next
            {
                self.look(now);
            }
            return;
        };
        if sent < look.since {
            return;
        }
        let came = self.last.1 - look.received;
        if came > u64::from(window) * 3 / 2 {
            // It still came behind what was under way before.
            look.received = self.last.1;
            return;
        }
        let (time, drained) = (sent - look.since, look.received - look.before);
        // What came meanwhile was in front of the ping as well.
        let without = |speed: f64| {
            let ours = Duration::try_from_secs_f64(came as f64 / speed).unwrap_or(took);
            took.saturating_sub(ours)
        };
        self.distance = self.shortest;
        let alone = self.distance.mul_f64(1.5) + Duration::from_millis(20);
        self.round = took;
        self.crowded = without(self.best) > alone;
        let mut wait = self.wait();
        // Until the ping was sent, what was under way before came as fast as we get it now. Either the line has become
        // that slow, or others have their part of it. Giving way to those costs more, so the next look decides.
        if self.crowded && drained > 0 {
            let speed = drained as f64 / time.as_secs_f64();
            if without(speed) <= alone {
                (self.speed, wait) = (speed, OFTEN);
            }
        }
        self.seen(now, wait);
    }

    fn look(&mut self, now: Instant) {
        self.look = Some(Look {
            since: now,
            before: self.last.1,
            received: self.last.1,
        });
    }

    fn wait(&self) -> Duration {
        if self.crowded { SELDOM } else { OFTEN }
    }

    fn seen(&mut self, now: Instant, wait: Duration) {
        (self.look, self.next, self.best) = (None, now + wait, self.speed);
        self.since = (now, self.last.1);
    }

    fn late(&self) -> Duration {
        self.distance.mul_f64(LONGER) + SLACK
    }

    /// Whether something waits in the queue of the line, as far as a ping has told, or one that should be back by now.
    /// More answers at once would not bring more then.
    pub fn busy(&self, now: Instant) -> Option<bool> {
        let late = |sent| now.saturating_duration_since(sent) > self.late();
        if self.asked.is_some_and(late) {
            return Some(true);
        }
        self.busy
    }

    /// `received` is everything up to now. `full`: an answer has no room here, so the line could bring more.
    pub fn arrived(&mut self, now: Instant, received: u64, full: bool) {
        if let Some(look) = &self.look {
            self.last = (now, received);
            let (time, came) = (now - look.since, received - look.before);
            if time > LONGEST {
                // That much was still on its way. The line brings us no more than what came, and in doubt others have
                // the rest.
                self.speed = self.speed.min(came as f64 / time.as_secs_f64());
                self.crowded = true;
                self.seen(now, self.wait());
            }
            return;
        }
        if received == self.last.1 {
            return;
        }
        let step = self.round.max(SHORTEST);
        if now - self.last.0 > 2 * step {
            // There was nothing to bring, and this is the beginning of something new.
            self.since = (now, received);
        }
        self.last = (now, received);
        self.due = now.saturating_duration_since(self.pinged) >= PINGS;
        let time = now - self.since.0;
        if time < step {
            return;
        }
        let speed = (received - self.since.1) as f64 / time.as_secs_f64();
        self.rising = speed > 1.2 * self.speed;
        // Beside others less under way would mean less speed, and that again less under way.
        let lower = if full || self.crowded {
            1.0
        } else {
            15.0 / 16.0
        };
        self.speed = speed.max(self.speed * lower);
        self.since = (now, received);
        self.best = self.best.max(self.speed);
        let fallen = self.speed < FALLEN * self.best;
        if now >= self.next || (fallen && now + EARLIER >= self.next) {
            self.look(now);
        }
    }

    /// For all answers together, without what waits here for its reader.
    pub fn window(&self) -> u32 {
        if self.speed == 0.0 {
            return START;
        }
        if self.look.is_some() {
            return ((self.speed * self.nearest.as_secs_f64() / 2.0) as u32).max(LITTLE);
        }
        let time = if self.crowded {
            BESIDE.as_secs_f64()
        } else {
            let margin = if self.rising { RISING } else { MARGIN };
            margin * (self.round + SLACK).as_secs_f64()
        };
        ((time * self.speed) as u32).max(LEAST)
    }
}

#[cfg(test)]
mod tests;
