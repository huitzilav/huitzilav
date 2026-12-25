// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::h2::Sink;
use bytes::Bytes;
use http::{HeaderMap, Request, StatusCode};

// Every attempt has its own inbox. Removing a flight detaches that inbox
// before CANCEL, so even a late callback cannot write another request's cells.
// Lock order: dispatcher may take reader then inbox or session queue. Callbacks
// take only the inbox, after the driver has released the session queue.
#[derive(Default)]
struct Inbox {
    head: Option<Head>,
    silence: Duration,
    data: Vec<Bytes>,
    size: usize,
    end: Option<Result<(), StreamError>>,
    overflow: bool,
    /// Nobody waits for the next bytes, so the dispatcher need not see every piece at once.
    patient: bool,
}
impl Inbox {
    /// Returns whether to wake the dispatcher. It takes everything when it looks, and it looks at
    /// least every 25 ms while an answer is due.
    fn push(&mut self, data: Bytes) -> bool {
        let due = if self.patient { BATCH } else { 1 };
        let before = self.size;
        self.size += data.len();
        self.data.push(data);
        before < due && self.size >= due
    }
}
/// What Go's server puts into one frame.
const BATCH: usize = 32 << 10;
struct Delivery {
    inbox: Arc<Mutex<Inbox>>,
    left: u64,
    wake: Wake,
}
impl Sink for Delivery {
    fn head(&mut self, status: StatusCode, headers: HeaderMap, silence: Duration) -> bool {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.silence = silence;
        let duplicate = [
            "content-length",
            "content-range",
            "etag",
            "last-modified",
            "content-encoding",
        ]
        .iter()
        .any(|k| headers.get_all(*k).iter().nth(1).is_some());
        let length = Head::length(&headers);
        if duplicate || length.is_err() {
            inbox.overflow = true
        }
        inbox.head = Some(Head {
            code: status.as_u16(),
            headers,
            length: length.ok().flatten(),
            first_byte: Instant::now(),
            close: false,
            chunked: false,
        });
        drop(inbox);
        self.wake.lock().unwrap().unpark();
        status == 206 && !duplicate
    }
    fn data(&mut self, data: Bytes) -> bool {
        if data.is_empty() {
            return true;
        }
        let mut inbox = self.inbox.lock().unwrap();
        let keep = data.len() as u64 <= self.left;
        let wake = if keep {
            self.left -= data.len() as u64;
            inbox.push(data)
        } else {
            inbox.overflow = true;
            true
        };
        drop(inbox);
        if wake {
            self.wake.lock().unwrap().unpark();
        }
        keep
    }
    fn end(&mut self, r: Result<(), StreamError>) {
        self.inbox.lock().unwrap().end = Some(r);
        self.wake.lock().unwrap().unpark();
    }
}
/// Takes the last `n` bytes away and returns the first part of them.
fn cut_back(data: &mut Vec<Bytes>, mut n: usize) -> Option<Bytes> {
    let mut cut = None;
    while n > 0
        && let Some(mut last) = data.pop()
    {
        let k = n.min(last.len());
        n -= k;
        cut = Some(last.split_off(last.len() - k));
        if !last.is_empty() {
            data.push(last);
        }
    }
    cut
}
/// What is missing of an answer.
#[derive(Clone, Copy)]
pub(super) struct Unfinished {
    pub a: Asked,
    /// How many answers in a row brought next to nothing.
    pub continuations: u64,
    /// Since when requests for its first byte have failed.
    pub failing: RetryWindow,
}
impl Unfinished {
    pub fn new(a: Asked) -> Self {
        Self {
            a,
            continuations: 0,
            failing: RetryWindow::default(),
        }
    }
}
pub(super) struct Flight {
    pub a: Asked,
    pub line: usize,
    pub jump: bool,
    pub parallel: bool,
    /// What all connections had carried when it was sent.
    pub before: u64,
    pub pos: u64,
    pub continuations: u64,
    pub failing: RetryWindow,
    /// Where the answer ends. The reader may want less of it by now.
    pub promised: u64,
    pub answered: bool,
    pub last: Instant,
    held: Option<Bytes>,
    session: Session,
    id: usize,
    inbox: Arc<Mutex<Inbox>>,
    #[cfg(debug_assertions)]
    outage: Option<crate::outage::Request>,
}
impl Drop for Flight {
    fn drop(&mut self) {
        self.session.cancel(self.id)
    }
}
impl Flight {
    pub fn send(
        file: &File,
        link: &Link,
        line: usize,
        mut a: Asked,
        validator: Option<&Validator>,
        wake: &Wake,
        urgent: bool,
    ) -> Result<Self, Failure> {
        #[cfg(debug_assertions)]
        let _guard = crate::outage::Request::begin(&file.cancel).map_err(|_| Failure::Lost)?;
        let (generation, headers) = file.cancel.login.snapshot();
        a.generation = generation;
        let range = if a.suffix {
            format!("bytes=-{}", a.end - a.start)
        } else {
            format!("bytes={}-{}", a.start, a.end - 1)
        };
        let mut request = Request::get(file.target.uri.clone())
            .version(link.session.version())
            .header("range", range)
            .header("accept-encoding", "identity");
        // RFC 9218: one after the other, and what the reader waits for first.
        request = request.header("priority", if urgent { "u=1" } else { "u=4" });
        if let Some(v) = validator.and_then(|v| v.if_range.as_ref()) {
            request = request.header("if-range", v);
        }
        for (k, v) in headers {
            if File::app_header(&k, &v)?
                && !["keep-alive", "proxy-connection", "te"]
                    .iter()
                    .any(|h| k.eq_ignore_ascii_case(h))
            {
                request = request.header(k, v);
            }
        }
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let sink = Delivery {
            inbox: inbox.clone(),
            wake: wake.clone(),
            left: a.end - a.start,
        };
        a.sent = Instant::now();
        let id = link
            .session
            .request(
                request.body(()).map_err(|_| HttpErrorKind::InvalidInput)?,
                None,
                Box::new(sink),
            )
            .map_err(|_| Failure::Lost)?;
        file.stats.requests.fetch_add(1, Relaxed);
        Ok(Self {
            a,
            line,
            jump: urgent && a.index.is_none(),
            parallel: false,
            before: 0,
            pos: a.start,
            continuations: 0,
            failing: RetryWindow::default(),
            promised: a.end,
            answered: false,
            last: a.sent,
            held: None,
            session: link.session.clone(),
            id,
            inbox,
            #[cfg(debug_assertions)]
            outage: crate::outage::Request::current(),
        })
    }
    pub fn check(&self) -> Result<(), Failure> {
        #[cfg(debug_assertions)]
        if self.outage.as_ref().is_some_and(|r| r.check().is_err()) {
            return Err(Failure::Lost);
        }
        Ok(())
    }
    pub fn opening(&self) -> Result<Option<Head>, Problem> {
        self.check()?;
        let mut q = self.inbox.lock().unwrap();
        if q.overflow && q.head.as_ref().is_some_and(|h| h.code == 206) {
            return Err(Failure::Malformed.into());
        }
        if q.head.is_none()
            && let Some(Err(e)) = q.end
        {
            return Err(Problem::Stream(e));
        }
        Ok(q.head.take())
    }
    pub fn poll(
        &mut self,
        pipe: &Pipe,
        window: &mut RetryWindow,
        carried: u64,
    ) -> Result<bool, Problem> {
        self.check()?;
        let patient = self.patient(&pipe.lock());
        let mut q = {
            let mut inbox = self.inbox.lock().unwrap();
            let next = Inbox {
                patient,
                ..Default::default()
            };
            std::mem::replace(&mut *inbox, next)
        };
        if let Some(head) = q.head.take() {
            let h = status(&pipe.file, &self.session, head)?;
            let size = pipe.lock().size;
            let mut a = self.a;
            a.end = self.promised;
            let (_, end) = pipe.check_range(&h, &a, size)?;
            // A server can cap a 206. Keep the remaining cells reserved for its continuation.
            self.promised = end;
            pipe.lock().speed.answer(
                h.first_byte,
                h.first_byte.duration_since(self.a.sent),
                q.silence,
                carried.saturating_sub(self.before),
            );
            self.last = h.first_byte;
            self.answered = true;
        }
        if let Some(Ok(())) = q.end
            && let Some(held) = self.held.take()
        {
            q.push(held);
        }
        if q.overflow || q.size as u64 > self.promised - self.pos {
            return Err(Failure::Malformed.into());
        }
        let left = (self.a.end - self.pos) as usize;
        if self.answered && self.shortened() && q.size >= left {
            cut_back(&mut q.data, q.size - left);
            self.deliver(pipe, window, &q.data)?;
            return Ok(true);
        }
        if self.answered && q.size > 0 {
            // Hold the final byte until END_STREAM, including trailers.
            if !matches!(q.end, Some(Ok(()))) && self.pos + q.size as u64 == self.promised {
                self.held = cut_back(&mut q.data, 1);
            }
            if !q.data.is_empty() {
                self.deliver(pipe, window, &q.data)?;
            }
        }
        match q.end {
            Some(Err(e)) => Err(Problem::Stream(e)),
            Some(Ok(())) if self.pos != self.promised => Err(Problem::Stream(StreamError::Reset)),
            Some(Ok(())) => Ok(true),
            None => Ok(false),
        }
    }
    /// A later read tells the dispatcher, which looks here again.
    fn patient(&self, s: &State) -> bool {
        let playing = self.a.index.is_none() && !self.a.extra && !self.shortened();
        self.answered && playing && s.demand.is_none() && s.announced.waiting.is_none()
    }
    fn deliver(
        &mut self,
        p: &Pipe,
        window: &mut RetryWindow,
        data: &[Bytes],
    ) -> Result<(), Failure> {
        let mut s = p.lock();
        if s.closed {
            return Err(HttpErrorKind::Aborted.into());
        }
        let from = self.pos;
        let now = Instant::now();
        p.file.stats.body_time(now.duration_since(self.last));
        self.last = now;
        for part in data {
            s.deliver(&self.a, self.pos, part);
            self.pos += part.len() as u64;
        }
        let n = self.pos - from;
        s.count(self.line, n, now);
        p.file.stats.delivered.store(true, Relaxed);
        p.file.stats.bytes_received.fetch_add(n, Relaxed);
        #[cfg(feature = "http3")]
        if self.session.quic() {
            p.file.stats.http3_bytes.fetch_add(n, Relaxed);
        }
        window.progress(&p.file.cfg.retry, n);
        if s.announced
            .waiting
            .is_some_and(|at| (from..self.pos).contains(&at))
            || s.demand.is_some_and(|(at, _)| at >= from && at < self.pos)
        {
            p.cv.notify_all();
        }
        Ok(())
    }
    /// Leaves what comes after the next `n` bytes to other requests.
    pub fn shorten(&mut self, s: &mut State, n: u64) {
        let end = split_at(self.pos, n);
        if self.a.index.is_none() && !self.a.suffix && !self.a.extra && end < self.a.end {
            let mut rest = self.a;
            rest.start = end;
            rest.release(s);
            self.a.end = end;
        }
    }
    pub fn shortened(&self) -> bool {
        self.a.end < self.promised
    }
    pub fn unfinished(&self) -> Unfinished {
        Unfinished {
            a: self.remaining(),
            continuations: self.continuations,
            failing: self.failing,
        }
    }
    pub fn remaining(&self) -> Asked {
        let mut a = self.a;
        a.start = self.pos;
        if a.suffix {
            a.start = self.pos.max(self.a.start.next_multiple_of(CELL));
            a.suffix = false;
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_once_for_what_is_looked_at_together() {
        let part = |n| Bytes::from(vec![1; n]);
        let mut inbox = Inbox::default();
        assert_eq!(
            [5, 5, BATCH].map(|n| inbox.push(part(n))),
            [true, false, false]
        );
        assert_eq!(inbox.size, BATCH + 10);
        inbox = Inbox {
            patient: true,
            ..Default::default()
        };
        let sizes = [BATCH / 2, BATCH / 2 - 1, 1, BATCH];
        assert_eq!(
            sizes.map(|n| inbox.push(part(n))),
            [false, false, true, false]
        );
    }

    #[test]
    fn cuts_across_parts() {
        let parts = || vec![Bytes::from_static(b"abc"), Bytes::from_static(b"de")];
        let mut data = parts();
        assert_eq!(cut_back(&mut data, 0), None);
        assert_eq!(data, parts());
        assert_eq!(cut_back(&mut data, 1).unwrap(), "e");
        assert_eq!(data.concat(), b"abcd");
        cut_back(&mut data, 3);
        assert_eq!(data, ["a"]);
        cut_back(&mut data, 1);
        assert!(data.is_empty());
    }
}
