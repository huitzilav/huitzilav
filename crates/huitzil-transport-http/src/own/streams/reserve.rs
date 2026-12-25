// SPDX-License-Identifier: MPL-2.0
use super::*;

impl Driver {
    /// The failed request already has its missing range queued.
    pub(super) fn give_back(&mut self, p: &Pipe, i: usize, problem: &Problem) -> bool {
        if !problem.of_connection() {
            return false;
        }
        let mut others = std::iter::once(self.planner.primary).chain(0..LINKS);
        let Some(other) = others.find(|&k| k != i && self.answered[k] && self.takes_requests(k))
        else {
            return false;
        };
        self.planner.primary = other;
        // GOAWAY can still promise lower numbered streams.
        if matches!(problem, Problem::Stream(StreamError::GoAway))
            && self.flights.iter().any(|f| f.line == i)
        {
            return true;
        }
        self.clear(p, Some(i));
        if !self.finished[i] {
            self.pause();
        }
        self.retire(i);
        true
    }
    /// No more connections for a while. Those opened together fail together and count once.
    pub(super) fn pause(&mut self) {
        let now = Instant::now();
        if self.reserve.ready(now) {
            self.reserve.failed(now);
        }
        self.fresh = [false; LINKS];
        self.dialing_fresh = false;
    }

    pub(super) fn connections(&mut self, p: &Pipe) -> Result<(), Problem> {
        for k in 0..LINKS {
            if self.links[k].as_ref().is_some_and(|l| !l.session.usable())
                && !self.flights.iter().any(|f| f.line == k)
            {
                if k != self.planner.primary {
                    self.reserve.closed(Instant::now())
                }
                self.retire(k);
            }
        }
        let i = self.planner.primary;
        if self.links[i].as_ref().is_none_or(|l| !l.session.usable()) {
            let k = match (self.usable(), self.links.iter().position(Option::is_none)) {
                (Some(k), _) => k,
                (None, Some(free)) => {
                    self.connect(&p.file, free)?;
                    p.lock().speed.renew(free, Instant::now());
                    free
                }
                // Every connection still has answers to come before it closes.
                (None, None) => return Ok(()),
            };
            self.planner.primary = k;
        }
        // All that were dialed for the opening are of use: one for the film, one for its end and one
        // for what the demuxer looks up meanwhile.
        let opening = self.extra.is_some() && !self.dialing_fresh;
        let links = (p.lock().speed.links()).max(if opening { BASE } else { 0 });
        while let missing @ 1.. = links.saturating_sub(self.links.iter().flatten().count()) {
            if !self.fill_reserve(p, missing) {
                return Ok(());
            }
        }
        self.extra = None;
        Ok(())
    }
    fn takes_requests(&self, k: usize) -> bool {
        self.links[k].as_ref().is_some_and(|l| l.session.usable())
    }
    /// The connections that the next film can use. The last one will be its first.
    pub(super) fn kept(&self) -> [Option<Link>; 2] {
        let i = self.planner.primary;
        let other = (0..LINKS).find(|&k| k != i && self.delivered[k] && self.takes_requests(k));
        [other, Some(i)].map(|k| self.links[k?].clone())
    }
    /// Rather one that has already delivered data.
    pub(super) fn usable(&self) -> Option<usize> {
        (0..LINKS)
            .filter(|&k| self.takes_requests(k))
            .min_by_key(|&k| !self.delivered[k])
    }
    fn silent(&self, p: &Pipe, now: Instant) -> bool {
        let s = p.lock();
        let owed = self.owed(&s, now);
        s.speed.silent(&owed, now) >= s.speed.dead_after(&owed)
    }
    /// Opens the missing connections at the same time. True when one more is there.
    fn fill_reserve(&mut self, p: &Pipe, missing: usize) -> bool {
        let now = Instant::now();
        let Some(i) = self.links.iter().position(Option::is_none) else {
            return false;
        };
        if let Some(rx) = &self.extra {
            match rx.try_recv() {
                Ok(Ok(c)) if c.multiplexed() => {
                    let mut s = p.lock();
                    s.speed.renew(i, now);
                    s.speed.opened(i);
                    self.links[i] = c.into_link().ok();
                    self.fresh[i] = self.dialing_fresh;
                    return self.links[i].is_some();
                }
                Ok(_) => self.pause(),
                // Perhaps all are there, but more are missing by now.
                Err(mpsc::TryRecvError::Disconnected) => self.extra = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        } else if self.reserve.ready(now) && (self.completed || self.silent(p, now)) {
            if self.quic(self.planner.primary) && self.silent(p, now) {
                p.file.quic_in_doubt();
            }
            let (tx, rx) = mpsc::channel();
            self.completed = false;
            self.dialing_fresh = true;
            for _ in 0..missing {
                let (file, wake, tx) = (p.file.clone(), self.wake.clone(), tx.clone());
                let _ = spawn(move || {
                    drop(tx.send(negotiate(&file)));
                    wake.lock().unwrap().unpark();
                });
            }
            self.extra = Some(rx);
        }
        false
    }
}
#[test]
fn reserve_backoff() {
    let mut r = extra::Backoff::default();
    let now = Instant::now();
    for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
        r.failed(now);
        assert!(!r.ready(now + Duration::from_secs(seconds - 1)));
        assert!(r.ready(now + Duration::from_secs(seconds)));
    }
    r = extra::Backoff::default();
    r.closed(now);
    assert!(!r.ready(now + Duration::from_secs(59)));
    assert!(r.ready(now + Duration::from_secs(60)));
}
