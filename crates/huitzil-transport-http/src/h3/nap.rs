// SPDX-License-Identifier: MPL-2.0
//! How long to sleep until a timer ends, on systems that wake a waiting thread late.
use std::time::Duration;

/// Windows ends a wait with a timeout only at a tick of its clock, by default every 15.6 ms.
/// `thread::sleep` is exact there from Windows 10, version 1803, but nothing can end it early.
pub(super) const TICK: Duration = if cfg!(windows) {
    Duration::from_millis(16)
} else {
    Duration::ZERO
};
const SHORT: Duration = Duration::from_millis(1);
/// A short sleep of this length wasn't exact.
pub(super) const LATE: Duration = Duration::from_millis(5);

#[derive(Debug, PartialEq)]
pub(super) enum Nap {
    /// Ends early when something comes.
    Park(Duration),
    /// Short enough that nothing has to end it.
    Sleep(Duration),
}

/// The next step on the way to a timer that ends after `left`.
pub(super) fn nap(left: Duration, tick: Duration) -> Nap {
    match left.checked_sub(tick) {
        Some(sure) if !sure.is_zero() => Nap::Park(sure),
        _ => Nap::Sleep(left.min(SHORT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 25 ms is what RFC 9000, section 18.2 allows for an acknowledgement.
    #[test]
    fn timers_end_in_time_though_waits_end_at_a_tick() {
        const WINDOWS: Duration = Duration::from_micros(15_625);
        for ms in 1..60 {
            let due = Duration::from_millis(ms);
            for phase in (0..15_625).step_by(125).map(Duration::from_micros) {
                let mut now = phase;
                while now < phase + due {
                    now = match nap(phase + due - now, Duration::from_millis(16)) {
                        // The first tick at which the time is over.
                        Nap::Park(d) => {
                            WINDOWS * (now + d).as_nanos().div_ceil(WINDOWS.as_nanos()) as u32
                        }
                        Nap::Sleep(d) => now + d + Duration::from_micros(500),
                    };
                }
                let late = now - phase - due;
                assert!(
                    late < Duration::from_millis(1),
                    "{late:?} late after {due:?}"
                );
            }
        }
    }

    #[test]
    fn exact_systems_only_park() {
        let left = Duration::from_millis(1);
        assert_eq!(nap(left, Duration::ZERO), Nap::Park(left));
    }
}
