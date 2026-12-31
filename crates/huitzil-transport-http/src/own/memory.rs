// SPDX-License-Identifier: MPL-2.0
//! HTTP-D94. When the system has no memory left, the film goes on with less in hand.
use super::*;

/// So long nothing may be refused before more is loaded ahead again.
const QUIET: Duration = Duration::from_secs(10);
/// What was read already and stays for a jump back, unless the host wants less (HTTP-D115).
pub(super) const HISTORY: u64 = 16 << 20;
const LEAST: u64 = 1 << 20;

#[derive(Default)]
pub(super) struct Shortage {
    /// When a block was last refused, and what may be loaded ahead otherwise.
    last: Option<(Instant, u64)>,
    /// When the planner last looked.
    seen: Option<Instant>,
    /// So many blocks are refused next.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(super) deny: u32,
}

impl State {
    /// How much stays of what was read already.
    pub(super) fn keep(&mut self, bytes: u32) {
        self.history = u64::from(bytes).clamp(LEAST, HISTORY);
    }
    /// What each reader may load ahead from now on.
    pub(super) fn resize(&mut self, ahead: u64) {
        (self.ahead, self.shortage.last) = (ahead, None);
        self.spare.clear();
        self.trim();
    }
    /// How many cells there may be.
    pub(super) fn most(&self) -> usize {
        let history = match self.shortage.last {
            None => self.history,
            // It would grow until the next refusal.
            Some(_) => (self.ahead / 4).clamp(LEAST, self.history),
        };
        ((self.ahead + history) / CELL) as usize
    }
    /// Memory for the bytes of a cell.
    pub(super) fn block(&mut self, len: usize) -> Vec<u8> {
        if len == CELL as usize
            && let Some(block) = self.spare.pop()
        {
            return block;
        }
        let mut block = Vec::new();
        if self.granted(&mut block, len) {
            return block;
        }
        let full = self.shortage.last.map_or(self.ahead, |l| l.1);
        let now = self.shortage.seen.unwrap_or_else(Instant::now);
        self.shortage.last = Some((now, full));
        let held = self.cells.len() as u64 * CELL;
        self.ahead = self.ahead.min((held / 2).max(LEAST));
        // Everything that was read already. Others in the program need memory as well.
        self.make_room(0);
        if self.granted(&mut block, len) {
            return block;
        }
        if let Some(k) = self.farthest(len)
            && let Some(cell) = self.cells.remove(&k)
        {
            self.recount(k);
            block = cell.data;
            block.clear();
        }
        // With next to nothing in hand there is no other way, and a refusal ends the program.
        block.reserve_exact(len);
        block
    }
    fn granted(&mut self, block: &mut Vec<u8>, len: usize) -> bool {
        #[cfg(any(test, feature = "fuzzing"))]
        if let Some(rest) = self.shortage.deny.checked_sub(1) {
            self.shortage.deny = rest;
            return false;
        }
        block.try_reserve_exact(len).is_ok()
    }
    /// The cell that its reader needs last, but none that is needed right away.
    fn farthest(&self, len: usize) -> Option<u64> {
        let distance = |k: u64| {
            let active = self.runs.iter().filter(|r| r.active);
            active.filter_map(|r| k.checked_sub(r.pos / CELL)).min()
        };
        self.cells
            .iter()
            .filter(|(k, c)| **k >= PINNED && !c.flying && c.data.capacity() >= len)
            .filter_map(|(&k, _)| Some((distance(k)?, k)))
            .filter(|(distance, _)| *distance >= 2)
            .max()
            .map(|(_, k)| k)
    }
    /// Goes back to the old amount step by step once memory is there again.
    pub(super) fn regrow(&mut self, now: Instant) {
        self.shortage.seen = Some(now);
        if let Some((last, full)) = self.shortage.last
            && now.saturating_duration_since(last) >= QUIET
        {
            self.ahead = self.ahead.saturating_mul(2).min(full);
            self.shortage.last = (self.ahead < full).then_some((now, full));
        }
    }
}
