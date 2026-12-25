// SPDX-License-Identifier: MPL-2.0
//! What is on its way when a skip comes (HTTP-D74). A cancelled answer still delivers what the
//! server was allowed to send, and on HTTP/2 the new place waits behind that. So while plenty is in
//! hand, less may be under way. A ping on the film's own connection waits behind the same data, so
//! it shows how long the answer to a skip would wait.
use std::time::Duration;

/// Never less than this, or a pause in sending stops the film.
const LEAST: u64 = 256 << 10;
const MOST: u64 = 16 << 20;
/// From one ping to the next. On a near line answers come much sooner.
#[cfg(feature = "http2")]
pub(super) const AGAIN: Duration = Duration::from_millis(100);

/// How much one connection may have under way while plenty is in hand.
#[derive(Clone, Copy, Default)]
pub(super) struct Backlog {
    limit: Option<u64>,
    /// The limit has just been lowered. The next ping still waits behind what came before that.
    lowered: bool,
}

impl Backlog {
    pub fn limit(self) -> Option<u64> {
        self.limit
    }
    /// Plenty is in hand from now on. `peak` is what the connection brings in a round trip at best,
    /// `window` what may be under way otherwise.
    pub fn begin(&mut self, peak: u64, window: u64) {
        self.limit.get_or_insert(peak.min(window).max(LEAST));
    }
    /// A ping took so long, and at some time the connection brought nothing for `silence`. `way` is
    /// the round trip of the network, `window` what may be under way now.
    pub fn echo(&mut self, window: u64, way: Duration, took: Duration, silence: Duration) {
        let target = way.mul_f64(1.25) + Duration::from_millis(5);
        // Behind other data a ping waits while that keeps coming. After a lost packet everything
        // waits, and with less under way that would not be any shorter.
        let lost = silence >= took.saturating_sub(way).mul_f64(0.6);
        let next = if took <= target {
            window / 10 * 11
        } else if lost || self.lowered {
            self.lowered = false;
            return;
        } else {
            let share = target.as_secs_f64() / took.as_secs_f64();
            (window as f64 * share.max(0.5)) as u64
        };
        self.lowered = took > target;
        self.limit = Some(next.clamp(LEAST, MOST));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    const WINDOW: u64 = 8 << 20;

    fn begun() -> Backlog {
        let mut b = Backlog::default();
        assert_eq!(b.limit(), None);
        b.begin(WINDOW, 2 * WINDOW);
        b
    }

    #[test]
    fn begins_with_a_round_trip() {
        for (peak, window, expected) in [
            (4 << 20, 6 << 20, 4 << 20),
            (4 << 20, 2 << 20, 2 << 20),
            (1000, 2 << 20, LEAST),
        ] {
            let mut b = Backlog::default();
            b.begin(peak, window);
            assert_eq!(b.limit(), Some(expected));
            b.begin(2 * peak, 2 * window);
            assert_eq!(b.limit(), Some(expected));
        }
    }

    #[test]
    fn a_queue_gets_shorter() {
        let mut b = begun();
        // 130 ms of way and 70 behind other data.
        b.echo(WINDOW, ms(130), ms(200), ms(10));
        let less = b.limit().unwrap();
        assert!((WINDOW * 3 / 4..WINDOW * 9 / 10).contains(&less), "{less}");
        // This one was still behind the old amount.
        b.echo(less, ms(130), ms(200), ms(10));
        assert_eq!(b.limit(), Some(less));
        b.echo(less, ms(130), ms(1000), ms(10));
        assert_eq!(b.limit(), Some(less / 2));
        for _ in 0..40 {
            b.echo(b.limit().unwrap(), ms(130), ms(1000), ms(10));
        }
        assert_eq!(b.limit(), Some(LEAST));
    }

    #[test]
    fn a_lost_packet_changes_nothing() {
        let mut b = begun();
        for (took, silence) in [(265, 130), (580, 440)] {
            b.echo(WINDOW, ms(130), ms(took), ms(silence));
            assert_eq!(b.limit(), Some(WINDOW));
        }
    }

    #[test]
    fn grows_as_long_as_nothing_waits() {
        let mut b = begun();
        b.echo(WINDOW, ms(130), ms(135), ms(20));
        let more = b.limit().unwrap();
        assert!((WINDOW + WINDOW / 11..=WINDOW * 11 / 10).contains(&more));
        for _ in 0..20 {
            b.echo(b.limit().unwrap(), ms(130), ms(135), ms(20));
        }
        assert_eq!(b.limit(), Some(MOST));
    }
}
