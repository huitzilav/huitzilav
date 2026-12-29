// SPDX-License-Identifier: MPL-2.0
//! PKS-D08. Only condition-variable sleep consumes the reload budget.
use crate::{net::Bridge, source::Shared, types::*};
use huitzil::ffi::HlsInfo;
use std::time::{Duration, Instant};

pub struct Timing {
    pub minimum: Duration,
    pub maximum: Duration,
    pub opening: u64,
    pub slow: Duration,
}
#[cfg(not(test))]
pub const TIMING: Timing = Timing {
    minimum: Duration::from_millis(250),
    maximum: Duration::from_secs(5),
    opening: 2_000_000,
    slow: Duration::from_secs(5),
};
#[derive(Default)]
pub struct Budget {
    spent: Duration,
    count: u64,
    pub interval: Duration,
}
impl Budget {
    pub fn observe(&mut self, b: &Bridge, start: Instant, info: HlsInfo) -> Result<(), i32> {
        if b.panic.get() {
            return Err(INTERNAL);
        }
        self.interval =
            Duration::from_micros(info.target_duration_us).clamp(TIMING.minimum, TIMING.maximum);
        let slow = b.last_list.get() >= start && start.elapsed() > TIMING.slow;
        if slow || info.segment_count > self.count {
            self.spent = Duration::ZERO
        }
        self.count = info.segment_count;
        Ok(())
    }
    pub fn pause(&mut self, s: &Shared, i: HlsInfo) -> Result<(), i32> {
        let ms = s.config.list_wait_ms;
        let total = Duration::from_millis(if ms == 0 { 60000 } else { ms.into() });
        let delay = Duration::from_micros(i.target_duration_us / 2)
            .clamp(TIMING.minimum, TIMING.maximum)
            .min(total.saturating_sub(self.spent));
        let mut g = s.lock();
        if g.cancelled {
            return Err(CANCELLED);
        }
        if g.seek.is_some() {
            return Ok(());
        }
        if delay.is_zero() {
            return Err(STALLED);
        }
        g.phase = WAITING;
        let start = Instant::now();
        let (mut g, _) = s
            .changed
            .wait_timeout_while(g, delay, |g| !g.cancelled && g.seek.is_none())
            .unwrap_or_else(|p| p.into_inner());
        self.spent += start.elapsed();
        if g.cancelled {
            return Err(CANCELLED);
        }
        g.phase = WORKING;
        Ok(())
    }
}

#[cfg(test)]
pub const TIMING: Timing = Timing {
    minimum: Duration::from_millis(2),
    maximum: Duration::from_millis(10),
    opening: 2_000_000,
    slow: Duration::from_millis(100),
};
