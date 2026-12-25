// SPDX-License-Identifier: MPL-2.0
//! HTTP-D48/D59. Count bytes actually returned. Small forward gaps add no bytes.
use crate::SIDE_LIMIT;

#[derive(Default)]
pub(crate) struct Run {
    end: u64,
    bytes: u64,
}

impl Run {
    fn continues(&self, offset: u64) -> bool {
        self.bytes != 0 && offset >= self.end && offset - self.end <= SIDE_LIMIT
    }

    pub fn record(&mut self, offset: u64, n: usize) -> u64 {
        if !self.continues(offset) {
            self.bytes = 0;
        }
        self.end = offset.saturating_add(n as u64);
        self.bytes = self.bytes.saturating_add(n as u64);
        self.bytes
    }

    pub fn ready(&self) -> bool {
        self.bytes >= 256 * 1024
    }
}

pub(crate) enum Handoff {
    Sequential,
    SideReads,
    Direct(u64),
}
