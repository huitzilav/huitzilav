// SPDX-License-Identifier: MPL-2.0
//! A part that nobody needs before the one in front of it is here (HTTP-D122).
use crate::http::{CancelInner, StatsInner};
use std::sync::Arc;
use std::sync::atomic::{
    AtomicU8,
    Ordering::{Relaxed, Release},
};
use std::time::{Duration, Instant};

/// Beside what the server needs for an answer.
const MARGIN: Duration = Duration::from_millis(100);
/// Nothing came of the part in front for so long: it has no room here, or the server has nothing to send.
const SILENCE: Duration = Duration::from_millis(500);
/// Its speed is that of the last one to two of these.
const SPAN: Duration = Duration::from_millis(100);
/// The same for whether it is fast enough for the film.
const LONG: Duration = Duration::from_secs(1);
/// On a free line it has to come so many times faster than the film needs. Some servers give a later answer less.
const FREE: f64 = 1.5;
/// If nobody knows. A line that is just fast enough brings a little less now and then.
const UNKNOWN: f64 = 0.9;
/// How often to look at it.
const LOOK: (Duration, Duration) = (Duration::from_millis(10), Duration::from_millis(100));

/// The part in front.
pub(super) struct Behind {
    pub front: Arc<StatsInner>,
    pub size: u64,
    /// So many bytes of it the film needs in a second.
    pub pace: u64,
}

/// What is known about the line of a connection from now on.
#[derive(Default)]
pub(crate) struct Line(AtomicU8);

impl Line {
    #[cfg_attr(not(feature = "http2"), expect(dead_code))]
    pub fn set(&self, busy: Option<bool>) {
        self.0
            .store(busy.map_or(0, |busy| 1 + u8::from(busy)), Relaxed);
    }
    pub fn busy(&self) -> Option<bool> {
        self.0.load(Relaxed).checked_sub(1).map(|busy| busy == 1)
    }
}

impl Behind {
    /// Waits until the part in front is nearly here, or until nobody wants this one any more.
    pub fn wait(&self, cancel: &CancelInner) {
        let needed = Duration::from_micros(self.front.slowest_us.load(Relaxed));
        let came = || self.front.bytes_received.load(Relaxed);
        let busy = || self.front.line.lock().unwrap().as_ref()?.busy();
        let Some(goes) = cancel.part.as_ref().map(|part| &part.goes) else {
            return;
        };
        let mut front = Front::new(Instant::now(), came(), self.size, self.pace);
        while let Some(left) = front.left(Instant::now(), came(), needed, busy())
            && !left.is_zero()
            && cancel.sleep_or_stop((left / 2).clamp(LOOK.0, LOOK.1), Some(goes))
        {}
        goes.store(true, Release);
    }
}

/// How the part in front comes along.
struct Front {
    size: u64,
    pace: u64,
    last: (Instant, u64),
    now: Speed,
    long: Speed,
}

impl Front {
    fn new(now: Instant, came: u64, size: u64, pace: u64) -> Self {
        let speed = |span| Speed {
            span,
            marks: [(now, came); 2],
        };
        Self {
            size,
            pace,
            last: (now, came),
            now: speed(SPAN),
            long: speed(LONG),
        }
    }

    /// How long this part still has time if an answer takes `needed`. `None` if it had better go: the one in front
    /// stands still, or alone it is too slow for the film, and two at once may be faster if the line isn't `busy`.
    /// `None` for that if nobody knows.
    fn left(
        &mut self,
        now: Instant,
        came: u64,
        needed: Duration,
        busy: Option<bool>,
    ) -> Option<Duration> {
        if came != self.last.1 {
            self.last = (now, came);
        } else if now - self.last.0 >= SILENCE + 2 * needed {
            return None;
        }
        if came >= self.size {
            return Some(Duration::ZERO);
        }
        let long = self.long.at(now, came);
        let enough = match busy {
            Some(true) => 0.0,
            Some(false) => FREE * self.pace as f64,
            None => UNKNOWN * self.pace as f64,
        };
        if long.is_some_and(|speed| speed < enough) {
            return None;
        }
        let Some(speed) = self.now.at(now, came).filter(|speed| *speed > 0.0) else {
            return Some(LOOK.0);
        };
        let rest = (self.size - came) as f64 / speed;
        let rest = Duration::try_from_secs_f64(rest).unwrap_or(Duration::MAX);
        Some(rest.saturating_sub(2 * needed + MARGIN))
    }
}

/// Bytes per second over the last one to two spans.
struct Speed {
    span: Duration,
    marks: [(Instant, u64); 2],
}

impl Speed {
    fn at(&mut self, now: Instant, came: u64) -> Option<f64> {
        let (since, from) = self.marks[0];
        if now - self.marks[1].0 >= self.span {
            self.marks = [self.marks[1], (now, came)];
        }
        let time = now - since;
        (time >= self.span).then(|| (came - from) as f64 / time.as_secs_f64())
    }
}

#[cfg(test)]
mod tests;
