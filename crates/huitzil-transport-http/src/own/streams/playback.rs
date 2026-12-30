// SPDX-License-Identifier: MPL-2.0
use super::*;

impl Driver {
    pub(super) fn run(mut self, p: Arc<Pipe>) {
        *self.wake.lock().unwrap() = thread::current();
        let _ = p.dispatcher.set(thread::current());
        loop {
            if p.lock().closed {
                break;
            }
            let result = self.step(&p);
            match result {
                Ok(true) => continue,
                Ok(false)
                    if self.flights.is_empty()
                        && self.pending.is_empty()
                        && self.extra.is_none()
                        && self.blocked.is_none()
                        && self.hold.is_none()
                        && p.lock().wake.is_none() =>
                {
                    thread::park()
                }
                Ok(false) => {
                    let s = p.lock();
                    let (round, wake) = (s.speed.round, s.wake);
                    drop(s);
                    let until = wake.map(|t| t.saturating_duration_since(Instant::now()));
                    let wait = round.min(Duration::from_millis(25));
                    thread::park_timeout(until.map_or(wait, |t| t.min(wait)))
                }
                Err(Problem::Classic | Problem::Stream(StreamError::RequireHttp1)) => {
                    self.classic(&p);
                    return;
                }
                Err(problem) => {
                    let f = match problem {
                        Problem::Request(f) => f,
                        _ => Failure::Lost,
                    };
                    if let Err(e) = self.retry(&p, f, Asked::new(0, 1)) {
                        self.fail(&p, e)
                    }
                }
            }
        }
    }
    fn classic(mut self, p: &Arc<Pipe>) {
        *p.kept.lock().unwrap() = Default::default();
        // What went wrong over QUIC says nothing about what the server speaks over TCP.
        if !(0..LINKS).any(|k| self.quic(k)) {
            p.file.protocol(false);
        }
        self.clear(p, None);
        drop(self);
        if p.lock().closed {
            return;
        }
        let early = std::array::from_fn(|_| mpsc::channel().1);
        if let Err(e) = p.workers(None, None, early) {
            p.lock().error = Some(e);
            p.came.notify_all();
        }
    }
    fn fail(&mut self, p: &Pipe, e: HttpErrorKind) {
        self.clear(p, None);
        let mut s = p.lock();
        if e == HttpErrorKind::SourceChanged {
            s.cells.clear();
            s.spare.clear();
        }
        s.error = Some(e);
        self.hold = None;
        self.login = false;
        self.window = RetryWindow::default();
        p.came.notify_all();
    }
    pub(super) fn clear(&mut self, p: &Pipe, line: Option<usize>) {
        let mut s = p.lock();
        if line.is_none() {
            for u in self.pending.drain(..) {
                u.a.release(&mut s);
            }
        }
        self.flights.retain(|f| {
            if line.is_some_and(|i| i != f.line) {
                return true;
            }
            if f.a.index.is_some() {
                f.a.release(&mut s);
            } else if f.a.extra || f.a.spare {
            } else if line.is_some() {
                self.pending.push_back(f.unfinished());
            } else {
                f.a.release(&mut s);
            }
            false
        });
    }
    fn retry(&mut self, p: &Pipe, f: Failure, a: Asked) -> Result<(), HttpErrorKind> {
        p.file
            .retry(f, &a, false, &mut self.window, &mut self.login)
            .map_err(kind)?;
        p.file.stats.reconnects.fetch_add(1, Relaxed);
        Ok(())
    }
    /// The server refused a request. Lets the others go on until the next try.
    fn hold(&mut self, p: &Pipe, f: Failure, a: Asked) -> Result<(), HttpErrorKind> {
        let (window, login) = (&mut self.window, &mut self.login);
        let mut pause = p.file.pause(f, &a, false, window, login).map_err(kind)?;
        pause.crowded &= self.hold.as_ref().is_none_or(|h| h.pause.crowded);
        let now = Instant::now();
        let from = self.hold.as_ref().map_or(now, |h| h.until.max(now));
        self.hold = Some(Hold {
            since: self.hold.as_ref().map_or(now, |h| h.since),
            until: from + pause.delay,
            sent: a.sent,
            pause,
        });
        Ok(())
    }
    /// Whether a refusal still keeps the next request back.
    fn held(&mut self, p: &Pipe, round: Duration) -> Result<bool, Failure> {
        let Some(h) = &self.hold else {
            return Ok(false);
        };
        let now = Instant::now();
        let left = h.until.saturating_duration_since(now);
        // One that was cancelled right before the request may have counted still. It takes the server
        // a moment to notice.
        let noticed = |t: Instant| now >= t.max(h.since) + (h.until - h.since) / 4;
        let ended = self.ended > Some(h.sent)
            || (self.cancelled).is_some_and(|t| t + round > h.sent && noticed(t));
        let free = h.pause.crowded && self.window.may_hurry() && ended;
        if !left.is_zero() && !free {
            return Ok(true);
        }
        if !left.is_zero() {
            self.window.hurried(left);
        }
        p.file.rested(&h.pause, &self.window)?;
        self.hold = None;
        p.file.stats.reconnects.fetch_add(1, Relaxed);
        Ok(false)
    }
    /// What all connections have carried so far.
    fn carried(&self) -> u64 {
        self.links
            .iter()
            .flatten()
            .map(|l| l.session.received())
            .sum()
    }
    fn load(&self) -> [Load; LINKS] {
        let mut loads = [Load::default(); LINKS];
        for (l, link) in loads.iter_mut().zip(&self.links) {
            if let Some(link) = link
                && link.session.usable()
            {
                l.limit = link.session.max_streams();
            }
        }
        for f in &self.flights {
            let l = &mut loads[f.line];
            l.bytes += f.a.end - f.pos;
            if f.a.index.is_some() {
                l.index += f.a.end - f.pos;
            }
            l.streams += 1;
            l.waiting |= f.jump && !f.answered;
            l.streaming |= f.answered;
            l.coming.get_or_insert(Coming {
                bytes: f.a.end - f.pos,
                begun: f.answered,
                sent: f.a.sent,
            });
        }
        loads
    }
    /// The next byte that connection `k` should bring.
    fn first(&self, k: usize) -> Option<u64> {
        let mine = self.flights.iter().filter(|f| f.line == k);
        mine.min_by_key(|f| f.a.sent).map(|f| f.pos)
    }
    /// The answer on connection `k` that a reader needs next, or else the oldest one.
    fn awaited(&self, k: usize, s: &State) -> Option<&Flight> {
        let mine = || self.flights.iter().filter(|f| f.line == k);
        let next = mine().find(|f| s.needs(&f.a));
        next.or_else(|| mine().min_by_key(|f| f.a.sent))
    }
    pub(super) fn owed(&self, s: &State, now: Instant) -> [Owed; LINKS] {
        let load = self.load();
        std::array::from_fn(|k| {
            let Some(link) = &self.links[k] else {
                return Owed::default();
            };
            let mine = || self.flights.iter().filter(|f| f.line == k);
            let sent = mine().map(|f| f.a.sent).min();
            let last = mine().map(|f| f.last).max();
            let last = last.unwrap_or_else(|| link.session.last_activity());
            Owed {
                bytes: load[k].bytes,
                age: now.saturating_duration_since(sent.unwrap_or(now)),
                heard: now.saturating_duration_since(last),
                tries: self.first(k).map_or(0, |at| s.tries(at)),
                begun: self.awaited(k, s).is_some_and(|f| f.answered),
                doubt: s.doubt(mine().map(|f| (&f.a, f.answered))),
                // One that never delivered anything may be refused yet.
                ready: load[k].limit > 0 && self.delivered[k],
                fresh: !self.delivered[k],
                next: mine().any(|f| s.needs(&f.a)),
            }
        })
    }
    /// The same as `State::second_try`.
    fn second_try(&self, s: &mut State, k: usize, loads: &[Load; LINKS]) -> Option<Ask> {
        let a = self.awaited(k, s)?.a;
        if self.flights.len() >= 32 || self.flights.iter().any(|f| f.a.extra) {
            return None;
        }
        let last = |i: usize| (self.links[i].as_ref()).map(|l| l.session.last_activity());
        let line = (0..LINKS)
            .filter(|&i| i != k && self.delivered[i] && loads[i].streams < loads[i].limit)
            .min_by_key(|&i| (last(i) <= Some(a.sent), loads[i].bytes))?;
        Some(s.ask_again(&a, line))
    }
    fn step(&mut self, p: &Pipe) -> Result<bool, Problem> {
        let now = Instant::now();
        {
            let mut s = p.lock();
            if s.error.is_some() {
                return Ok(false);
            }
            if !self.flights.is_empty() && self.flights.iter().all(|f| f.a.index.is_some()) {
                s.speed.idle = true;
            }
            s.speed.tick(now, self.load().map(|l| l.streaming));
        }
        let carried = self.carried();
        self.pong(p);
        for k in (0..self.flights.len()).rev() {
            let f = &mut self.flights[k];
            let i = f.line;
            let was = f.answered;
            let mut outcome = f.poll(p, &mut self.window, carried);
            self.delivered[i] |= f.pos > f.a.start;
            if !was && f.answered {
                self.answered[i] = true;
                self.probing[i] = None;
                self.losses = 0;
                self.refusals = 0;
            }
            if matches!(outcome, Ok(false)) {
                if f.last.elapsed() < p.file.timeout(f.answered)
                    && self.probing[i].is_none_or(|until| now < until)
                {
                    continue;
                }
                outcome = Err(Failure::Timeout.into());
            }
            let mut f = self.flights.swap_remove(k);
            if f.a.index.is_some() && outcome.is_err() {
                let mut s = p.lock();
                s.announced.release(&f.a, true, now);
                if matches!(
                    outcome,
                    Err(Problem::Request(Failure::Fatal(
                        HttpErrorKind::SourceChanged
                    )))
                ) {
                    s.error = Some(HttpErrorKind::SourceChanged);
                }
                p.came.notify_all();
                return Ok(true);
            }
            if let Err(problem) = outcome {
                // Not every server can send the end of a file, or all of it at once. That was
                // only an attempt, so ask for it in the normal way.
                if f.a.suffix
                    && let Problem::Request(e) = &problem
                    && !matches!(
                        e,
                        Failure::Lost
                            | Failure::Timeout
                            | Failure::Status(401, _)
                            | Failure::Fatal(HttpErrorKind::SourceChanged)
                    )
                {
                    f.a.release(&mut p.lock());
                    return Ok(true);
                }
                if !f.a.extra && !f.a.spare {
                    if f.pos > f.a.start {
                        f.failing = RetryWindow::default();
                    }
                    // Trying elsewhere is free, and other parts of the file may still arrive. So
                    // only this ends the search for a part that never does.
                    let gone = matches!(
                        problem,
                        Problem::Request(Failure::Lost | Failure::Timeout) | Problem::Stream(_)
                    );
                    if gone && !f.failing.again(&p.file.cfg.retry, now) {
                        f.remaining().release(&mut p.lock());
                        self.fail(p, HttpErrorKind::RetryExhausted { last_status: None });
                        return Ok(true);
                    }
                    self.pending.push_back(f.unfinished());
                }
                return self.recover(p, f, problem);
            }
            if f.pos < f.a.end && !f.a.extra && !f.a.spare {
                // Only answers that bring next to nothing can go on for ever.
                let tiny = f.pos - f.a.start < CELL;
                if tiny && f.continuations >= crate::http::CONTINUATIONS_PER_BLOCK {
                    f.remaining().release(&mut p.lock());
                    self.fail(p, HttpErrorKind::Truncated { at: f.pos });
                    return Ok(true);
                }
                f.continuations += u64::from(tiny);
                self.pending.push_back(f.unfinished());
            }
            if !self.finished[i] && !f.shortened() {
                self.finished[i] = true;
                if self.fresh[i] {
                    self.reserve.completed();
                }
            }
            self.completed = true;
            self.ended = Some(now);
            self.login = false;
            self.window = RetryWindow::default();
        }
        self.connections(p)?;
        self.dispatch(p)
    }
    fn recover(&mut self, p: &Pipe, f: Flight, problem: Problem) -> Result<bool, Problem> {
        let i = f.line;
        let a = f.a;
        let parallel = f.parallel || p.lock().speed.many();
        drop(f);
        if matches!(problem, Problem::Request(Failure::Status(..))) {
            // No time for a question about the server's speed.
            p.lock().speed.recheck();
        }
        // One that never delivered anything, such as a new reserve, is only an attempt.
        if (parallel || !self.delivered[i]) && self.give_back(p, i, &problem) {
            return Ok(true);
        }
        match problem {
            Problem::Classic => return Err(Problem::Classic),
            Problem::Stream(StreamError::RequireHttp1) => return self.next_protocol(p, i),
            // A lower stream id may still have a promised answer.
            Problem::Stream(StreamError::GoAway)
                if self.answered[i] || self.flights.iter().any(|f| f.line == i) =>
            {
                return Ok(true);
            }
            Problem::Stream(StreamError::Refused) => {
                self.refusals += 1;
                if self.refusals >= 3 {
                    return self.next_protocol(p, i);
                }
                return Ok(true);
            }
            Problem::Request(Failure::Lost | Failure::Timeout)
            | Problem::Stream(StreamError::Lost | StreamError::GoAway) => {
                self.clear(p, Some(i));
                let charge = !self.answered[i] && self.probing[i].is_none();
                if charge {
                    self.losses += 1;
                    if self.losses >= 2 {
                        return self.next_protocol(p, i);
                    }
                }
                self.retire(i);
                if let Some(k) = self.usable() {
                    self.planner.primary = k;
                }
                if !charge {
                    return Ok(true);
                }
            }
            Problem::Request(reason) => {
                if matches!(reason, Failure::Status(401, _)) {
                    self.clear(p, None);
                }
                let result = match reason {
                    Failure::Status(code, _) if code != 401 => self.hold(p, reason, a),
                    _ => self.retry(p, reason, a),
                };
                if let Err(e) = result {
                    self.fail(p, e)
                }
                return Ok(true);
            }
            Problem::Stream(StreamError::Reset) => {}
        }
        if let Err(e) = self.retry(p, Failure::Lost, a) {
            self.fail(p, e)
        }
        Ok(true)
    }
    /// The film goes on over HTTP/2 after HTTP/3, and over HTTP/1.1 after that.
    fn next_protocol(&mut self, p: &Pipe, i: usize) -> Result<bool, Problem> {
        if !self.quic(i) {
            return Err(Problem::Classic);
        }
        for k in 0..LINKS {
            if self.quic(k) {
                self.clear(p, Some(k));
            }
        }
        self.step_down(&p.file, i);
        if let Some(k) = self.usable() {
            self.planner.primary = k;
        }
        Ok(true)
    }
    fn dispatch(&mut self, p: &Pipe) -> Result<bool, Problem> {
        let mut s = p.lock();
        if s.closed {
            return Ok(false);
        }
        *p.kept.lock().unwrap() = self.kept();
        let calm = s.demand.is_none() && s.announced.waiting.is_none() && s.stocked();
        for link in self.links.iter().flatten() {
            link.session.calm(calm);
        }
        // The planner does not get to it while a skip waits for its answer.
        s.advance();
        self.planner.prompt = std::array::from_fn(|k| self.quic(k));
        let before = self.load();
        let flights = self.flights.len();
        if s.speed.many() {
            // The others get the rest of a long answer.
            let now = Instant::now();
            for f in &mut self.flights {
                f.parallel = true;
                if s.needs(&f.a)
                    && let Some(n) = s.speed.enough(f.line, before[f.line].bytes, now)
                {
                    f.shorten(&mut s, n);
                }
            }
        } else if let Some((at, _)) = s.demand.or(s.target) {
            // It would take a long answer too long to get there.
            let window = self.planner.window(&s.speed, self.planner.primary);
            self.flights.retain(|f| {
                let late = f.a.index.is_none() && f.a.end > at && f.pos.saturating_add(window) < at;
                if late {
                    f.a.release(&mut s);
                }
                !late
            });
        }
        let now = Instant::now();
        let owed = self.owed(&s, now);
        let idle = |&k: &usize| before[k].streams == 0 && before[k].limit > 0;
        let rest = s
            .speed
            .opened
            .filter(idle)
            .or_else(|| (0..LINKS).find(idle));
        let pending = self.flights.iter().find(|f| f.a.extra).map(|f| f.line);
        let urgent = s.urgent().is_some();
        let recovery = s.speed.outage(&owed, rest, pending, urgent, now);
        let replace = match recovery {
            Some(Recovery::Replace(k) | Recovery::Late(k)) => Some(k),
            _ => s.speed.stuck(owed, now),
        };
        if let Some(k) = replace {
            let dead = recovery == Some(Recovery::Replace(k));
            // Otherwise the server may be slow with that part of the file.
            if !dead
                && owed[k].next
                && let Some(at) = self.first(k)
            {
                s.give_up(at);
            }
            self.flights.retain(|f| {
                if f.line == k {
                    f.a.release(&mut s);
                }
                f.line != k
            });
            s.speed.renew(k, Instant::now());
            drop(s);
            let silent = dead || recovery == Some(Recovery::Late(k));
            if !self.delivered[k] && !silent {
                self.pause();
            }
            self.retire(k);
            return Ok(true);
        }
        s.wake = None;
        if urgent || s.leaving() {
            self.pending.retain(|u| {
                if Planner::wanted(&s, &u.a, now) > 0 {
                    return true;
                }
                u.a.release(&mut s);
                false
            });
            self.flights.retain_mut(|f| {
                let n = Planner::wanted(&s, &f.remaining(), now);
                if n > 0 {
                    f.shorten(&mut s, n);
                    return true;
                }
                f.a.release(&mut s);
                false
            });
        }
        if self.flights.len() < flights {
            self.cancelled = Some(now);
        }
        let loads = self.load();
        // A peer may advertise zero indefinitely, with no stream to time out.
        if self.flights.is_empty()
            && loads.iter().all(|l| l.limit == 0)
            && (s.urgent().is_some() || s.announced.waiting.is_some() || !self.pending.is_empty())
        {
            if self.blocked.get_or_insert_with(Instant::now).elapsed() >= p.file.timeout(false) {
                self.retire(self.planner.primary);
                self.blocked = None;
                return Err(Failure::Timeout.into());
            }
        } else {
            self.blocked = None;
        }
        match self.held(p, s.speed.round) {
            Ok(false) => {}
            Ok(true) => {
                self.windows(&s, &loads);
                return Ok(false);
            }
            Err(e) => {
                drop(s);
                self.fail(p, kind(e));
                return Ok(true);
            }
        }
        let retry = self.pending.front().copied();
        let (i, a) = if let Some(u) = retry {
            let free = flow::free(&loads, self.planner.primary);
            let Some(i) = free.filter(|_| self.flights.len() < 16) else {
                return Ok(false);
            };
            (i, u.a)
        } else {
            let dropped = std::array::from_fn(|k| {
                let window = self.planner.window(&s.speed, k);
                before[k].bytes.min(window) - loads[k].bytes.min(window)
            });
            let question = match recovery {
                Some(Recovery::Ask(k)) if !urgent && self.flights.len() < 32 => s.question(k),
                None if !urgent => {
                    let k = s.speed.doubtful(&owed);
                    k.and_then(|k| self.second_try(&mut s, k, &loads))
                }
                _ => None,
            };
            let ask = question.or_else(|| self.planner.next(&mut s, &loads, dropped, now));
            self.windows(&s, &loads);
            self.ping(&mut s, &loads);
            let Some(ask) = ask else {
                return Ok(false);
            };
            (ask.line, ask.request())
        };
        let link = self.links[i].as_ref().ok_or(Failure::Lost)?;
        let probe = loads[i].streams == 0
            && link.session.last_activity().elapsed() > Duration::from_secs(10);
        let f = match Flight::send(
            &p.file,
            link,
            i,
            a,
            Some(&p.validator),
            &self.wake,
            (urgent && retry.is_none()) || a.index == Some(Index::Page),
        ) {
            Ok(mut f) => {
                f.parallel = s.speed.many();
                if let Some(u) = retry {
                    (f.continuations, f.failing) = (u.continuations, u.failing);
                }
                f.before = self.carried();
                f
            }
            Err(_) if a.index.is_some() => {
                s.announced.sent(&a);
                s.announced.release(&a, true, now);
                p.came.notify_all();
                return Ok(true);
            }
            Err(e) => {
                if !link.session.usable() {
                    return Ok(true);
                }
                return Err(e.into());
            }
        };
        if probe {
            self.probing[i] = Some(f.a.sent + request::patience(link.rtt, s.think()));
        }
        if retry.is_some() {
            self.pending.pop_front();
        } else if a.index.is_some() {
            s.announced.sent(&a);
        } else if !a.extra && !a.spare {
            s.reserve(a.start, a.end);
        }
        self.flights.push(f);
        Ok(true)
    }
}
