// SPDX-License-Identifier: MPL-2.0
use super::*;

/// If no answer has come after that, another ping has to do.
const GAUGE_LIMIT: Duration = Duration::from_secs(3);

/// The connection for work that another one handed back: `primary` if it takes any more, else the
/// one that has the least to do.
pub(super) fn free(loads: &[Load; LINKS], primary: usize) -> Option<usize> {
    (0..LINKS)
        .filter(|&k| loads[k].streams < loads[k].limit)
        .min_by_key(|&k| (k != primary, loads[k].bytes))
}

impl Driver {
    /// Asks why much less arrives than before, or why answers are late. On the connection in
    /// reserve the ping doesn't wait behind anything, nor for a packet that was lost elsewhere.
    pub(super) fn ping(&mut self, s: &mut State, loads: &[Load; LINKS]) {
        // The film is elsewhere when the primary had no room for one more request.
        let carries = |&k: &usize| loads[k].streaming;
        let primary = Some(self.planner.primary).filter(carries);
        let k = primary
            .or_else(|| (0..LINKS).find(carries))
            .unwrap_or(self.planner.primary);
        let rests = |&i: &usize| i != k && loads[i].streams == 0 && loads[i].limit > 0;
        let reserve = (0..LINKS).find(rests).filter(|_| !s.speed.many());
        (s.speed.rests, s.speed.pings) = (reserve.is_some(), true);
        if self.ping.is_none()
            && !s.speed.many()
            && loads[k].streaming
            && let Some(film) = &self.links[k]
            && s.speed.ask(Instant::now())
        {
            let film = film.clone();
            self.ping = self.send_ping(reserve.unwrap_or(k), film);
        }
        self.gauge(s, loads);
    }
    /// While plenty is in hand, asks on every connection how long the answer to a skip would have
    /// to wait there (HTTP-D74).
    fn gauge(&mut self, s: &State, loads: &[Load; LINKS]) {
        if !s.relaxed() {
            self.planner.backlog = Default::default();
            self.gauges = [None; LINKS];
            return;
        }
        // A connection answers one ping at a time, and the other question is more important.
        if self.ping.is_some() {
            self.gauges = [None; LINKS];
        }
        for k in (0..LINKS).filter(|&k| loads[k].streaming) {
            let Some(link) = &self.links[k] else { continue };
            let window = self.planner.window(&s.speed, k);
            self.planner.backlog[k].begin(s.speed.line[k].peak(), window);
            let due =
                self.gauges[k].is_none_or(|(sent, open)| !open && sent.elapsed() >= backlog::AGAIN);
            if due && self.ping.is_none() {
                link.session.watch();
                link.session.ping();
                self.gauges[k] = Some((Instant::now(), true));
            }
        }
    }
    fn gauged(&mut self, p: &Pipe) {
        for (k, gauge) in self.gauges.iter_mut().enumerate() {
            if let Some((sent, open @ true)) = gauge
                && let Some(link) = &self.links[k]
            {
                if let Some(echo) = link.session.echo() {
                    *open = false;
                    let speed = &p.lock().speed;
                    let (way, silence) = (speed.round - speed.think, link.session.pause());
                    let window = self.planner.window(speed, k);
                    self.planner.backlog[k].echo(window, way, echo.took, silence);
                } else if sent.elapsed() > GAUGE_LIMIT {
                    *open = false;
                }
            }
        }
    }
    fn send_ping(&self, line: usize, film: Link) -> Option<Asking> {
        film.session.watch();
        self.links[line].as_ref()?.session.ping();
        Some(Asking {
            line,
            sent: Instant::now(),
            film,
        })
    }
    pub(super) fn pong(&mut self, p: &Pipe) {
        self.gauged(p);
        let Some(ping) = self.ping.take() else { return };
        let speed = &mut p.lock().speed;
        let link = self.links[ping.line].as_ref();
        if let Some(echo) = link.and_then(|l| l.session.echo()) {
            if speed.echo(echo.at, echo.took, ping.film.session.pause()) {
                self.ping = self.send_ping(ping.line, ping.film);
            }
        } else if link.is_none()
            || ping.sent.elapsed() > (8 * speed.round).max(Duration::from_secs(1))
        {
            speed.unanswered();
        } else {
            self.ping = Some(ping);
        }
    }
    /// How much each server may have under way.
    pub(super) fn windows(&self, s: &State, loads: &[Load; LINKS]) {
        for (k, link) in self.links.iter().enumerate() {
            let Some(link) = link else { continue };
            let mut window = self.planner.window(&s.speed, k);
            if self.flights.iter().any(|f| f.line == k && f.shortened()) {
                // The rest of that answer is of no use.
                window = window.min(loads[k].bytes.max(2 * CELL));
            }
            link.session.window(window as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handed_back_work_needs_no_particular_connection() {
        let mut loads = [Load::default(); LINKS];
        assert_eq!(free(&loads, 0), None);
        for (k, l) in loads.iter_mut().enumerate().take(4) {
            (l.limit, l.bytes) = (1, 100 - k as u64);
        }
        assert_eq!(free(&loads, 0), Some(0));
        // The server takes nothing more on this one, now or for good.
        loads[0].streams = 1;
        assert_eq!(free(&loads, 0), Some(3));
        (loads[0].streams, loads[0].limit) = (0, 0);
        assert_eq!(free(&loads, 0), Some(3));
    }
}
