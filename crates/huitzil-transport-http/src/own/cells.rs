// SPDX-License-Identifier: MPL-2.0
use super::*;
/// Where in cell `k` the data of a request from `start` on begins.
fn gap(start: u64, k: u64) -> u64 {
    start.saturating_sub(k * CELL)
}
impl State {
    pub(super) fn cursor(&mut self, offset: u64) -> usize {
        self.clock += 1;
        let clock = self.clock;
        let near = self
            .runs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                offset.saturating_add(256 << 10) >= r.pos && offset <= r.pos.saturating_add(2 << 20)
            })
            // An old cursor at the same place stays at rest.
            .min_by_key(|(_, r)| (r.pos.abs_diff(offset), std::cmp::Reverse(r.used)))
            .map(|(i, _)| i);
        let i = near.unwrap_or_else(|| {
            self.runs.iter_mut().for_each(|r| r.active = false);
            if self.runs.len() == 4 {
                let oldest = (0..4).min_by_key(|&i| self.runs[i].used).unwrap_or(0);
                self.runs.remove(oldest);
            }
            self.runs.push(Run {
                pos: offset,
                front: 0,
                ready: 0,
                consumed: 0,
                elsewhere: 0,
                active: true,
                filling: true,
                used: clock,
            });
            self.runs.len() - 1
        });
        self.moved |= !self.runs[i].active || self.runs[i].pos != offset || near.is_none();
        self.runs[i].used = clock;
        self.runs[i].active = true;
        if offset < self.runs[i].pos {
            (self.runs[i].front, self.runs[i].ready) = (0, 0);
        }
        self.runs[i].front = self.runs[i].front.max(offset / CELL);
        self.runs[i].pos = offset;
        i
    }
    /// Cursor `i` read `n` bytes up to `end`. One that nobody uses any more goes to rest.
    pub(super) fn consumed(&mut self, i: usize, end: u64, n: u64) {
        self.read += n;
        let patience = (self.ahead / 2).max(8 << 20);
        for (k, r) in self.runs.iter_mut().enumerate() {
            if k == i {
                r.pos = end;
                r.consumed += n;
                r.elsewhere = 0;
            } else {
                r.elsewhere += n;
                r.active &= r.elsewhere <= patience;
            }
        }
    }
    pub(super) fn reserve(&mut self, start: u64, end: u64) {
        for k in start / CELL..end.div_ceil(CELL) {
            let from = gap(start, k);
            if self.has_cell(k * CELL + from) {
                continue;
            }
            let cell = Cell {
                from,
                data: Vec::new(),
                flying: true,
                touched: self.clock,
            };
            if self.cells.insert(k, cell).is_some() {
                // It had a gap. Another cursor may have counted on the rest of it.
                self.recount(k);
            }
        }
        if self.target.is_some_and(|(at, _)| self.has_cell(at)) {
            self.target = None;
        }
        self.trim();
    }
    pub(super) fn trim(&mut self) {
        self.make_room(self.most());
    }
    pub(super) fn copy(&mut self, offset: u64, out: &mut [u8]) -> usize {
        let want = (out.len() as u64).min(self.size - offset);
        let clock = self.clock;
        let mut n = 0;
        while (n as u64) < want {
            let at = offset + n as u64;
            let Some(c) = self.cells.get_mut(&(at / CELL)) else {
                break;
            };
            c.touched = clock;
            let Some(part) = (at % CELL)
                .checked_sub(c.from)
                .and_then(|skip| c.data.get(skip as usize..))
                .filter(|p| !p.is_empty())
            else {
                break;
            };
            let k = part.len().min(want as usize - n);
            out[n..n + k].copy_from_slice(&part[..k]);
            n += k;
        }
        if n == 0
            && let Some((start, data)) = &self.extra
            && let Some(part) = offset
                .checked_sub(*start)
                .and_then(|skip| data.get(usize::try_from(skip).ok()?..))
        {
            n = part.len().min(want as usize);
            out[..n].copy_from_slice(&part[..n]);
        }
        n
    }
    fn evict_cell(&mut self, k: u64, cap: usize) {
        const SPARE_MAX: usize = 32;
        if let Some(mut cell) = self.cells.remove(&k)
            && cap > 0
            && self.spare.len() < SPARE_MAX
            && cell.data.capacity() == CELL as usize
        {
            cell.data.clear();
            self.spare.push(cell.data);
        }
        self.recount(k);
    }
    pub(super) fn make_room(&mut self, cap: usize) {
        if cap == 0 {
            self.spare.clear();
        }
        if self.cells.len() <= cap {
            return;
        }
        for r in self.runs.iter_mut().filter(|r| r.active) {
            r.advance(&self.cells);
        }
        let excess = self.cells.len() - cap;
        // The cursor in use keeps all it has ahead, the others keep their share. Otherwise one
        // that stays behind would hold everything after it.
        let used = self.runs.iter().map(|r| r.used).max();
        let active = self.runs.iter().filter(|r| r.active).count().max(1);
        let share = self.ahead.div_ceil(active as u64);
        let kept = |r: &Run| {
            let end = if Some(r.used) == used {
                r.front
            } else {
                r.front.min(r.pos.saturating_add(share).div_ceil(CELL))
            };
            r.pos / CELL..end
        };
        if excess == 1 {
            if let Some(k) = self
                .cells
                .iter()
                .filter(|(k, c)| {
                    !c.flying
                        && **k >= PINNED
                        && !self.runs.iter().any(|r| r.active && kept(r).contains(*k))
                })
                .min_by_key(|&(k, c)| (c.touched, *k))
                .map(|(&k, _)| k)
            {
                self.evict_cell(k, cap);
            }
            return;
        }
        let mut old = std::mem::take(&mut self.evict);
        old.clear();
        old.extend(
            self.cells
                .iter()
                .filter(|(k, c)| {
                    !c.flying
                        && **k >= PINNED
                        && !self.runs.iter().any(|r| r.active && kept(r).contains(*k))
                })
                .map(|(&k, c)| (c.touched, k)),
        );
        let take = excess.min(old.len());
        if take < old.len() {
            old.select_nth_unstable(take);
        }
        for &(_, k) in &old[..take] {
            self.evict_cell(k, cap);
        }
        self.evict = old;
    }
    /// Cell `k` no longer has what it had.
    pub(super) fn recount(&mut self, k: u64) {
        for r in self.runs.iter_mut().filter(|r| k < r.front.max(r.ready)) {
            (r.front, r.ready) = (0, 0);
        }
    }

    /// The first answer of this line has come. Returns whether its connection can go on.
    pub(super) fn completed(&mut self, line: usize, now: Instant) -> bool {
        let l = &mut self.lines[line];
        if l.cut {
            // Others just got what was asked for behind it. That still arrives here.
            return false;
        }
        l.asked.pop_front();
        l.begun = false;
        l.ended = Some(now);
        // Publish idle with the empty queue. The dispatcher retires offline empty lines.
        if std::mem::take(&mut l.asks) || l.asked.is_empty() {
            l.online = true;
        }
        true
    }

    /// The connection of this line is given up. Returns the number of the next one.
    pub(super) fn lost(&mut self, line: usize) -> u64 {
        let l = &mut self.lines[line];
        l.online = false;
        l.serial += 1;
        let next = l.serial;
        l.flying = 0;
        l.received = 0;
        l.ended = None;
        l.last = None;
        l.starting = false;
        l.asks = false;
        l.begun = false;
        l.cut = false;
        l.mute = false;
        self.speed.renew(line, Instant::now());
        for a in std::mem::take(&mut l.asked) {
            a.release(self);
        }
        next
    }
}
impl Asked {
    /// Others may ask for the cells that did not arrive.
    pub(super) fn release(&self, s: &mut State) {
        if self.index.is_some() {
            s.announced.release(self, false, Instant::now());
            return;
        }
        if self.spare || self.extra {
            return;
        }
        let first = if self.suffix {
            self.start.div_ceil(CELL)
        } else {
            self.start / CELL
        };
        for k in first..self.end.div_ceil(CELL) {
            // A newer request may fill the first cell again from its beginning.
            let own = |c: &Cell| c.flying && c.from == gap(self.origin, k);
            if s.cells.get(&k).is_some_and(own) {
                s.cells.remove(&k);
            }
        }
        for run in &mut s.runs {
            run.front = 0;
        }
    }
}
impl State {
    /// Keep the bytes that arrived at `at` for request `a`.
    pub(super) fn deliver(&mut self, a: &Asked, at: u64, bytes: &[u8]) {
        if a.index.is_some() {
            self.announced.deliver(a, at, bytes);
            return;
        }
        if a.extra {
            self.store_extra(at, bytes);
            return;
        }
        // The end of the file can start inside a cell that another request fills. If its bytes
        // went there and it broke off, nobody would send the rest.
        let from = if a.suffix {
            at.max(a.start.next_multiple_of(CELL))
        } else {
            at
        };
        if let Some(bytes) = bytes.get((from - at) as usize..) {
            self.store(from, bytes);
        }
    }
    pub(super) fn store_extra(&mut self, at: u64, new: &[u8]) {
        // A later jump may have replaced it.
        if let Some((start, data)) = &mut self.extra
            && *start + data.len() as u64 == at
        {
            data.extend_from_slice(new);
        }
    }
    pub(super) fn store(&mut self, mut at: u64, mut data: &[u8]) {
        self.clock += 1;
        while !data.is_empty() {
            let inside = at % CELL;
            let n = data.len().min((CELL - inside) as usize);
            // Two requests can bring bytes of the same cell. Whoever has the next ones adds them.
            let k = at / CELL;
            let known = |c: &Cell| {
                let known = c.filled().checked_sub(inside)?;
                (c.flying && known < n as u64).then_some(known)
            };
            let new = |c: &&Cell| c.data.is_empty() && known(c).is_some();
            let new = self.cells.get(&k).filter(new).map(|c| c.from);
            // Growing step by step could reserve twice the size of the cell.
            let len = |from| (CELL.min(self.size - (at - inside)) - from) as usize;
            let block = new.map(len).map(|len| self.block(len));
            if let Some(c) = self.cells.get_mut(&k)
                && let Some(known) = known(c)
            {
                if let Some(block) = block {
                    c.data = block;
                }
                c.data.extend_from_slice(&data[known as usize..n]);
                c.touched = self.clock;
                c.flying = inside + n as u64 != CELL && at + n as u64 != self.size;
            }
            at += n as u64;
            data = &data[n..];
        }
    }
}
