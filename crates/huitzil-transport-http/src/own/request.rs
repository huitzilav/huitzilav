// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::{http, redirect};
use std::io::BufRead;
use ureq::http::{HeaderName, HeaderValue};

fn read_head(r: &mut Reader, timeout: Duration) -> Result<Head, Failure> {
    r.get_mut().deadline = Some(Instant::now() + timeout);
    let head = Head::read(r)?;
    r.get_mut().deadline = None;
    Ok(head)
}

impl Asked {
    pub(super) fn new(start: u64, end: u64) -> Self {
        Self {
            start,
            end,
            origin: start,
            sent: Instant::now(),
            alone: true,
            generation: 0,
            spare: false,
            suffix: false,
            early: false,
            extra: false,
            index: None,
            before: 0,
        }
    }
    /// The last bytes of a file, whose place is known once its size is.
    pub(super) fn end(bytes: u64) -> Self {
        Self {
            suffix: true,
            ..Self::new(0, bytes)
        }
    }
    pub(super) fn spare() -> Self {
        Self {
            spare: true,
            ..Self::new(0, 1)
        }
    }
}

impl File {
    pub(super) fn key(&self) -> Origin {
        (self.target.tls, self.target.host.clone(), self.target.port)
    }
    pub(super) fn fresh(&self) -> Dial {
        Conn::open(&self.target, self)
    }
    pub(super) fn dial(&self) -> Dial {
        self.take().map_or_else(|| self.fresh(), Ok)
    }
    /// Ask at once, without waiting for the start of the file. If the server turns out not to
    /// serve ranges, or wants a login, the connection is dropped.
    pub(super) fn ask_early(&self, c: Arc<Conn>, mut a: Asked) -> Early {
        if !self.cfg.warm_open_connection || self.cancel.is_cancelled() {
            return (c, None);
        }
        let range = if a.suffix {
            format!("-{}", a.end)
        } else {
            String::from("0-0")
        };
        a.early = self.send(&c, &mut a, &range).is_ok();
        if !a.early {
            c.stop();
        }
        (c, Some(a))
    }
    pub(super) fn send(&self, c: &Conn, a: &mut Asked, range: &str) -> Result<(), Failure> {
        let (generation, headers) = self.cancel.login.snapshot();
        a.generation = generation;
        let message = self.message(&self.target, range, &headers, true)?;
        a.sent = Instant::now();
        self.stats.requests.fetch_add(1, Relaxed);
        if a.spare {
            self.stats.warmup_requests.fetch_add(1, Relaxed);
        }
        c.send(message.as_bytes())?;
        Ok(())
    }
    pub(super) fn message(
        &self,
        target: &Target,
        range: &str,
        headers: &[(String, String)],
        trusted: bool,
    ) -> Result<String, Failure> {
        let path = target
            .uri
            .path_and_query()
            .ok_or(HttpErrorKind::InvalidInput)?;
        let authority = target.uri.authority().ok_or(HttpErrorKind::InvalidInput)?;
        let mut msg = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nRange: bytes={range}\r\nAccept-Encoding: identity\r\n"
        );
        for (k, v) in headers {
            if !trusted && !k.eq_ignore_ascii_case("user-agent") {
                continue;
            }
            if !Self::app_header(k, v)? {
                continue;
            }
            msg.push_str(&format!("{k}: {v}\r\n"));
        }
        msg.push_str("\r\n");
        Ok(msg)
    }
    pub(super) fn app_header(k: &str, v: &str) -> Result<bool, Failure> {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|_| HttpErrorKind::InvalidInput)?;
        if matches!(
            name.as_str(),
            "host"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "range"
                | "if-range"
                | "accept-encoding"
                | "upgrade"
                | "trailer"
        ) {
            return Ok(false);
        }
        HeaderValue::from_str(v).map_err(|_| HttpErrorKind::InvalidInput)?;
        Ok(true)
    }
    /// How long a connection that has rested may take to answer.
    pub(super) fn patience(&self, rtt: Duration) -> Duration {
        patience(rtt, self.client.history.get(&self.key()).first)
    }
    /// How long it may be silent before a new one is dialed beside it (HTTP-D93).
    #[cfg(feature = "http2")]
    pub(super) fn doubt(&self, rtt: Duration) -> Duration {
        let think = self.client.history.get(&self.key()).first;
        Duration::from_millis(100).max(4 * rtt) + 2 * think
    }
    pub(super) fn head(
        &self,
        r: &mut Reader,
        a: &Asked,
        range: &str,
        track: impl Fn(Arc<Conn>) -> Result<(), Failure>,
    ) -> Result<Head, Failure> {
        let timeout = Duration::from_millis(self.client.config.read_timeout_ms.into());
        let first = if a.alone {
            timeout
        } else {
            timeout.min(Duration::from_secs(2))
        };
        let mut remaining = first;
        if r.get_ref().probing {
            let limit = self.patience(r.get_ref().conn.rtt);
            let start = Instant::now();
            r.get_mut().deadline = Some((a.sent + limit).min(start + first));
            if r.fill_buf()?.is_empty() {
                return Err(Failure::Lost);
            }
            r.get_mut().probing = false;
            remaining = first.saturating_sub(start.elapsed());
        }
        let mut h = read_head(r, remaining)?;
        let mut trusted = true;
        let mut current = self.target.uri.clone();
        let mut redirected = false;
        for _ in 0..redirect::MAX_REDIRECTS {
            if !matches!(h.code, 301 | 302 | 303 | 307 | 308) {
                break;
            }
            let Some(next) = h
                .field("location")
                .and_then(|v| redirect::resolve(&current, v))
            else {
                break;
            };
            trusted &= redirect::allow_hop(&self.target.uri, &current, &next, true);
            current = next.clone();
            let t = Target::new(next).ok_or(HttpErrorKind::InvalidInput)?;
            let (generation, headers) = self.cancel.login.snapshot();
            if generation != a.generation {
                return Err(Failure::Status(401, None));
            }
            let msg = self.message(&t, range, &headers, trusted)?;
            if self.cancel.is_cancelled() {
                return Err(HttpErrorKind::Aborted.into());
            }
            let c = Conn::open(&t, self)?;
            track(c.clone())?;
            c.send(msg.as_bytes())?;
            *r = Reader::with_capacity(64 << 10, Input::new(c));
            h = read_head(r, timeout)?;
            redirected = true;
        }
        h.close |= redirected;
        r.get_ref().conn.check()?;
        self.status(h, trusted)
    }
    pub(super) fn status(&self, h: Head, trusted: bool) -> Result<Head, Failure> {
        match h.code {
            200..=299 => Ok(h),
            401 if trusted => Err(Failure::Status(401, None)),
            401 => Err(HttpErrorKind::Unauthorized.into()),
            403 => Err(HttpErrorKind::Forbidden.into()),
            404 if !self.stats.delivered.load(Relaxed) => Err(HttpErrorKind::NotFound.into()),
            410 => Err(HttpErrorKind::Gone.into()),
            416 => Err(HttpErrorKind::RangeNotSatisfiable.into()),
            code if code == 404 || http::is_retryable_status(code) => Err(Failure::Status(
                code,
                h.field("retry-after")
                    .and_then(|v| http::parse_retry_after(v, 10000)),
            )),
            code => Err(HttpErrorKind::Status(code).into()),
        }
    }
    pub(super) fn retry(
        &self,
        f: Failure,
        a: &Asked,
        opening: bool,
        window: &mut RetryWindow,
        login: &mut bool,
    ) -> Result<(), Failure> {
        let pause = self.pause(f, a, opening, window, login)?;
        self.rest(&pause, window)
    }
    pub(super) fn rest(&self, pause: &Pause, window: &RetryWindow) -> Result<(), Failure> {
        if !self.cancel.sleep_or_stop(pause.delay, None) {
            return Err(HttpErrorKind::Aborted.into());
        }
        self.rested(pause, window)
    }
    /// The pause is over. Whether there is time for another try.
    pub(super) fn rested(&self, pause: &Pause, window: &RetryWindow) -> Result<(), Failure> {
        let checked = window.check(&pause.policy, pause.code);
        checked.map_err(|e| e.kind.into())
    }
    /// How long to wait after a failure before the next try.
    pub(super) fn pause(
        &self,
        f: Failure,
        a: &Asked,
        opening: bool,
        window: &mut RetryWindow,
        login: &mut bool,
    ) -> Result<Pause, Failure> {
        if self.cancel.is_cancelled() {
            return Err(HttpErrorKind::Aborted.into());
        }
        let (code, after) = match f {
            Failure::Fatal(_) | Failure::Malformed => return Err(f),
            Failure::Status(401, _) => {
                if !std::mem::replace(login, true)
                    && self
                        .cancel
                        .login
                        .refresh(a.generation, || self.cancel.is_cancelled())
                {
                    return Ok(Pause {
                        delay: Duration::ZERO,
                        crowded: false,
                        policy: self.cfg.retry,
                        code: None,
                    });
                }
                return Err(HttpErrorKind::Unauthorized.into());
            }
            Failure::Status(code, after) => (Some(code), after),
            _ => (None, None),
        };
        let mut policy = if opening {
            self.cfg.open_retry.unwrap_or(self.cfg.retry)
        } else {
            self.cfg.retry
        };
        if code.is_none() {
            // No server to spare here, and the line can be back at any moment.
            policy.backoff_cap_ms = policy.backoff_cap_ms.min(1000);
        }
        let delay = window
            .pause(&policy, &self.stats, code, after)
            .map_err(|e| Failure::from(e.kind))?;
        Ok(Pause {
            delay,
            crowded: matches!(code, Some(429 | 503)) && after.is_none(),
            policy,
            code,
        })
    }
    /// The answer to the first request. `end`: a connection that was asked for the end of the file.
    pub(super) fn first(
        &self,
        mut dial: Dial,
        a: &mut Asked,
        end: &mpsc::Receiver<Early>,
    ) -> Result<(Reader, Head), Failure> {
        let mut window = RetryWindow::default();
        let mut login = false;
        let range = format!("0-{}", a.end - 1);
        loop {
            let mut stale = false;
            let result = dial.and_then(|c| {
                let mut r = Reader::with_capacity(64 << 10, Input::new(c));
                let head = self
                    .send(&r.get_ref().conn, a, &range)
                    .and_then(|_| self.head(&mut r, a, &range, |_| Ok(())));
                stale = r.get_ref().probing;
                Ok((r, head?))
            });
            match result {
                Ok(pair) => return Ok(pair),
                Err(Failure::Lost | Failure::Timeout) if stale => {}
                Err(f) => {
                    let mut pause = self.pause(f, a, true, &mut window, &mut login)?;
                    // The server sends the end of the file first. That can wait. If its connection is
                    // not open yet, it is in the way of the next try, and stopped after that.
                    if pause.crowded
                        && let Ok((c, Some(_))) = end.recv_timeout(Duration::from_millis(25))
                    {
                        c.stop();
                        pause.shorten(&mut window);
                    }
                    self.rest(&pause, &window)?;
                }
            }
            dial = self.fresh();
        }
    }
}
/// The time before the next try.
pub(super) struct Pause {
    pub(super) delay: Duration,
    /// Perhaps the server only allows so many requests at a time (HTTP-D82). Then the next one can
    /// go out when an answer of ours has ended.
    pub(super) crowded: bool,
    policy: crate::RetryPolicy,
    code: Option<u16>,
}
impl Pause {
    /// The request of ours that was in the way is cancelled. It takes the server a moment to notice.
    pub(super) fn shorten(&mut self, window: &mut RetryWindow) {
        if self.crowded && window.may_hurry() {
            window.hurried(self.delay * 3 / 4);
            self.delay /= 4;
        }
    }
}
/// After this time a connection that has rested counts as dead. `think`: the server's own time.
pub(super) fn patience(rtt: Duration, think: Duration) -> Duration {
    Duration::from_secs(1).max(4 * rtt) + 2 * think
}
