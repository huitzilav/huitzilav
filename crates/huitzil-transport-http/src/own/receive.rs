// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::gather::Need;

impl Pipe {
    pub(super) fn check_range(
        &self,
        h: &Head,
        a: &Asked,
        size: u64,
    ) -> Result<(u64, u64), Failure> {
        if !self.validator.matches_range_response(h.code, &h.headers) {
            return Err(HttpErrorKind::SourceChanged.into());
        }
        let (start, stop, total) = h
            .range()
            .filter(|_| h.code == 206)
            .ok_or(HttpErrorKind::UnexpectedRange)?;
        if total != size {
            return Err(HttpErrorKind::SourceChanged.into());
        }
        if start != a.start
            || stop > a.end
            || (a.suffix && stop != total)
            || (a.index.is_some() && stop != a.end)
        {
            return Err(HttpErrorKind::UnexpectedRange.into());
        }
        Ok((start, stop))
    }
    pub(super) fn start(
        self: &Arc<Self>,
        reader: Reader,
        head: Head,
        rx: [mpsc::Receiver<Early>; 2],
        tail: u64,
    ) -> Result<(), HttpErrorKind> {
        let mut s = self.lock();
        let size = s.size;
        let first = s.lines[0].flying;
        *self.socket(0) = Some(reader.get_ref().conn.clone());
        s.lines[0].online = !head.close;
        let mut end = Asked::end(tail);
        (end.start, end.end) = (size.saturating_sub(tail), size);
        // An end that overlaps the start only warms the connection.
        end.spare = size < first + tail;
        if !end.spare || self.file.cfg.warm_open_connection {
            s.queue(1, end);
        }
        s.queue(2, Asked::spare());
        drop(s);
        self.workers(Some(reader), Some(head), rx)
    }
    pub(super) fn workers(
        self: &Arc<Self>,
        reader: Option<Reader>,
        head: Option<Head>,
        rx: [mpsc::Receiver<Early>; 2],
    ) -> Result<(), HttpErrorKind> {
        let p = self.clone();
        spawn(move || p.receive(0, reader, head))?;
        for (i, rx) in (1..).zip(rx) {
            let p = self.clone();
            spawn(move || {
                let dial = rx.recv().ok();
                if let Some((_, Some(sent))) = &dial
                    && let Some(a) = p.lock().lines[i].asked.front_mut()
                {
                    a.sent = sent.sent;
                    a.early = sent.early;
                    a.generation = sent.generation;
                }
                p.receive(i, dial.map(|(c, _)| input(c)), None)
            })?;
        }
        let p = self.clone();
        spawn(move || p.dispatch())
    }
    fn range(&self, a: Asked) -> String {
        let mut range = if a.suffix {
            format!("-{}", a.end - a.start)
        } else {
            format!("{}-{}", a.start, a.end - 1)
        };
        if let Some(v) = &self.validator.if_range {
            range.push_str("\r\nIf-Range: ");
            range.push_str(v);
        }
        range
    }
    // Only the dispatcher writes ahead. A receiver sends its own first request.
    pub(super) fn dispatch(self: &Arc<Self>) {
        let mut s = self.lock();
        let given_up = |s: &State| s.lines.iter().map(|l| l.serial).sum::<u64>();
        let mut seen = (s.speed.links(), given_up(&s));
        while !s.closed {
            let next = if s.error.is_none() {
                s.next(Instant::now())
            } else {
                None
            };
            let now = (s.speed.links(), given_up(&s));
            if seen != now {
                seen = now;
                self.notify_all();
            }
            // Some more connections where one is not enough.
            while s.error.is_none() && s.lines.len() < s.speed.links() {
                let i = s.lines.len();
                s.lines.push(Line::default());
                let p = self.clone();
                if spawn(move || p.receive(i, None, None)).is_err() {
                    s.lines.pop();
                    break;
                }
            }
            for (k, line) in s.lines.iter().enumerate() {
                if !line.online && line.asked.is_empty() {
                    self.stop(k);
                }
            }
            let Some(ask) = next else {
                s = if s.demand.or(s.target).is_some() || s.wake.is_some() || s.flying() > 0 {
                    // The one that should bring it may stay silent, and then nobody wakes us.
                    let mut wait = (s.speed.round)
                        .clamp(Duration::from_millis(50), Duration::from_millis(250));
                    if let Some(t) = s.wake {
                        wait = wait.min(t.saturating_duration_since(Instant::now()));
                    }
                    let woken = self.work.wait_timeout(s, wait);
                    woken.unwrap_or_else(|e| e.into_inner()).0
                } else {
                    self.work.wait(s).unwrap_or_else(|e| e.into_inner())
                };
                continue;
            };
            let i = ask.line;
            let mut a = ask.request();
            a.alone = s.lines[i].asked.is_empty();
            if a.alone {
                s.queue(i, a);
                s.lines[i].online = false;
                s.lines[i].starting = true;
                self.parked.lines.notify_all();
                continue;
            }
            let Some(c) = self.socket(i).clone() else {
                s.lines[i].online = false;
                continue;
            };
            // Publish the generation before the receiver can advance to this answer.
            let (generation, headers) = self.file.cancel.login.snapshot();
            a.generation = generation;
            let msg = self
                .file
                .message(&self.file.target, &self.range(a), &headers, true);
            s.queue(i, a);
            drop(s);
            if self.file.cancel.is_cancelled()
                || !msg.is_ok_and(|msg| {
                    self.file.stats.requests.fetch_add(1, Relaxed);
                    c.send(msg.as_bytes()).is_ok()
                })
            {
                c.stop();
            }
            drop(c);
            s = self.lock();
        }
        let (_guard, _) = self
            .work
            .wait_timeout_while(s, DRAIN_TIME, |_| {
                (0..speed::LINKS).any(|i| self.socket(i).is_some())
            })
            .unwrap_or_else(|e| e.into_inner());
        for i in 0..speed::LINKS {
            self.stop(i);
        }
    }
    pub(super) fn receive(&self, i: usize, mut reader: Option<Reader>, mut head: Option<Head>) {
        let mut completed = 0usize;
        let mut backoff = extra::Backoff::default();
        // The line had this number when `reader` was opened for it.
        let mut serial = 0;
        loop {
            if reader.is_none() && (i >= BASE || backoff.waiting()) {
                reader = self.connect_extra(i, &mut backoff);
                if reader.is_none() {
                    return;
                }
            }
            let mut s = self.lock();
            if s.lines[i].serial != serial {
                // The planner gave this connection up while nobody was reading from it. What was
                // asked there must not answer a later request.
                serial = s.lines[i].serial;
                let dial = i < BASE && !s.closed;
                drop(s);
                (reader, head, completed) = (None, None, 0);
                if dial {
                    reader = self.file.fresh().ok().map(input);
                }
                continue;
            }
            if i >= BASE && !s.closed && s.lines[i].asked.is_empty() && i >= s.speed.links() {
                serial = s.lost(i);
                self.stop(i);
                reader = None;
                completed = 0;
                continue;
            }
            if let Some(r) = &reader {
                s.speed.connected(r.get_ref().conn.rtt);
                if completed == 0 && s.lines[i].asked.is_empty() {
                    s.speed.opened(i);
                }
            }
            if !s.closed && s.lines[i].asked.is_empty() {
                s.lines[i].online = true;
                self.notify_both();
                self.parked()[i] = reader.take();
                while !s.closed
                    && s.lines[i].serial == serial
                    && s.lines[i].asked.is_empty()
                    && (i < BASE || i < s.speed.links())
                {
                    s = self.wait_line(s);
                }
                reader = self.parked()[i].take();
                if let Some(r) = &mut reader {
                    r.get_mut().rested();
                }
            }
            if s.closed {
                let line = &s.lines[i];
                if self.socket(i).is_none() {
                    return;
                }
                if head.is_none() && line.asked.front().is_none_or(|a| a.alone && !a.early) {
                    self.socket(i).take();
                    self.notify_both();
                    let bytes = line.received;
                    drop(s);
                    self.recycle(reader, bytes);
                    return;
                }
            }
            let Some(a) = s.lines[i].asked.front().copied() else {
                continue;
            };
            drop(s);
            let mut job = Job {
                pipe: self,
                i,
                serial,
                a,
                reader: reader.take(),
                head: head.take(),
                completed,
                given_up: false,
                refused: false,
            };
            let result = job.run();
            let mut s = self.lock();
            if s.closed && (!matches!(result, Ok(true)) || s.lines[i].serial != serial) {
                self.socket(i).take();
                self.notify_both();
                return;
            }
            if s.lines[i].serial != serial {
                // The planner gave this socket up. Refill the spare before another jump.
                serial = s.lines[i].serial;
                completed = 0;
                if std::mem::take(&mut s.lines[i].mute) {
                    backoff.failed(Instant::now());
                }
                drop(s);
                if i < BASE && !backoff.waiting() {
                    reader = self.file.fresh().ok().map(input);
                }
                continue;
            }
            if let Err(e) = result
                && (e == HttpErrorKind::SourceChanged
                    || (!a.spare
                        && !a.suffix
                        && !a.extra
                        && a.index.is_none()
                        && s.error.is_none()))
            {
                s.error = Some(e);
            }
            if a.index.is_some() && (result.is_err() || job.a.start != a.end) {
                s.announced.release(&a, true, Instant::now());
            }
            if result.is_ok() && job.a.start == a.end {
                backoff.completed();
            } else if job.refused || (completed == 0 && (i >= BASE || job.given_up)) {
                backoff.failed(Instant::now());
            }
            let keep = matches!(result, Ok(true)) && s.completed(i, Instant::now());
            if keep {
                reader = job.reader.take();
                completed += 1;
            } else {
                completed = 0;
                serial = s.lost(i);
                self.stop(i);
            }
            self.notify_both();
            drop(s);
            if i < BASE && !keep && !backoff.waiting() && !self.file.cancel.is_cancelled() {
                reader = if a.extra {
                    self.file.fresh()
                } else {
                    self.file.dial()
                }
                .ok()
                .map(input);
            }
        }
    }
}
pub(super) fn input(c: Arc<Conn>) -> Reader {
    Reader::with_capacity(64 << 10, Input::new(c))
}
/// How soon the `left` bytes of an answer are needed after `n` have come. Its end must not lie there
/// for a while, so nothing gathers when the next two reads may bring it. With plenty in hand that
/// does not matter, but the time of the next answer's first byte does.
fn need(waits: bool, stocked: bool, left: u64, n: u64) -> Need {
    if left > 0 && stocked && !waits {
        Need::Later
    } else if left <= (2 * n).max(16 << 10) {
        Need::Now
    } else if waits {
        Need::Waited
    } else {
        Need::Soon
    }
}
/// The dispatcher learns about what arrived in batches of this size.
const BATCH: u64 = 32 << 10;
/// On slow lines it does not wait for a whole one.
const BATCH_TIME: Duration = Duration::from_millis(2);
/// The same with plenty in hand (HTTP-D90).
const CALM_BATCH: u64 = 128 << 10;
const CALM_BATCH_TIME: Duration = Duration::from_millis(10);
struct Batch {
    bytes: u64,
    last: Option<Instant>,
}
impl Batch {
    fn new() -> Self {
        Self {
            bytes: 0,
            last: None,
        }
    }
    /// `n` more bytes have arrived. Is it time to tell the dispatcher?
    fn due(&mut self, n: u64, need: Need, now: Instant) -> bool {
        self.bytes += n;
        let (bytes, time) = if need == Need::Later {
            (CALM_BATCH, CALM_BATCH_TIME)
        } else {
            (BATCH, BATCH_TIME)
        };
        let due = self.bytes >= bytes || self.last.is_none_or(|t| now - t >= time);
        if due {
            (self.bytes, self.last) = (0, Some(now));
        }
        due
    }
}
impl Pipe {
    /// Whether these `n` bytes from `pos` on are what a read waits for. `None`: no read waits.
    pub(super) fn awaited(&self, s: &State, pos: u64, n: u64) -> Option<bool> {
        let at = (s.demand.map(|d| d.0)).or(s.announced.waiting);
        match self.parked.reads.load(Relaxed) {
            0 => None,
            1 => Some(at.is_none_or(|at| (pos..pos + n).contains(&at))),
            // Only the last one has left its place there.
            _ => Some(true),
        }
    }
}
struct Job<'a> {
    pipe: &'a Pipe,
    i: usize,
    serial: u64,
    a: Asked,
    reader: Option<Reader>,
    head: Option<Head>,
    completed: usize,
    /// Another connection gets the work.
    given_up: bool,
    /// The server refused what only this connection was asked for.
    refused: bool,
}
impl Failure {
    pub(super) fn connection_failure(&self) -> bool {
        use HttpErrorKind::*;
        match self {
            Self::Lost | Self::Timeout => true,
            Self::Status(code, _) => *code != 401,
            Self::Fatal(Forbidden | NotFound | Gone | RangeNotSatisfiable | Status(_)) => true,
            _ => false,
        }
    }
}

impl Job<'_> {
    fn run(&mut self) -> Result<bool, HttpErrorKind> {
        let mut window = RetryWindow::default();
        let mut login = false;
        let mut stale = self.completed > 0;
        let mut replacement = false;
        let mut continuation = 0;
        loop {
            let new = self.completed == 0 || self.reader.is_none();
            let (start, began) = (self.a.start, Instant::now());
            let result = self.exchange(&mut window, std::mem::take(&mut replacement));
            let f = match result {
                Ok(keep) if self.a.start == self.a.end => return Ok(keep),
                Ok(_) => {
                    // Only answers that bring next to nothing can go on for ever.
                    continuation += u64::from(self.a.start - start < CELL);
                    if continuation > crate::http::CONTINUATIONS_PER_BLOCK {
                        return Err(HttpErrorKind::Truncated { at: self.a.start });
                    }
                    self.reset()?;
                    continue;
                }
                Err(f) => f,
            };
            if matches!(f, Failure::Fatal(HttpErrorKind::SourceChanged)) {
                return Err(HttpErrorKind::SourceChanged);
            }
            let kept = self.reader.as_ref().is_some_and(|r| r.get_ref().probing);
            if self.a.index.is_some() {
                // Servers close connections that have rested.
                let rested = kept || std::mem::take(&mut stale);
                if !rested || self.i >= BASE || !matches!(f, Failure::Lost) {
                    return Ok(false);
                }
                self.reset()?;
                continue;
            }
            let attempt = self.a.spare || self.a.suffix || self.a.extra;
            let mut s = self.pipe.lock();
            // Perhaps the server allows only so many connections: it did not answer on a new one,
            // or took none while another one still brought data. The only one in use that worked
            // before tries again itself, or a file that always fails would never end.
            let refused = || {
                let dialed = self.reader.is_some();
                new && !kept
                    && !attempt
                    && self.a.start == start
                    && s.another(self.i, (!dialed).then_some(began))
            };
            if f.connection_failure()
                && (self.i >= BASE || refused() || (s.speed.many() && s.another(self.i, None)))
            {
                self.given_up = true;
                return Ok(false);
            }
            if matches!(f, Failure::Lost | Failure::Timeout) && kept {
                drop(s);
                self.reset()?;
                replacement = true;
                continue;
            }
            if attempt && !matches!(f, Failure::Status(401, _)) {
                // The server would refuse the next one as well, so that has to wait.
                self.refused = matches!(
                    f,
                    Failure::Status(..)
                        | Failure::Fatal(
                            HttpErrorKind::Forbidden
                                | HttpErrorKind::NotFound
                                | HttpErrorKind::Gone
                                | HttpErrorKind::Status(_)
                        )
                );
                return Ok(false);
            }
            if s.closed || s.lines[self.i].serial != self.serial {
                return Ok(false);
            }
            let ahead = !self.a.alone;
            let wrong = matches!(
                f,
                Failure::Malformed | Failure::Fatal(HttpErrorKind::UnexpectedRange)
            );
            if ahead && (wrong || matches!(f, Failure::Timeout)) {
                s.solo = true;
            }
            if matches!(f, Failure::Lost)
                && self.completed < 3
                && (ahead || s.lines[self.i].asked.len() > 1)
            {
                s.early = s.early.saturating_add(1);
                s.solo |= s.early >= 2;
            }
            drop(s);
            let immediate = (ahead && wrong) || (stale && matches!(f, Failure::Lost));
            stale = false;
            self.reset()?;
            if !immediate {
                self.pause(f, &mut window, &mut login)
                    .map_err(|e| match e {
                        Failure::Fatal(k) => k,
                        _ => HttpErrorKind::UnexpectedRange,
                    })?;
            }
            self.pipe.file.stats.reconnects.fetch_add(1, Relaxed);
        }
    }
    /// Waits before the next try, at most until another connection has no more to bring if the
    /// server is only busy with that.
    fn pause(&self, f: Failure, window: &mut RetryWindow, login: &mut bool) -> Result<(), Failure> {
        let p = self.pipe;
        let pause = p.file.pause(f, &self.a, false, window, login)?;
        let until = Instant::now() + pause.delay;
        let mut s = p.lock();
        let works = |s: &State, k: usize| s.lines[k].begun.then_some(s.lines[k].serial);
        let works: Vec<_> = (0..s.lines.len())
            .filter(|&k| k != self.i && pause.crowded && window.may_hurry())
            .filter_map(|k| Some((k, works(&s, k)?)))
            .collect();
        let ended = |s: &State| {
            // One that ended while the refusal was on its way counts as well.
            let done = |l: &Line| l.asked.is_empty() && l.ended > Some(self.a.sent);
            let lost = works.iter().any(|&(k, serial)| s.lines[k].serial != serial);
            lost || (pause.crowded && window.may_hurry() && s.lines.iter().any(done))
        };
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if s.closed || p.file.cancel.is_cancelled() {
                return Err(HttpErrorKind::Aborted.into());
            }
            if left.is_zero() {
                break;
            }
            if ended(&s) {
                window.hurried(left);
                break;
            }
            // Nobody wakes this thread when the reader is cancelled.
            let step = left.min(Duration::from_millis(25));
            let woken = p.came.wait_timeout(s, step);
            s = woken.unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(s);
        p.file.rested(&pause, window)
    }
    fn reset(&mut self) -> Result<(), HttpErrorKind> {
        let mut s = self.pipe.lock();
        if s.closed || s.lines[self.i].serial != self.serial {
            return Err(HttpErrorKind::Aborted);
        }
        let l = &mut s.lines[self.i];
        l.online = false;
        l.starting = false;
        // Until the next one is there, nothing can join it.
        l.asks = false;
        // The new request leaves out what others got.
        if std::mem::take(&mut l.cut)
            && let Some(a) = l.asked.front()
        {
            self.a.end = a.end;
        }
        self.pipe.stop(self.i);
        self.reader = None;
        self.a.alone = true;
        self.a.early = false;
        Ok(())
    }
    fn exchange(&mut self, window: &mut RetryWindow, replacement: bool) -> Result<bool, Failure> {
        let p = self.pipe;
        let fresh = self.reader.is_none();
        if fresh {
            // Dialing takes too long for the others to wait.
            let mut s = p.lock();
            if s.lines[self.i].serial == self.serial {
                s.lines[self.i].starting = false;
            }
            p.notify_both();
            drop(s);
            self.reader = Some(input(p.file.fresh()?));
        }
        let r = self.reader.as_mut().ok_or(Failure::Lost)?;
        let range = p.range(self.a);
        let c = r.get_ref().conn.clone();
        let first = self.head.take();
        // The planner has known about the first answer since the file was opened.
        let known = first.is_some();
        let h = if let Some(h) = first {
            h
        } else {
            let track = |conn, online, asks| {
                let mut s = p.lock();
                if s.closed || s.lines[self.i].serial != self.serial {
                    return Err(Failure::from(HttpErrorKind::Aborted));
                }
                *p.socket(self.i) = Some(conn);
                s.lines[self.i].starting = false;
                s.lines[self.i].online = online;
                s.lines[self.i].asks = asks;
                p.notify_both();
                Ok(())
            };
            if self.a.alone {
                let early = std::mem::take(&mut self.a.early);
                if !early && !p.lock().closed {
                    p.file.send(&c, &mut self.a, &range)?;
                }
                // On retry the old queue is discarded when this request finishes.
                let online = !fresh && !self.a.spare && !self.a.suffix;
                track(c.clone(), online, early && self.a.spare)?;
            }
            p.file
                .head(r, &self.a, &range, |redirect| track(redirect, false, false))?
        };
        // A redirect leads to another one.
        let c = r.get_ref().conn.clone();
        let mut s = p.lock();
        if s.lines[self.i].serial != self.serial {
            return Err(HttpErrorKind::Aborted.into());
        }
        let (start, stop) = match h.range() {
            // It was checked at opening. The planner may have shortened the request since then.
            Some((start, stop, _)) if known => (start, stop),
            _ => p.check_range(&h, &self.a, s.size)?,
        };
        if !known {
            s.answered(self.i, &self.a, h.first_byte);
        }
        if h.close {
            s.lines[self.i].online = false;
        } else if !fresh && (self.a.spare || self.a.suffix) {
            // The server has answered and keeps the connection.
            s.lines[self.i].online = true;
        }
        drop(s);
        let mut pos = start;
        let mut batch = Batch::new();
        let result = answer::body(r, h.chunked, stop - start, &p.file.stats, |bytes| {
            c.check()?;
            let mut s = p.lock();
            if s.lines[self.i].serial != self.serial {
                return Err(HttpErrorKind::Aborted.into());
            }
            let l = &mut s.lines[self.i];
            // The others have the rest of a shortened answer.
            let wanted = if l.cut {
                l.flying as usize
            } else {
                bytes.len()
            };
            let bytes = &bytes[..bytes.len().min(wanted)];
            let n = bytes.len() as u64;
            l.flying = l.flying.saturating_sub(n);
            l.received += n;
            if s.closed {
                pos += n;
                return Ok(());
            }
            let now = Instant::now();
            let waits = p.awaited(&s, pos, n);
            s.lines[self.i].last = Some(now);
            p.file.stats.bytes_received.fetch_add(n, Relaxed);
            if self.a.spare {
                s.speed.heard(self.i, now);
                p.file.stats.warmup_bytes.fetch_add(n, Relaxed);
            } else {
                s.deliver(&self.a, pos, bytes);
                p.file.stats.delivered.store(true, Relaxed);
                window.progress(&p.file.cfg.retry, n);
                s.arrived(self.i, n, now);
            }
            pos += n;
            let l = &s.lines[self.i];
            let left = if l.cut { l.flying } else { stop - pos };
            let need = need(waits.is_some(), s.stocked(), left, n);
            c.needed.set(need);
            let done = l.cut && l.flying == 0;
            if done {
                s.lost(self.i);
            }
            if waits == Some(true) || done {
                p.came.notify_all();
            }
            if batch.due(n, need, now) || done {
                p.notify();
            }
            if done {
                return Err(HttpErrorKind::Aborted.into());
            }
            Ok(())
        });
        self.a.start = pos;
        result?;
        if h.close && self.completed == 0 {
            p.lock().solo = true;
        }
        Ok(!h.close && (!fresh || (replacement && p.lock().lines[self.i].asked.len() == 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_an_answer_does_not_gather() {
        for (left, n, waited, soon, later) in [
            (CELL, 12_000, Need::Waited, Need::Soon, Need::Later),
            (24_000, 12_000, Need::Now, Need::Now, Need::Later),
            (16 << 10, 1400, Need::Now, Need::Now, Need::Later),
            (0, 1400, Need::Now, Need::Now, Need::Now),
        ] {
            for stocked in [false, true] {
                assert_eq!(need(true, stocked, left, n), waited, "{left}");
            }
            assert_eq!(need(false, false, left, n), soon, "{left}");
            assert_eq!(need(false, true, left, n), later, "{left}");
        }
    }

    #[test]
    fn the_dispatcher_hears_about_batches() {
        let t = Instant::now();
        let at = |us| t + Duration::from_micros(us);
        let mut b = Batch::new();
        // The first bytes at once, then 32 KiB, or what came in 2 ms.
        assert!(b.due(1000, Need::Soon, at(0)));
        assert!(!b.due(BATCH - 1, Need::Soon, at(100)));
        assert!(b.due(1, Need::Soon, at(200)));
        assert!(!b.due(1400, Need::Soon, at(2100)));
        assert!(b.due(1400, Need::Soon, at(2200)));
        assert!(b.due(1400, Need::Soon, at(9000)));
        assert!(!b.due(1400, Need::Soon, at(9100)));
        // With plenty in hand 128 KiB, or what came in 10 ms.
        assert!(!b.due(CALM_BATCH - 1401, Need::Later, at(18_900)));
        assert!(b.due(1, Need::Later, at(18_950)));
        assert!(!b.due(1400, Need::Later, at(28_900)));
        assert!(b.due(1400, Need::Later, at(28_950)));
    }
}
