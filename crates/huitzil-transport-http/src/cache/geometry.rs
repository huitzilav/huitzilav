// SPDX-License-Identifier: MPL-2.0
use super::HttpConfig;

// HTTP-D36: keep queue, flight, and eviction keys in the same units throughout
// playback. Only the grouping of those units into HTTP requests changes.
impl HttpConfig {
    pub(super) fn demand_pieces(&self) -> u64 {
        let limit = (self.block_size / self.open_granule_bytes.max(1)).clamp(1, 64);
        u64::from(
            (1..=limit)
                .rev()
                .find(|n| self.block_size.is_multiple_of(*n))
                .unwrap_or(1),
        )
    }

    // HTTP-D45: subdivide each demand unit evenly, keeping the 64-piece
    // bound and the original alignment for nonstandard block sizes.
    pub(super) fn demand_width(&self) -> u64 {
        let units = self.demand_pieces();
        let bytes = u64::from(self.block_size.max(1)) / units;
        let limit = (bytes / 16384).min(64 / units);
        (2..=limit)
            .rev()
            .find(|n| bytes.is_multiple_of(*n))
            .unwrap_or(1)
    }

    pub(super) fn pieces(&self) -> u64 {
        self.demand_pieces() * self.demand_width()
    }

    pub(super) fn granule(&self) -> u64 {
        u64::from(self.block_size.max(1)) / self.pieces()
    }

    pub(super) fn slots(&self) -> usize {
        (self.cache_blocks.max(1) as usize).saturating_mul(self.pieces() as usize)
    }
}
