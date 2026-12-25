// SPDX-License-Identifier: MPL-2.0
//! HTTP-D65, HTTP-D90. While data keeps coming, let it gather a little before the next read. Otherwise
//! the thread of a connection wakes for every packet, and wakes others.
use std::io;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

/// Then the server or the line has rested.
pub(crate) const PAUSE: Duration = Duration::from_millis(10);
const GATHER: Duration = Duration::from_millis(1);
/// The most when nobody needs the data soon, and never more than this part of a round trip.
const LONGEST: Duration = Duration::from_millis(4);
const SHARE: u32 = 8;
/// A pause should bring about this much. A read takes 64 KiB at most.
const GOOD: usize = 48 << 10;
/// After a pause in the data, so much is read as it comes: the first round trips of an answer.
const SOON: usize = 64 << 10;
/// The same while a read waits.
pub(crate) const WAITED: usize = 256 << 10;
/// Some systems wake a thread only every 15 ms. After so many late ones in a row data is taken as it
/// comes for a while, or a skip would have to wait for that as well. It may only have been a busy
/// moment.
const LATE: u8 = 3;
const RECOVERY: Duration = Duration::from_secs(30);

/// How soon somebody needs what a connection brings next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    /// The next bytes may end an answer or begin one.
    Now,
    /// A read may wait for them.
    Waited,
    /// No read waits.
    Soon,
    /// No read waits, and plenty is in hand.
    Later,
}

/// Set by whoever knows the film, read by the thread of the connection.
#[derive(Default)]
pub(crate) struct Needed(AtomicU8);

impl Needed {
    pub fn set(&self, need: Need) {
        self.0.store(need as u8, Relaxed);
    }
    pub fn get(&self) -> Need {
        let all = [Need::Now, Need::Waited, Need::Soon, Need::Later];
        all[self.0.load(Relaxed) as usize]
    }
}

pub(crate) struct Flow {
    /// So much has come since the last pause.
    flowing: usize,
    /// The last read took all there was, without waiting for it.
    dense: bool,
    /// The last read filled its buffer, so there may be more.
    full: bool,
    /// How long to wait when nobody needs the data soon, and the most of it.
    pause: Duration,
    longest: Duration,
    /// So many of the last pauses took far too long.
    late: u8,
    /// No pauses before that.
    until: Option<Instant>,
}

impl Flow {
    pub fn new(rtt: Duration) -> Self {
        Self {
            flowing: 0,
            dense: false,
            full: false,
            pause: GATHER,
            longest: (rtt / SHARE).clamp(GATHER, LONGEST),
            late: 0,
            until: None,
        }
    }

    /// Reads once, up to `room` bytes, and lets data gather before that where it is worth it.
    pub fn read(
        &mut self,
        need: Need,
        room: usize,
        read: impl FnOnce() -> io::Result<usize>,
    ) -> io::Result<usize> {
        let mut start = Instant::now();
        let gathers = self.gathers(need, start);
        if gathers {
            let pause = if need == Need::Later {
                self.pause
            } else {
                GATHER
            };
            thread::sleep(pause);
            let end = Instant::now();
            self.slept(end - start, pause, end);
            start = end;
        }
        let n = read()?;
        if gathers && need == Need::Later {
            self.adapt(n);
        }
        self.took(n, room, start.elapsed());
        Ok(n)
    }

    fn gathers(&self, need: Need, now: Instant) -> bool {
        let worth = match need {
            Need::Now => false,
            Need::Waited => self.dense && self.flowing >= WAITED,
            Need::Soon => self.dense && self.flowing >= SOON,
            Need::Later => !self.full,
        };
        worth && self.until.is_none_or(|t| now >= t)
    }

    fn slept(&mut self, took: Duration, pause: Duration, now: Instant) {
        self.late = if took > pause + 4 * GATHER {
            self.late + 1
        } else {
            0
        };
        if self.late == LATE {
            (self.late, self.until) = (0, Some(now + RECOVERY));
        }
    }

    /// `n` bytes came during a pause.
    fn adapt(&mut self, n: usize) {
        // One pause says little: packets come in bursts.
        let factor = (GOOD as f64 / n.max(1) as f64).clamp(0.5, 2.);
        self.pause = (self.pause.mul_f64(factor)).clamp(GATHER, self.longest);
    }

    fn took(&mut self, n: usize, room: usize, waited: Duration) {
        self.full = n == room;
        self.dense = waited < GATHER && !self.full;
        if waited >= PAUSE {
            self.flowing = 0;
        }
        self.flowing = self.flowing.saturating_add(n);
    }

    /// Nothing was asked for on this connection for a while.
    pub fn rested(&mut self) {
        self.flowing = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: Duration = Duration::from_micros(100);
    const FAR: Duration = Duration::from_millis(100);

    /// After `n` bytes without a pause.
    fn flowing(n: usize) -> Flow {
        let mut f = Flow::new(FAR);
        for _ in 0..n / 1024 {
            f.took(1024, 4096, PACKET);
        }
        f
    }
    fn needs(f: &Flow) -> [bool; 4] {
        [Need::Now, Need::Waited, Need::Soon, Need::Later].map(|n| f.gathers(n, Instant::now()))
    }

    #[test]
    fn the_less_it_is_needed_the_sooner_it_gathers() {
        for (n, expected) in [
            (0, [false, false, false, true]),
            (SOON - 1024, [false, false, false, true]),
            (SOON, [false, false, true, true]),
            (WAITED - 1024, [false, false, true, true]),
            (WAITED, [false, true, true, true]),
        ] {
            assert_eq!(needs(&flowing(n)), expected, "{n}");
        }
    }

    #[test]
    fn gathers_only_while_data_flows() {
        // A slow line, a pause, a full buffer and a rest.
        let mut f = flowing(WAITED);
        f.took(1024, 4096, GATHER);
        assert_eq!(needs(&f), [false, false, false, true]);
        f.took(1024, 4096, PACKET);
        assert_eq!(needs(&f), [false, true, true, true]);
        f.took(1024, 4096, PAUSE);
        f.took(1024, 4096, PACKET);
        assert_eq!(needs(&f), [false, false, false, true]);
        let mut f = flowing(WAITED);
        f.took(4096, 4096, PACKET);
        assert_eq!(needs(&f), [false; 4]);
        let mut f = flowing(WAITED);
        f.rested();
        assert_eq!(needs(&f), [false, false, false, true]);
    }

    #[test]
    fn no_pause_while_the_next_bytes_are_needed() {
        let read = |need| {
            let (mut f, start) = (flowing(WAITED), Instant::now());
            f.read(need, 4096, || Ok(1)).unwrap();
            start.elapsed()
        };
        for need in [Need::Waited, Need::Soon, Need::Later] {
            assert!(read(need) >= GATHER);
        }
        // On a busy machine something else can take the time.
        let hurried = (0..50).map(|_| read(Need::Now)).min().unwrap();
        assert!(hurried < GATHER, "{hurried:?}");
    }

    #[test]
    fn pauses_fit_the_line() {
        for (rtt, longest) in [(0, 1), (8, 1), (16, 2), (32, 4), (300, 4)] {
            let mut f = Flow::new(Duration::from_millis(rtt));
            let mut after = |n, times| {
                (0..times).for_each(|_| f.adapt(n));
                f.pause
            };
            // Little comes in a pause, then the right amount, then more than one read takes well.
            assert_eq!(after(1448, 5), Duration::from_millis(longest), "{rtt}");
            assert_eq!(after(GOOD, 5), Duration::from_millis(longest), "{rtt}");
            assert_eq!(after(GOOD * 5 / 4, 10), GATHER, "{rtt}");
        }
    }

    #[test]
    fn no_gathering_for_a_while_where_pauses_take_too_long() {
        let mut f = flowing(WAITED);
        let now = Instant::now();
        for need in [Need::Soon, Need::Later] {
            for ms in [15, 16, 1, 15, 15, 15] {
                assert!(f.gathers(need, now));
                f.slept(Duration::from_millis(ms), GATHER, now);
            }
            assert!(!f.gathers(need, now));
            assert!(!f.gathers(need, now + RECOVERY - GATHER));
            assert!(f.gathers(need, now + RECOVERY));
            f.until = None;
        }
        // A longer pause is not late.
        for _ in 0..5 {
            f.slept(2 * LONGEST, LONGEST, now);
            assert!(f.gathers(Need::Later, now));
        }
    }
}
