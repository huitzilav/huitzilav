// SPDX-License-Identifier: MPL-2.0
// An extra connection must earn its first piece by connecting. Keep its receiver asleep
// between trials so that a later trial cannot start a second dial for the same slot. The same goes
// for one of the first three that the server refuses while another one works.
use super::*;

#[derive(Default)]
pub(super) struct Backoff {
    delay: Duration,
    until: Option<Instant>,
}

impl Backoff {
    pub fn failed(&mut self, now: Instant) {
        self.delay = (2 * self.delay).clamp(Duration::from_secs(1), Duration::from_secs(60));
        self.until = Some(now + self.delay);
    }

    #[cfg(feature = "http2")]
    pub fn ready(&self, now: Instant) -> bool {
        self.until.is_none_or(|t| now >= t)
    }

    #[cfg(feature = "http2")]
    pub fn closed(&mut self, now: Instant) {
        self.until = Some(now + Duration::from_secs(60));
    }

    pub fn waiting(&self) -> bool {
        self.until.is_some()
    }

    pub fn completed(&mut self) {
        *self = Self::default();
    }
}

impl Pipe {
    pub(super) fn connect_extra(&self, i: usize, backoff: &mut Backoff) -> Option<Reader> {
        let mut s = self.lock();
        while !s.closed && !self.file.cancel.is_cancelled() {
            if i >= s.speed.links().max(BASE) || s.error.is_some() {
                s = self.wait_line(s);
                continue;
            }
            if let Some(left) = backoff
                .until
                .and_then(|t| t.checked_duration_since(Instant::now()))
            {
                (s, _) = self
                    .parked
                    .lines
                    .wait_timeout(s, left)
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }
            drop(s);
            if let Ok(c) = self.file.fresh() {
                return Some(super::receive::input(c));
            }
            backoff.failed(Instant::now());
            s = self.lock();
        }
        None
    }
}

#[test]
fn extra_backoff() {
    let mut b = Backoff::default();
    let mut t = Instant::now();
    for delay in [1, 2, 4, 8, 16, 32, 60, 60] {
        b.failed(t);
        t += Duration::from_secs(delay);
        assert_eq!(b.until, Some(t));
    }
    b.completed();
    assert!(b.until.is_none());
    b.failed(t);
    assert_eq!(b.until, Some(t + Duration::from_secs(1)));
}
