// SPDX-License-Identifier: MPL-2.0
//! What pauses between answers mean (HTTP-D69): the server's own time, or a way that got longer.
use super::*;

/// The way may have got longer.
pub(super) struct Guess {
    /// The round trip of the network and the pauses before.
    rtt: Duration,
    pause: Duration,
    /// The pauses since.
    count: u32,
}

impl State {
    /// An answer began `pause` after the end of the one before it, although its request had been at
    /// the server by then.
    pub(super) fn paused(&mut self, pause: Duration, now: Instant) {
        self.thinks.push_back(pause);
        if self.thinks.len() > 6 {
            self.thinks.pop_front();
        }
        if self.thinks.len() < 6 || self.speed.slow || self.solo {
            return;
        }
        let pause = self.thinks.iter().min().copied().unwrap_or_default();
        // On a way that got longer too little is under way, and then there are pauses as well. So
        // when all answers come late, more is asked for at first, which ends such pauses. The
        // server's only get shorter, because it works on the next answer while the last one is
        // still on its way. That hides a part of its time, so only a whole answer shows how much.
        if let Some(g) = &mut self.guess {
            g.count += 1;
            if g.count == 6 {
                if pause >= g.pause / 4 {
                    self.speed.think = self.speed.round.saturating_sub(g.rtt);
                    self.thinks.clear();
                }
                self.guess = None;
            }
        } else if self.slow()
            && let Some(round) = self.speed.delay()
        {
            let rtt = self.speed.round.saturating_sub(self.speed.think);
            self.guess = Some(Guess {
                rtt,
                pause,
                count: 0,
            });
            self.speed.assume(round, now);
            self.thinks = [Duration::ZERO; 6].into();
        }
    }

    /// The server's own time for each request. A request that waits its turn can be ready before
    /// the last answer has arrived, so it hides that time. But the first answers have shown it.
    pub(super) fn think(&self) -> Duration {
        #[cfg(test)]
        if self.fixed.prompt {
            return Duration::ZERO;
        }
        let round = self.speed.round;
        let first = round.saturating_sub(self.speed.connect);
        self.thinks
            .iter()
            .min()
            .copied()
            .unwrap_or(first)
            .max(self.speed.think)
            .min(round)
    }
    /// Each request costs so much time that few long ones are better than many short ones.
    pub(super) fn slow(&self) -> bool {
        self.think() >= Duration::from_millis(8) + self.rtt() / 4 || self.solo
    }
    /// The round trip of the network.
    pub(super) fn rtt(&self) -> Duration {
        (self.speed.round - self.think()).max(Duration::from_millis(5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    /// 60 ms away, and quick until now.
    fn start(t: Instant) -> State {
        let mut s = State::new(1 << 30, 32 << 20, Profile::default(), ms(60), t);
        for _ in 0..3 {
            s.speed.answer(t, ms(60), ms(60), 0);
        }
        s
    }
    /// Six answers, each `pause` after the last had ended, `waited` after its request was sent.
    fn answers(s: &mut State, t: &mut Instant, waited: Duration, pause: Duration) {
        for _ in 0..6 {
            let mut a = Asked::new(0, CELL);
            a.sent = *t;
            let ended = Some(*t + waited);
            (s.lines[0].ended, s.lines[0].last) = (ended, ended);
            *t += waited + pause;
            s.answered(0, &a, *t);
        }
    }

    #[test]
    fn a_longer_way_makes_pauses_until_more_is_under_way() {
        let mut t = Instant::now();
        let mut s = start(t);
        answers(&mut s, &mut t, ms(130), ms(70));
        assert_eq!((s.slow(), s.speed.round), (false, ms(200)));
        answers(&mut s, &mut t, ms(250), ms(0));
        assert_eq!((s.slow(), s.speed.round), (false, ms(200)));
        assert!(s.guess.is_none());
    }

    #[test]
    fn pauses_that_stay_are_the_servers() {
        let mut t = Instant::now();
        let mut s = start(t);
        answers(&mut s, &mut t, ms(130), ms(70));
        assert!(!s.slow());
        // The answers took 200 ms, and only 60 of them were the way.
        answers(&mut s, &mut t, ms(250), ms(20));
        assert_eq!((s.slow(), s.think()), (true, ms(140)));
        assert_eq!((s.speed.round, s.rtt()), (ms(200), ms(60)));
    }

    #[test]
    fn quick_answers_leave_only_the_server() {
        let mut t = Instant::now();
        let mut s = start(t);
        answers(&mut s, &mut t, ms(60), ms(25));
        assert_eq!((s.slow(), s.think()), (true, ms(25)));
    }
}
