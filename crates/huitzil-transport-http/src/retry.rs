// SPDX-License-Identifier: MPL-2.0
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::http::{CancelInner, HttpFailure, StatsInner, backoff_delay};
use crate::{HttpErrorKind, RetryPolicy};

/// One budget across GET failures and short bodies, until useful progress.
#[derive(Clone, Copy, Default)]
pub(crate) struct RetryWindow {
    started: Option<Instant>,
    /// The latest kind of failure and since when there was no other kind in between.
    kind: Option<(Kind, Instant)>,
    missing_since: Option<Instant>,
    failures: u32,
    bytes: u64,
    /// Whether any payload bytes have been delivered in this stream's lifetime.
    delivered_any: bool,
    /// By how much a try came before its time, see `hurried`.
    early: Option<Duration>,
}

/// Failures with a time limit of their own, see `RetryPolicy`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Throttle,
    Origin,
    MidStream,
    Other,
}

impl RetryWindow {
    pub fn progress(&mut self, policy: &RetryPolicy, bytes: u64) {
        if bytes > 0 {
            // The server does not refuse everything.
            self.early = None;
            self.delivered_any = true;
        }
        if self.started.is_some() {
            self.bytes = self.bytes.saturating_add(bytes);
            if self.bytes >= policy.progress_reset_bytes {
                let delivered = self.delivered_any;
                *self = Self {
                    delivered_any: delivered,
                    ..Self::default()
                };
            }
        }
        // Completing the requested range drops the window altogether.
    }

    fn remaining(&self, policy: &RetryPolicy, now: Instant, status: Option<u16>) -> Duration {
        let left = |ms, since: Option<Instant>| {
            let spent = since.map_or(Duration::ZERO, |start| now.duration_since(start));
            Duration::from_millis(ms).saturating_sub(spent)
        };
        let mut all = left(policy.total_window_ms, self.started);
        let kind = self.kind_of(status);
        let own = match kind {
            Kind::Throttle => policy.throttle_window_ms,
            Kind::Origin => policy.origin_error_window_ms,
            Kind::MidStream => policy.mid_stream_window_ms,
            Kind::Other => None,
        };
        if let Some(ms) = own {
            // HTTP-D112: the time other failures took doesn't count.
            let since = self.kind.filter(|(k, _)| *k == kind).map(|(_, at)| at);
            all = all.min(left(ms, since));
        }
        if status == Some(404)
            && let Some(start) = self.missing_since
        {
            all = all.min(left(30_000, Some(start)));
        }
        all
    }

    fn kind_of(&self, status: Option<u16>) -> Kind {
        match status {
            Some(429 | 503 | 509) => Kind::Throttle,
            Some(500..=599) => Kind::Origin,
            None if self.delivered_any => Kind::MidStream,
            None => Kind::Origin,
            _ => Kind::Other,
        }
    }

    fn delay(
        &mut self,
        policy: &RetryPolicy,
        now: Instant,
        status: Option<u16>,
        after: Option<Duration>,
        seed: u64,
    ) -> Option<Duration> {
        self.started.get_or_insert(now);
        let kind = self.kind_of(status);
        if self.kind.is_none_or(|(k, _)| k != kind) {
            self.kind = Some((kind, now));
        }
        if status == Some(404) {
            self.missing_since.get_or_insert(now);
        }
        self.failures = self.failures.saturating_add(1);
        let early = self.early.as_mut().map(std::mem::take).unwrap_or_default();
        let left = self.remaining(policy, now, status);
        if left.is_zero() || (policy.max_attempts != 0 && self.failures >= policy.max_attempts) {
            return None;
        }
        Some(
            // With no attempt limit, zero or a past date must not become a busy loop.
            after
                .filter(|d| !d.is_zero())
                .unwrap_or_else(|| early + backoff_delay(policy, self.failures - 1, seed))
                .min(left),
        )
    }

    /// Counts a failure that needs no pause before the next try. False when that was the last one.
    /// The first failure always gets another try.
    pub fn again(&mut self, policy: &RetryPolicy, now: Instant) -> bool {
        let first = self.started.is_none();
        self.delay(policy, now, None, None, 0).is_some() || first
    }

    /// The next try goes out `left` before its time. The pause after it is longer by as much, and
    /// there is no other early try until there was progress. So there are never more tries in all.
    pub fn hurried(&mut self, left: Duration) {
        self.early = Some(left);
    }
    pub fn may_hurry(&self) -> bool {
        self.early.is_none()
    }

    /// How long to wait before the next try.
    pub fn pause(
        &mut self,
        policy: &RetryPolicy,
        stats: &StatsInner,
        status: Option<u16>,
        after: Option<Duration>,
    ) -> Result<Duration, HttpFailure> {
        let seed = stats.requests.load(Ordering::Relaxed);
        let delay = self
            .delay(policy, Instant::now(), status, after, seed)
            .ok_or_else(|| exhausted(status))?;
        stats.retries.fetch_add(1, Ordering::Relaxed);
        Ok(delay)
    }

    /// Whether there is time for one more try after the pause.
    pub fn check(&self, policy: &RetryPolicy, status: Option<u16>) -> Result<(), HttpFailure> {
        if self.remaining(policy, Instant::now(), status).is_zero() {
            return Err(exhausted(status));
        }
        Ok(())
    }

    pub fn wait(
        &mut self,
        policy: &RetryPolicy,
        stats: &StatsInner,
        cancel: &CancelInner,
        abort: Option<&AtomicBool>,
        status: Option<u16>,
        after: Option<Duration>,
    ) -> Result<(), HttpFailure> {
        let delay = self.pause(policy, stats, status, after)?;
        if !cancel.sleep_or_stop(delay, abort) {
            return Err(HttpFailure::from_kind(HttpErrorKind::Aborted));
        }
        self.check(policy, status)
    }
}

fn exhausted(status: Option<u16>) -> HttpFailure {
    HttpFailure::from_kind(if status == Some(404) {
        HttpErrorKind::NotFound
    } else {
        HttpErrorKind::RetryExhausted {
            last_status: status,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_without_a_pause_end_with_the_window() {
        let t = Instant::now();
        let mut w = RetryWindow::default();
        let mut p = RetryPolicy {
            total_window_ms: 1000,
            ..Default::default()
        };
        assert!([0, 0, 999].map(|ms| w.again(&p, t + Duration::from_millis(ms))) == [true; 3]);
        assert!(!w.again(&p, t + Duration::from_secs(1)));
        w = RetryWindow::default();
        p.max_attempts = 1;
        assert!(w.again(&p, t));
        assert!(!w.again(&p, t));
    }

    #[test]
    fn differentiated_live_retry_budgets() {
        let t = Instant::now();
        let p = RetryPolicy::live();

        // Initial open transport error: capped at 12 s.
        let mut w = RetryWindow::default();
        assert!(w.delay(&p, t, None, None, 0).is_some());
        assert!(
            w.delay(&p, t + Duration::from_secs(11), None, None, 0)
                .is_some()
        );
        assert!(
            w.delay(&p, t + Duration::from_secs(12), None, None, 0)
                .is_none()
        );

        // Mid-stream transport error after bytes delivered: allowed up to 28 s.
        let mut w = RetryWindow::default();
        w.progress(&p, 1024);
        assert!(w.delay(&p, t, None, None, 0).is_some());
        assert!(
            w.delay(&p, t + Duration::from_secs(20), None, None, 0)
                .is_some()
        );
        assert!(
            w.delay(&p, t + Duration::from_secs(28), None, None, 0)
                .is_none()
        );

        // 503 throttling: allowed up to 60 s; 502 origin error: capped at 12 s.
        let mut w = RetryWindow::default();
        assert!(w.delay(&p, t, Some(503), None, 0).is_some());
        assert!(
            w.delay(&p, t + Duration::from_secs(45), Some(503), None, 0)
                .is_some()
        );
        // HTTP-D112: the 12 s count from the first 502, not from the first 503.
        let mut origin = |s| w.delay(&p, t + Duration::from_secs(s), Some(502), None, 0);
        assert!(origin(45).is_some());
        assert!(origin(56).is_some());
        assert!(origin(57).is_none());
    }

    /// HTTP-D112: a server that is back after a lost link isn't given up at its first error.
    #[test]
    fn another_kind_of_failure_gets_its_own_time() {
        let t = Instant::now();
        let p = RetryPolicy::live();
        let mut w = RetryWindow::default();
        w.progress(&p, 1024);
        assert!(w.delay(&p, t, None, None, 0).is_some());
        let mut at = |s, status| w.delay(&p, t + Duration::from_secs(s), status, None, 0);
        assert!(at(20, None).is_some());
        assert!(at(21, Some(502)).is_some());
        assert!(at(32, Some(502)).is_some());
        assert!(at(40, None).is_some());
        // The overall limit still counts from the first failure.
        assert!(at(59, Some(503)).is_some());
        assert!(at(60, Some(502)).is_none());
    }

    /// A server that refuses everything gets the later requests at the same times as without it.
    #[test]
    fn a_hurried_try_is_not_one_more() {
        let p = RetryPolicy::default();
        let t = Instant::now();
        let tries = |hurry: bool| {
            let mut w = RetryWindow::default();
            let mut at = Duration::ZERO;
            (0..5).fold(vec![], |mut tries, _| {
                let delay = w.delay(&p, t + at, Some(503), None, 1).unwrap();
                let early = if hurry && w.may_hurry() {
                    delay / 2
                } else {
                    Duration::ZERO
                };
                if !early.is_zero() {
                    w.hurried(early);
                }
                at += delay - early;
                tries.push(at);
                tries
            })
        };
        let (usual, hurried) = (tries(false), tries(true));
        assert!(hurried[0] < usual[0]);
        assert_eq!(hurried[1..], usual[1..]);
    }

    #[test]
    fn retry_progress_accumulates_across_drops() {
        let mut w = RetryWindow::default();
        let p = RetryPolicy::default();
        let t = Instant::now();
        let first = w.delay(&p, t, Some(503), None, 1).unwrap();
        for i in 1..120 {
            w.progress(&p, 512);
            let delay = w
                .delay(&p, t + Duration::from_secs(i), None, None, 1)
                .unwrap();
            assert!(delay > first && delay <= Duration::from_secs(4));
        }
        assert_eq!(
            w.delay(&p, t + Duration::from_secs(120), None, None, 1),
            None
        );
        w.progress(&p, 9 * 512);
        assert_eq!(
            w.delay(&p, t + Duration::from_secs(121), None, None, 1),
            Some(first)
        );
    }

    #[test]
    fn retry_503_keeps_its_budget_after_a_404() {
        let mut w = RetryWindow::default();
        let p = RetryPolicy::default();
        let t = Instant::now();
        assert!(w.delay(&p, t, Some(404), None, 1).is_some());
        let later = t + Duration::from_secs(29);
        assert_eq!(
            w.delay(&p, later, Some(503), Some(Duration::from_secs(10)), 1),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            w.delay(&p, later + Duration::from_secs(10), Some(404), None, 1),
            None
        );
    }

    #[test]
    fn retry_missing_source_has_shorter_deadline() {
        let mut w = RetryWindow::default();
        let p = RetryPolicy::default();
        let t = Instant::now();
        let mut missing = |s| {
            w.delay(
                &p,
                t + Duration::from_secs(s),
                Some(404),
                Some(Duration::from_secs(10)),
                1,
            )
        };
        assert_eq!(missing(0), Some(Duration::from_secs(10)));
        assert_eq!(missing(29), Some(Duration::from_secs(1)));
        assert_eq!(missing(30), None);
    }
    #[test]
    fn retry_after_zero_still_backs_off() {
        let mut w = RetryWindow::default();
        let p = RetryPolicy::default();
        let t = Instant::now();
        let zero = Some(Duration::ZERO);
        let first = w.delay(&p, t, Some(503), zero, 1).unwrap();
        let second = w.delay(&p, t, Some(503), zero, 1).unwrap();
        assert!(first >= Duration::from_millis(187) && second > first);
    }
}
