// SPDX-License-Identifier: MPL-2.0
use std::time::{Duration, Instant};

/// RFC 8216 §6.3.4 measures from the start of the preceding request.
#[derive(Clone, Copy)]
pub(super) struct Reload {
    start: Instant,
    delay: Duration,
    end: u128,
}

impl Reload {
    pub fn new(start: Instant, target: u64, end: u128) -> Self {
        Self {
            start,
            delay: Duration::from_secs(target),
            end,
        }
    }
    pub fn begin(&mut self, now: Instant) -> bool {
        if now.duration_since(self.start) < self.delay {
            return false;
        }
        self.start = now;
        true
    }
    pub fn loaded(&mut self, target: u64, end: u128) {
        self.delay = Duration::from_secs(target);
        if end == self.end {
            self.delay /= 2;
        }
        self.end = end;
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

pub(super) fn end(list: &huitzil_hls::MediaPlaylist) -> u128 {
    u128::from(list.media_sequence) + list.segments.len() as u128
}
