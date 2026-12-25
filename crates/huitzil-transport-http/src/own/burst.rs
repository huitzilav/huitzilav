// SPDX-License-Identifier: MPL-2.0
//! What a server that needs time for each request brings between its pauses (HTTP-D69).
use super::*;

/// The averages in `Speed` contain the pauses. Requests sized by them are too short, so there are
/// more pauses. What comes within one round trip of the network shows what is possible.
#[derive(Default)]
pub(super) struct Burst {
    /// What came within the last round trip.
    last: VecDeque<(Instant, u64)>,
    sum: u64,
    /// The most that `sum` was since `noted`, and before that for each round trip in which
    /// something came.
    top: u64,
    tops: VecDeque<u64>,
    noted: Option<Instant>,
    flow: u64,
}
impl Burst {
    /// `rtt` is the round trip of the network, `round` contains the server's own time as well.
    pub fn arrived(&mut self, n: u64, now: Instant, rtt: Duration, round: Duration) {
        self.last.push_back((now, n));
        self.sum += n;
        while let Some(&(t, k)) = self.last.front()
            && now - t > rtt
        {
            self.last.pop_front();
            self.sum -= k;
        }
        if self.noted.is_none_or(|t| now - t >= rtt) {
            if self.noted.replace(now).is_some() {
                self.tops.push_back(std::mem::take(&mut self.top));
            }
            // Ten of the long ones, so that the pause after a skip does not make it forget.
            let keep = 10. * round.as_secs_f64() / rtt.as_secs_f64();
            while self.tops.len() > keep as usize {
                self.tops.pop_front();
            }
            self.flow = self.usual();
        }
        self.top = self.top.max(self.sum);
    }
    /// Three round trips in ten can bring more. What a CDN could not pass on because of a lost
    /// packet comes all at once later, much faster than the server behind it sends.
    fn usual(&self) -> u64 {
        if self.tops.len() < 5 {
            return 0;
        }
        let mut sorted: Vec<u64> = self.tops.iter().copied().collect();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        sorted[sorted.len() * 3 / 10]
    }
    /// How much comes within one round trip while an answer is coming.
    pub fn flow(&self) -> u64 {
        if self.tops.len() < 5 {
            return self.best();
        }
        self.flow
    }
    /// The most that came within one.
    pub fn best(&self) -> u64 {
        self.tops.iter().copied().fold(self.top, u64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTT: Duration = Duration::from_millis(20);
    const ROUND: Duration = Duration::from_millis(100);

    /// 80 ms of waiting, then so many cells within 10 ms.
    fn answer(b: &mut Burst, t: &mut Instant, cells: u32) {
        *t += ROUND - Duration::from_millis(10);
        for _ in 0..cells {
            *t += Duration::from_millis(10) / cells;
            b.arrived(CELL, *t, RTT, ROUND);
        }
    }

    #[test]
    fn best_round_trip_between_pauses() {
        let mut b = Burst::default();
        let mut t = Instant::now();
        for _ in 0..20 {
            answer(&mut b, &mut t, 5);
            assert_eq!(b.flow(), 5 * CELL);
        }
        // Forgotten after ten long round trips with data.
        for _ in 0..60 {
            t += RTT;
            b.arrived(1000, t, RTT, ROUND);
        }
        assert_eq!(b.flow(), 2000);
    }

    #[test]
    fn what_was_held_up_says_nothing() {
        let mut b = Burst::default();
        let mut t = Instant::now();
        for i in 0..40 {
            answer(&mut b, &mut t, if i % 4 == 3 { 50 } else { 5 });
        }
        assert_eq!(b.flow(), 5 * CELL);
    }
}
