// SPDX-License-Identifier: MPL-2.0
//! HTTP-D65. While data keeps coming, let it gather a little before the next read. Otherwise the
//! thread of a connection wakes for every packet.
use std::io;
use std::thread;
use std::time::{Duration, Instant};

/// Then the server or the line has rested.
pub(crate) const PAUSE: Duration = Duration::from_millis(10);
const GATHER: Duration = Duration::from_millis(1);
/// Some systems wake a thread only every 15 ms. After so many late ones in a row data is taken as it
/// comes for a while, or a skip would have to wait for that as well. It may only have been a busy
/// moment.
const LATE: u8 = 3;
const RECOVERY: Duration = Duration::from_secs(30);

pub(crate) struct Flow {
    /// So much is read as it comes.
    fresh: usize,
    /// So much has come since the last pause.
    flowing: usize,
    /// The last read took all there was, without waiting for it.
    dense: bool,
    /// So many of the last pauses took far too long.
    late: u8,
    /// No pauses before that.
    until: Option<Instant>,
}

impl Flow {
    pub fn new(fresh: usize) -> Self {
        Self {
            fresh,
            flowing: 0,
            dense: false,
            late: 0,
            until: None,
        }
    }

    /// Reads once, up to `room` bytes, and lets data gather before that where it is worth it.
    /// `patient`: nobody waits for these bytes.
    pub fn read(
        &mut self,
        patient: bool,
        room: usize,
        read: impl FnOnce() -> io::Result<usize>,
    ) -> io::Result<usize> {
        let mut start = Instant::now();
        if patient && self.gathers(start) {
            thread::sleep(GATHER);
            let end = Instant::now();
            self.slept(end - start, end);
            start = end;
        }
        let n = read()?;
        self.took(n, room, start.elapsed());
        Ok(n)
    }

    fn gathers(&self, now: Instant) -> bool {
        self.dense && self.flowing >= self.fresh && self.until.is_none_or(|t| now >= t)
    }

    fn slept(&mut self, took: Duration, now: Instant) {
        self.late = if took > 5 * GATHER { self.late + 1 } else { 0 };
        if self.late == LATE {
            (self.late, self.until) = (0, Some(now + RECOVERY));
        }
    }

    fn took(&mut self, n: usize, room: usize, waited: Duration) {
        self.dense = waited < GATHER && n < room;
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

    const FRESH: usize = 256 << 10;
    const SOON: Duration = Duration::from_micros(100);

    fn flowing() -> Flow {
        let mut f = Flow::new(FRESH);
        for _ in 0..FRESH / 1024 {
            assert!(!f.gathers(Instant::now()));
            f.took(1024, 4096, SOON);
        }
        f
    }

    #[test]
    fn gathers_only_while_data_flows() {
        assert!(flowing().gathers(Instant::now()));
        // A slow line, a pause, a full buffer and a rest.
        let mut f = flowing();
        f.took(1024, 4096, GATHER);
        assert!(!f.gathers(Instant::now()));
        f.took(1024, 4096, SOON);
        assert!(f.gathers(Instant::now()));
        f.took(1024, 4096, PAUSE);
        f.took(1024, 4096, SOON);
        assert!(!f.gathers(Instant::now()));
        let mut f = flowing();
        f.took(4096, 4096, SOON);
        assert!(!f.gathers(Instant::now()));
        let mut f = flowing();
        f.rested();
        assert!(!f.gathers(Instant::now()));
    }

    #[test]
    fn no_pause_while_somebody_waits() {
        let read = |may_wait| {
            let (mut f, start) = (flowing(), Instant::now());
            f.read(may_wait, 4096, || Ok(1)).unwrap();
            start.elapsed()
        };
        assert!(read(true) >= GATHER);
        // On a busy machine something else can take the time.
        let hurried = (0..50).map(|_| read(false)).min().unwrap();
        assert!(hurried < GATHER, "{hurried:?}");
    }

    #[test]
    fn no_gathering_for_a_while_where_pauses_take_too_long() {
        let mut f = flowing();
        let now = Instant::now();
        for _ in 0..2 {
            for ms in [15, 16, 1, 15, 15, 15] {
                assert!(f.gathers(now));
                f.slept(Duration::from_millis(ms), now);
            }
            assert!(!f.gathers(now));
            assert!(!f.gathers(now + RECOVERY - GATHER));
            assert!(f.gathers(now + RECOVERY));
            f.until = None;
        }
    }
}
