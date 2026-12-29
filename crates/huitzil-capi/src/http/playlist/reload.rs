// SPDX-License-Identifier: MPL-2.0
use std::time::{Duration, Instant};

/// RFC 8216 §6.3.4 measures from the start of the preceding request.
#[derive(Clone, Copy)]
pub(super) struct Reload {
    start: Instant,
    delay: Duration,
    count: usize,
}

impl Reload {
    pub fn new(start: Instant, target: u64, count: usize) -> Self {
        Self {
            start,
            delay: Duration::from_secs(target),
            count,
        }
    }
    pub fn begin(&mut self, now: Instant) -> bool {
        if now.duration_since(self.start) < self.delay {
            return false;
        }
        self.start = now;
        true
    }
    pub fn loaded(&mut self, target: u64, count: usize) {
        self.delay = Duration::from_secs(target);
        if count == self.count {
            self.delay /= 2;
        }
        self.count = count;
    }
}

#[test]
fn playlist_reload_intervals() {
    let t = Instant::now();
    let mut r = Reload::new(t, 3, 1);
    let at = |ms| t + Duration::from_millis(ms);
    assert!(!r.begin(at(2999)));
    assert!(r.begin(at(3000)));
    r.loaded(3, 1);
    assert!(!r.begin(at(4499)));
    assert!(r.begin(at(4500)));
    r.loaded(3, 2);
    assert!(!r.begin(at(7499)));
    assert!(r.begin(at(7500)));
}
