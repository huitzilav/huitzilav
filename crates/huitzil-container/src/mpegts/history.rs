// SPDX-License-Identifier: MPL-2.0
//! TS-D46: predict a read window only. Landing still scans actual packets.
use super::{QueuedPacket, SEEK_BACKSTEP_MAX_BYTES};

#[derive(Default)]
pub(super) struct History {
    pub video: Option<u32>,
    pts: [i64; 8],
    count: usize,
    lead: i64,
}

impl History {
    pub fn record(&mut self, packet: &QueuedPacket) {
        if Some(packet.track_id) != self.video || !packet.keyframe {
            return;
        }
        let Some(pts) = packet.pts else { return };
        if self.pts[..self.count].contains(&pts) {
            return;
        }
        self.pts.rotate_right(1);
        self.pts[0] = pts;
        self.count = (self.count + 1).min(self.pts.len());
        self.lead = pts.saturating_sub(packet.dts.unwrap_or(pts)).max(0);
    }

    fn predicted_dts(&self, target: i64) -> Option<i64> {
        if self.count < 3 {
            return None;
        }
        let mut times = self.pts;
        let times = &mut times[..self.count];
        times.sort_unstable();
        let mut gaps = times.windows(2).map(|w| w[1].abs_diff(w[0]));
        let period = gaps.clone().min()?;
        // Seeks can skip whole GOPs.
        if gaps.clone().filter(|&g| g == period).count() < 2 || gaps.any(|g| g % period != 0) {
            return None;
        }
        let age = target
            .checked_sub(times[0])?
            .rem_euclid(i64::try_from(period).ok()?);
        target.checked_sub(age)?.checked_sub(self.lead)
    }

    pub fn window(
        &self,
        target: i64,
        estimate: u64,
        span: u64,
        ticks: u128,
    ) -> Option<std::ops::Range<u64>> {
        let age = target.abs_diff(self.predicted_dts(target)?);
        let distance = u64::try_from(u128::from(span) * u128::from(age) / ticks).ok()?;
        if distance > SEEK_BACKSTEP_MAX_BYTES {
            return None;
        }
        Some(estimate.saturating_sub(distance + 96 * 1024)..estimate.saturating_add(512 * 1024))
    }
}
