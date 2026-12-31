// SPDX-License-Identifier: MPL-2.0
use super::announced::Announced;
use super::burst::Burst;
use super::speed::{Owed, Recovery, Second, Speed};
use super::*;
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default)]
pub(super) struct CellHasher(u64);
impl Hasher for CellHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517cc1b727220a95) ^ u64::from(b);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517cc1b727220a95);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}
pub(super) type Cells = HashMap<u64, Cell, BuildHasherDefault<CellHasher>>;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Index {
    Page,
    Keep,
}
pub(super) const BASE: usize = 3;
pub(super) const CELL: u64 = 64 << 10;
pub(super) const FIRST: u64 = 512 << 10;
pub(super) const PINNED: u64 = FIRST / CELL;

pub(super) struct Cell {
    /// Where in the cell its data starts. A request for a new place starts at the wanted byte, so
    /// its first cell can have a gap before it.
    pub(super) from: u64,
    pub(super) data: Vec<u8>,
    pub(super) flying: bool,
    pub(super) touched: u64,
}

impl Cell {
    /// Up to where in the cell its data reaches.
    pub(super) fn filled(&self) -> u64 {
        self.from + self.data.len() as u64
    }
}

/// The cell that has the byte at `at` or will get it. For a byte in its gap there is none.
pub(super) fn cell_for(cells: &Cells, at: u64) -> Option<&Cell> {
    cells.get(&(at / CELL)).filter(|c| c.from <= at % CELL)
}

pub(super) struct Run {
    pub(super) pos: u64,
    /// The first cell that was not asked yet.
    pub(super) front: u64,
    /// The first cell that has not arrived.
    pub(super) ready: u64,
    pub(super) consumed: u64,
    /// What was read elsewhere since this cursor was last used.
    pub(super) elsewhere: u64,
    pub(super) active: bool,
    pub(super) filling: bool,
    pub(super) used: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Asked {
    pub(super) start: u64,
    pub(super) end: u64,
    /// Where it started at first. A continuation has a later `start`, but the same cells.
    pub(super) origin: u64,
    pub(super) sent: Instant,
    pub(super) alone: bool,
    pub(super) generation: u64,
    /// Only warms the connection.
    pub(super) spare: bool,
    pub(super) suffix: bool,
    /// Already sent, before the size of the file was known.
    pub(super) early: bool,
    /// Goes to `State::extra` instead of the cells.
    pub(super) extra: bool,
    pub(super) index: Option<Index>,
    /// What all connections had carried when it was sent.
    pub(super) before: u64,
}

#[derive(Default)]
pub(super) struct Line {
    pub(super) online: bool,
    pub(super) asked: VecDeque<Asked>,
    pub(super) flying: u64,
    pub(super) received: u64,
    /// The last bytes. A server slows a connection down again after a pause.
    pub(super) last: Option<Instant>,
    /// The first answer in the queue is coming.
    pub(super) begun: bool,
    /// The receiver has yet to send the first request of this queue.
    pub(super) starting: bool,
    /// It was opened with a question, and that is all it has to answer yet.
    pub(super) asks: bool,
    /// Others got the rest of its answer. HTTP/1.1 cannot take a request back, so the connection
    /// closes when it has brought its part.
    pub(super) cut: bool,
    /// It was given up without a single byte.
    pub(super) mute: bool,
    pub(super) ended: Option<Instant>,
    /// Changes with every connection, so that a late answer cannot touch a new one.
    pub(super) serial: u64,
}

impl Line {
    /// The next byte it should bring.
    pub(super) fn next(&self) -> u64 {
        let queued: u64 = self.asked.iter().skip(1).map(|a| a.end - a.start).sum();
        let end = self.asked.front().map_or(0, |a| a.end);
        end.saturating_sub(self.flying.saturating_sub(queued))
    }
    /// It could take a request at once.
    fn idle(&self) -> bool {
        self.online && self.asked.is_empty()
    }
    /// It has more to bring than a question.
    fn works(&self) -> bool {
        self.asked.iter().any(|a| !a.spare)
    }
    fn coming(&self) -> Option<Coming> {
        Some(Coming {
            bytes: self.flying,
            begun: self.begun,
            sent: self.asked.front()?.sent,
        })
    }
}

/// The answer that a slow server sends, or the one it will send next.
#[derive(Clone, Copy)]
pub(super) struct Coming {
    /// What has yet to arrive.
    pub(super) bytes: u64,
    pub(super) begun: bool,
    pub(super) sent: Instant,
}

pub(super) struct State {
    pub(super) size: u64,
    pub(super) ahead: u64,
    pub(super) history: u64,
    pub(super) shortage: memory::Shortage,
    pub(super) cells: Cells,
    /// Recycled `CELL`-sized buffers from normal eviction, cleared on shortage or resize.
    pub(super) spare: Vec<Vec<u8>>,
    /// Scratch list for `make_room`.
    pub(super) evict: Vec<(u64, u64)>,
    pub(super) runs: Vec<Run>,
    pub(super) lines: Vec<Line>,
    pub(super) target: Option<(u64, u64)>,
    pub(super) announced: Announced,
    pub(super) demand: Option<(u64, u64)>,
    /// The bytes a jump waits for, asked a second time on a rested connection. Kept apart from
    /// the cells because they start at the wanted byte.
    pub(super) extra: Option<(u64, Vec<u8>)>,
    pub(super) solo: bool,
    /// See `Profile::first`.
    pub(super) first: Duration,
    #[cfg(test)]
    pub(super) fixed: Fixed,
    pub(super) clock: u64,
    pub(super) speed: Speed,
    pub(super) burst: Burst,
    /// The last request for later.
    pub(super) last: Instant,
    /// Look again then, even if nothing has happened.
    pub(super) wake: Option<Instant>,
    /// Everything that came for this file.
    pub(super) carried: u64,
    /// Everything that was read, and how much of it before the last jump.
    pub(super) read: u64,
    /// What `read` was when a read last told the planner.
    pub(super) told: u64,
    /// The last read had to wait.
    pub(super) waited: bool,
    /// A reader went on at another place, and nobody has told the planner yet.
    pub(super) moved: bool,
    pub(super) jumped: Option<u64>,
    /// How long the server needed before each of the last answers, without the line.
    pub(super) thinks: VecDeque<Duration>,
    pub(super) guess: Option<Guess>,
    /// The cell that a connection was given up for last, and how often in a row.
    pub(super) given_up: (u64, u32),
    pub(super) early: u8,
    pub(super) closed: bool,
    pub(super) error: Option<HttpErrorKind>,
}

/// How long before the last answer ends there the next request gets to a slow server.
const OVERLAP: Duration = Duration::from_millis(15);
/// After such a pause a small refill keeps the connection from slowing down.
const REST: Duration = Duration::from_millis(200);
/// The first bytes of an index page say where the next one is, so they count when a connection is
/// chosen for it.
pub(super) const BEGINNING: u64 = 16 << 10;
/// The next request to send.
#[derive(Debug, PartialEq)]
pub(super) struct Ask {
    pub(super) line: usize,
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) extra: bool,
    pub(super) index: Option<Index>,
    /// Only to see how long an answer takes.
    pub(super) probe: bool,
}

impl Ask {
    pub(super) fn request(&self) -> Asked {
        Asked {
            index: self.index,
            extra: self.extra,
            spare: self.probe,
            ..Asked::new(self.start, self.end)
        }
    }
    pub(super) fn new(line: usize, start: u64, end: u64) -> Self {
        Self {
            line,
            start,
            end,
            extra: false,
            index: None,
            probe: false,
        }
    }
}

/// The end of the cell in which the next `n` bytes end.
pub(super) fn split_at(pos: u64, n: u64) -> u64 {
    pos.saturating_add(n)
        .checked_next_multiple_of(CELL)
        .unwrap_or(u64::MAX)
}

impl Run {
    /// Looks how far the cells reach from here.
    pub(super) fn advance(&mut self, cells: &Cells) {
        let cell = |k: u64| cell_for(cells, self.pos.max(k.saturating_mul(CELL)));
        self.ready = self.ready.max(self.pos / CELL);
        while cell(self.ready).is_some_and(|c| !c.flying) {
            self.ready += 1;
        }
        self.front = self.front.max(self.ready);
        while cell(self.front).is_some() {
            self.front += 1;
        }
    }
    /// Bytes that can be read without waiting.
    pub(super) fn held(&self) -> u64 {
        self.ready.saturating_mul(CELL).saturating_sub(self.pos)
    }
    /// The same with those under way.
    pub(super) fn have(&self) -> u64 {
        self.front.saturating_mul(CELL).saturating_sub(self.pos)
    }
    /// Is it time to fill up again? Asking for each bit that was read keeps the device awake. After
    /// a longer pause, a server slows the connection down.
    pub(super) fn refill(&mut self, have: u64, goal: u64, rest: Duration) -> bool {
        let missing = goal.saturating_sub(have);
        if missing == 0 {
            self.filling = false;
        } else if missing >= (2 << 20).min(goal / 2) || (missing >= CELL && rest >= REST) {
            self.filling = true;
        }
        self.filling
    }
}
impl State {
    pub(super) fn arrived(&mut self, line: usize, n: u64, now: Instant) {
        self.carried += n;
        self.count(line, n, now);
        self.tick(now);
    }
    /// So much came on connection `line`.
    pub(super) fn count(&mut self, line: usize, n: u64, now: Instant) {
        self.speed.arrived(line, n, now);
        self.burst.arrived(n, now, self.rtt(), self.speed.round);
    }
    fn tick(&mut self, now: Instant) {
        let lines = &self.lines;
        if lines
            .iter()
            .any(|l| l.asked.front().is_some_and(|a| a.index.is_some()))
            && lines
                .iter()
                .flat_map(|l| &l.asked)
                .all(|a| a.spare || a.index.is_some())
        {
            self.speed.idle = true;
        }
        let begun = std::array::from_fn(|k| lines.get(k).is_some_and(|l: &Line| l.begun));
        self.speed.tick(now, begun);
    }
    /// The first byte of an answer on a connection where the last bytes came at `last` and the
    /// last answer ended at `ended`.
    pub(super) fn answered(&mut self, line: usize, a: &Asked, first: Instant) {
        let l = &mut self.lines[line];
        l.begun = true;
        let took = first.saturating_duration_since(a.sent);
        let silence = l.last.map_or(took, |t| first.saturating_duration_since(t));
        l.last = l.last.max(Some(first));
        let ended = l.ended;
        let carried = self.carried.saturating_sub(a.before);
        self.speed.answer(first, took, silence, carried);
        if a.spare && a.early {
            self.speed.warmed(took);
        } else if a.spare {
            self.speed.probed(took, self.speed.round, first);
        }
        // It lay at the server while the answer before it was still being sent. With several
        // connections it also waits for what the others bring.
        if !self.speed.many()
            && let Some(t) = ended
            && t.saturating_duration_since(a.sent) >= self.rtt()
        {
            self.paused(first.saturating_duration_since(t), first);
        }
    }

    pub(super) fn flying(&self) -> u64 {
        self.lines.iter().map(|l| l.flying).sum()
    }
    /// How much of `ahead` each cursor in use may have.
    pub(super) fn portion(&self) -> u64 {
        let active = self.runs.iter().filter(|r| r.active).count();
        self.ahead.div_ceil(active.max(1) as u64)
    }
    /// Enough of the film is in hand for other things to go first.
    pub(super) fn stocked(&self) -> bool {
        let enough = (self.portion() / 2).min(4 << 20);
        let mut active = self.runs.iter().filter(|r| r.active);
        active.all(|r| r.held() >= enough)
    }
    /// Whether the planner could ask for more now that the film has moved on. With plenty in hand it
    /// need not look after every cell (HTTP-D90).
    pub(super) fn worth_a_look(&self, now: Instant) -> bool {
        let some = (self.portion() / 8).min(512 << 10);
        !self.stocked() || self.read - self.told >= some || now - self.last >= REST
    }
    /// So much is in hand that the film needs little under way (HTTP-D74). Then the answer to a skip
    /// should not have to wait behind it.
    #[cfg(any(feature = "http2", feature = "fuzzing"))]
    pub(super) fn relaxed(&self) -> bool {
        let enough = (4 * self.speed.all.mean()).max(4 << 20).min(self.ahead / 2);
        let held = self.runs.iter().filter(|r| r.active).map(Run::held).min();
        !self.speed.slow && self.urgent().is_none() && held.is_some_and(|n| n >= enough)
    }
    /// Everything that may be loaded ahead is there, except for what the film has used lately.
    #[cfg(any(feature = "http2", feature = "fuzzing"))]
    pub(super) fn topped_up(&self) -> bool {
        let goal = self.portion();
        let used = (2 << 20).min(goal / 4);
        let mut active = self.runs.iter().filter(|r| r.active);
        self.relaxed() && active.all(|r| r.held() + used >= goal)
    }
    /// The speed rules depend on what is in hand for the cursor that has the least.
    pub(super) fn stock(&mut self, now: Instant) {
        self.regrow(now);
        self.advance();
        let held = self.runs.iter().filter(|r| r.active).map(Run::held).min();
        if let Some(held) = held {
            self.speed.stock(held, self.portion(), now);
        }
    }
    /// Looks how far the cells reach from each cursor. `needs` depends on it.
    pub(super) fn advance(&mut self) {
        for r in self.runs.iter_mut().filter(|r| r.active) {
            r.advance(&self.cells);
        }
    }
    /// With several connections none should owe much more than it brings soon. The others get the
    /// rest of a long answer from the time before.
    fn spread(&mut self, now: Instant) {
        for k in 0..self.lines.len() {
            let l = &self.lines[k];
            let front = l.asked.front();
            if l.begun
                && !l.cut
                && l.asked.iter().any(|a| self.needs(a))
                && front.is_some_and(|a| !a.spare && !a.suffix && !a.extra && a.index.is_none())
                && let Some(n) = self.speed.enough(k, l.flying, now)
                && self.another(k, None)
            {
                self.shorten(k, n);
            }
        }
    }
    fn owed(&self, l: &Line, now: Instant) -> Owed {
        let since = l.asked.front().map_or(now, |a| a.sent);
        Owed {
            bytes: l.flying,
            age: now.saturating_duration_since(since),
            heard: now.saturating_duration_since(l.last.unwrap_or(since)),
            tries: self.tries(l.next()),
            begun: l.begun,
            doubt: self.doubt(l.asked.iter().map(|a| (a, l.begun))),
            ready: l.online && l.received > 0,
            fresh: l.received == 0,
            next: l.asked.iter().any(|a| self.needs(a)),
        }
    }
    /// It brings what a reader needs next.
    pub(super) fn needs(&self, a: &Asked) -> bool {
        if a.index.is_some() {
            return self
                .announced
                .waiting
                .is_some_and(|at| (a.start..a.end).contains(&at));
        }
        let next = |r: &Run| {
            let at = r.pos.max(r.ready.saturating_mul(CELL));
            r.active && (a.start..a.end).contains(&at)
        };
        !a.spare && !a.extra && self.runs.iter().any(next)
    }
    /// Whether another connection could tell why this one is silent. `asked`: what it was asked for,
    /// and whether that answer has begun.
    pub(super) fn doubt<'a>(&self, asked: impl Iterator<Item = (&'a Asked, bool)>) -> Second {
        let mut found = Second::None;
        for (a, begun) in asked.filter(|(a, _)| a.index.is_none() && !a.extra) {
            let second = match &self.extra {
                _ if begun => Second::None,
                Some((at, data)) if (a.start..a.end).contains(at) => {
                    if data.len() as u64 >= CELL.min(self.size - at) {
                        return Second::Came;
                    }
                    Second::Asked
                }
                _ => Second::Open,
            };
            if found == Second::None && self.needs(a) {
                found = second;
            }
        }
        found
    }
    /// The first bytes that a reader needs of the answer to `a`, on connection `line` as well.
    pub(super) fn ask_again(&mut self, a: &Asked, line: usize) -> Ask {
        let run = self.runs.iter().filter(|r| r.active);
        let at = run
            .map(|r| r.pos.max(r.ready.saturating_mul(CELL)))
            .filter(|at| (a.start..a.end).contains(at))
            .min();
        self.extra_request(line, at.unwrap_or(a.start))
    }
    /// Connection `k` says nothing. Rather ask one that has brought something since, and the one
    /// with the least to do.
    fn second_try(&mut self, k: usize) -> Option<Ask> {
        let a = *self.lines[k].asked.iter().find(|a| self.needs(a))?;
        if self.lines.iter().any(|l| l.asked.iter().any(|a| a.extra)) {
            return None;
        }
        let line = (0..self.lines.len())
            .filter(|&i| {
                let l = &self.lines[i];
                let room = l.asked.is_empty() || (!self.solo && l.asked.len() < 16);
                i != k && l.online && l.received > 0 && room
            })
            .min_by_key(|&i| (self.lines[i].last <= Some(a.sent), self.lines[i].flying))?;
        Some(self.ask_again(&a, line))
    }
    /// How often the byte at `at` was given up on a connection that did not bring it.
    pub(super) fn tries(&self, at: u64) -> u32 {
        let (cell, tries) = self.given_up;
        if cell == at / CELL { tries } else { 0 }
    }
    pub(super) fn give_up(&mut self, at: u64) {
        self.given_up = (at / CELL, self.tries(at) + 1);
    }
    /// Connection `k` brings only about the next `n` bytes of the answer that is coming.
    pub(super) fn shorten(&mut self, k: usize, n: u64) {
        let l = &mut self.lines[k];
        let Some(mut late) = l.asked.front().copied() else {
            return;
        };
        let pos = l.next();
        late.start = split_at(pos, n).min(late.end);
        if late.start == late.end && l.asked.len() == 1 {
            return;
        }
        let rest = l.asked.split_off(1);
        l.asked[0].end = late.start;
        l.flying = late.start - pos;
        (l.cut, l.online) = (true, false);
        for a in rest.iter().chain([&late]) {
            a.release(self);
        }
    }

    /// Bytes per second while an answer is coming.
    pub(super) fn flow(&self) -> f64 {
        if self.slow() {
            (self.burst.flow() as f64 / self.rtt().as_secs_f64()).max(100e3)
        } else {
            self.speed.rate()
        }
    }
    /// How much a slow server may have under way when all its answers come on one connection. While
    /// it needs its own time, nothing is under way, so only the round trip of the network counts.
    /// Everything above that is in the way of the first answer after a skip.
    pub(super) fn brief(&self) -> u64 {
        let margin = 1.5 + 0.005 / self.rtt().as_secs_f64();
        ((self.burst.best() as f64 * margin) as u64).clamp(2 * CELL, 16 << 20)
    }
    /// What comes in one round trip then.
    fn reach(&self) -> u64 {
        (self.flow() * self.speed.round.as_secs_f64()) as u64
    }
    /// The speed of one connection.
    fn rate(&self, line: usize, now: Instant) -> f64 {
        if self.speed.many() {
            self.speed.share(line, now) as f64 / self.speed.round.as_secs_f64()
        } else {
            self.flow()
        }
    }

    pub(super) fn has_cell(&self, at: u64) -> bool {
        cell_for(&self.cells, at).is_some()
    }

    /// The next bytes to ask for. They start at `from` if its cell is missing, else with a cell.
    pub(super) fn missing(&self, from: u64, until: u64, len: u64) -> Option<(u64, u64)> {
        let until = until.min(self.size);
        let mut cell = from / CELL;
        while self.has_cell(from.max(cell.saturating_mul(CELL))) {
            cell += 1;
        }
        let start = cell.saturating_mul(CELL);
        if start >= until {
            return None;
        }
        // Someone who comes back to a gap may go back further. So does the opening of a film at
        // the start of the file.
        let whole = cell < PINNED || self.cells.contains_key(&cell);
        let first = if whole { start } else { from.max(start) };
        let mut end = start;
        // Stop at the goal, so that a new place never waits for more than intended.
        let len = len.min(until.checked_next_multiple_of(CELL).unwrap_or(u64::MAX) - start);
        while end < self.size && end < start.saturating_add(len) && !self.has_cell(end) {
            end = (end.saturating_add(CELL)).min(self.size);
        }
        Some((first, end))
    }

    /// The missing cell that a waiting read needs first.
    pub(super) fn urgent(&self) -> Option<u64> {
        let (at, _) = self.demand.or(self.target)?;
        (!self.has_cell(at)).then_some(at)
    }

    fn usable_lines(&self) -> usize {
        self.lines.len().min(self.speed.width.max(BASE))
    }

    /// Another connection than number `i` works. `since`: it has to have brought data after that.
    pub(super) fn another(&self, i: usize, since: Option<Instant>) -> bool {
        self.lines.iter().enumerate().any(|(k, l)| {
            k != i
                && (l.online || l.starting)
                && l.received > 0
                && since.is_none_or(|t| l.last > Some(t))
        })
    }

    /// The connection for a second request for `at`, when the first has to wait behind much old
    /// data. That can take several round trips if the line is slower now than before.
    fn second(&self, line: usize, at: u64, now: Instant) -> Option<usize> {
        let waiting = self.lines[line].flying as f64;
        if waiting < self.rate(line, now) * self.speed.round.as_secs_f64() / 2.
            || self.extra.as_ref().is_some_and(|e| e.0 == at)
        {
            return None;
        }
        (0..self.usable_lines())
            .filter(|&i| i != line && self.lines[i].online && self.lines[i].asked.is_empty())
            .max_by_key(|&i| (self.lines[i].last, self.lines[i].received))
    }

    pub(super) fn question(&mut self, line: usize) -> Option<Ask> {
        let start = self.demand.or(self.target).map(|d| d.0).or_else(|| {
            let run = self
                .runs
                .iter()
                .filter(|r| r.active && r.ready < r.front)
                .max_by_key(|r| r.used)?;
            let cell = self.cells.get(&run.ready)?;
            Some(run.ready * CELL + cell.filled())
        })?;
        Some(self.extra_request(line, start))
    }

    pub(super) fn extra_request(&mut self, line: usize, start: u64) -> Ask {
        self.extra = Some((start, Vec::new()));
        let end = start.saturating_add(CELL).min(self.size);
        Ask {
            extra: true,
            ..Ask::new(line, start, end)
        }
    }

    /// What to ask next, and on which connection.
    pub(super) fn next(&mut self, now: Instant) -> Option<Ask> {
        self.wake = None;
        // The rest of a new place belongs on the same connection.
        if self.lines.iter().any(|l| l.starting) {
            return None;
        }
        self.tick(now);
        self.stock(now);
        self.spread(now);
        if let Some(ask) = self.recover(now) {
            return Some(ask);
        }
        let urgent = self.urgent();
        if urgent.is_some() {
            self.speed.urgent(now);
        }
        self.speed.slow = self.slow();
        let page = self.announced.next();
        // Where a reader will go on it can only read after the pages it needs for that.
        let first = self.demand.is_none() && page.is_some_and(|p| p.2 && p.1 - p.0 <= CELL);
        if let Some(at) = urgent
            && !first
        {
            return self.jump(at, now);
        }
        if let Some((start, end, _)) = page {
            let bytes = self.lines.iter().map(|l| l.flying);
            let line = self.line_for_index(self.weight((start, end)), now, |k| {
                self.stretch((start, end), k, bytes.clone(), now).is_some()
            })?;
            let end = self.stretch((start, end), line, bytes, now)?;
            if let Some(t) = self.joins(line, now) {
                self.wake = Some(self.wake.map_or(t, |w| w.min(t)));
                return None;
            }
            return Some(Ask {
                index: Some(Index::Page),
                ..Ask::new(line, start, end)
            });
        }
        if let Some(ask) = self.rest_of_index(now) {
            return Some(ask);
        }
        if self.searching(now) {
            return None;
        }
        let mut free = (0..self.usable_lines()).filter(|&k| self.lines[k].idle());
        if let Some(line) = free.nth(1)
            && let Some(ask) = self.background(line, now)
        {
            return Some(ask);
        }
        if let Some(ask) = self.probe(now) {
            return Some(ask);
        }
        // Shrinking can leave more protected bytes than the new budget.
        let cap = self.most();
        if self.cells.len() > cap {
            self.make_room(cap);
            if self.cells.len() > cap {
                return None;
            }
        }
        let line = self.turn(now)?;
        if self.lines[line].asked.len() >= 16 {
            return None;
        }
        self.read_ahead(line, self.flying(), self.coming(), now)
    }
    /// The connection that brings `n` bytes of an index first, of those that `may`.
    pub(super) fn line_for_index(
        &self,
        n: u64,
        now: Instant,
        may: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        (0..self.usable_lines())
            .filter(|&k| {
                let l = &self.lines[k];
                // The server kept the first connection, so it will keep the new one as well.
                (l.online || l.asks && self.lines[0].online)
                    && l.asked.len() < 16
                    && (!self.solo || l.asked.is_empty())
                    && may(k)
            })
            .min_by(|&a, &b| {
                let cost = |k| self.before(k, n, now);
                cost(a)
                    .total_cmp(&cost(b))
                    .then(self.lines[a].flying.cmp(&self.lines[b].flying))
            })
    }
    /// A page behind a long answer that is still gaining speed comes several round trips later, but
    /// a connection with nothing except a question is about to be ready. Until when to wait for it.
    fn joins(&self, line: usize, now: Instant) -> Option<Instant> {
        let l = &self.lines[line];
        if l.flying <= l.received {
            return None;
        }
        self.lines[..self.usable_lines()]
            .iter()
            .filter(|l| !l.online && !l.asks && l.asked.len() == 1 && l.asked[0].spare)
            .map(|l| l.asked[0].sent + self.speed.round / 4)
            .filter(|&t| t > now)
            .min()
    }
    /// The first answer under way that is more than a question.
    fn coming(&self) -> Option<Coming> {
        self.lines.iter().find(|l| l.works())?.coming()
    }

    /// Gives up connections that hold up the reader, or asks another one when all are silent.
    fn recover(&mut self, now: Instant) -> Option<Ask> {
        let owed = std::array::from_fn(|k| {
            self.lines
                .get(k)
                .map_or(Owed::default(), |l| self.owed(l, now))
        });
        let rest = self
            .speed
            .opened
            .filter(|&k| self.lines[k].idle())
            .or_else(|| self.lines.iter().position(Line::idle));
        let pending = self
            .lines
            .iter()
            .position(|l| l.asked.iter().any(|a| a.extra));
        let skip = self.urgent().is_some();
        let recovery = self.speed.outage(&owed, rest, pending, skip, now);
        if let Some(Recovery::Replace(k) | Recovery::Late(k)) = recovery {
            let since = now.checked_sub(owed[k].age.min(owed[k].heard));
            if owed[k].next && recovery == Some(Recovery::Late(k)) {
                self.give_up(self.lines[k].next());
            }
            self.lost(k);
            // Whatever cut it off has cut off those that rested meanwhile as well.
            for j in 0..self.lines.len() {
                let l = &self.lines[j];
                if l.idle() && l.last.is_some() && l.last <= since {
                    self.lost(j);
                }
            }
            if skip {
                // The next request must not go to another one of them.
                return self.recover(now);
            }
        } else if let Some(k) = self.speed.stuck(owed, now) {
            let mute = self.lines[k].received == 0;
            self.give_up(self.lines[k].next());
            self.lost(k);
            self.lines[k].mute = mute;
        } else if let Some(Recovery::Ask(k)) = recovery
            && !skip
        {
            return self.question(k);
        } else if !skip && let Some(k) = self.speed.doubtful(&owed) {
            return self.second_try(k);
        }
        None
    }

    /// The first request for a new place.
    fn jump(&mut self, at: u64, now: Instant) -> Option<Ask> {
        let slow = self.speed.slow;
        let window = self.speed.window();
        let line = self.quickest(at, now)?;
        let len = if self.speed.many() {
            self.piece(line, now)
        } else if slow {
            self.first_length()
        } else {
            // It comes on top of what is still under way for the last place, so not a whole cell
            // more than a quarter.
            ((window / 4 + CELL / 2) / CELL * CELL).clamp(CELL, 1 << 20)
        };
        let until = at.saturating_add(if slow {
            len.min(self.ahead)
        } else {
            self.demand.or(self.target)?.1
        });
        let (start, end) = self.missing(at, until, len.next_multiple_of(CELL))?;
        self.speed.skipped(now);
        self.jumped = Some(self.read);
        if !slow && let Some(line) = self.second(line, at, now) {
            return Some(self.extra_request(line, at));
        }
        Some(Ask::new(line, start, end))
    }
    /// How much a slow server is asked for first at a new place.
    pub(super) fn first_length(&self) -> u64 {
        // A reader that has left the last place at once may do the same here. What it leaves
        // behind is in the way of the next jump.
        if self.jumped.is_some_and(|n| self.read - n < 1 << 20) {
            self.reach().clamp(1 << 20, 4 << 20)
        } else {
            // One large request, the rest of this place follows from there. With less, a second
            // one would soon have to wait for the server as well.
            4 << 20
        }
    }

    /// One byte on a connection that rests, to see whether the line is full or how long the server
    /// needs.
    fn probe(&mut self, now: Instant) -> Option<Ask> {
        let rests = self.lines.iter().rposition(Line::idle);
        self.speed.rests = rests.is_some();
        let line = rests?;
        let last = self.latest()?.pos;
        if !self.speed.probe(now) {
            return self.recheck(line);
        }
        // The server has just read what the reader got last, so only the line can delay it.
        Some(Self::byte(line, last.saturating_sub(1)))
    }
    /// One byte that shows whether only the first answer was slow, see `Speed::warmed`.
    pub(super) fn recheck(&mut self, line: usize) -> Option<Ask> {
        // A cache on the way may already have what came. This comes next anyway.
        let next = (self.latest()?.front..).find(|k| !self.cells.contains_key(k))?;
        let start = next.saturating_mul(CELL).min(self.size - 1);
        self.speed.recheck().then(|| Self::byte(line, start))
    }
    fn byte(line: usize, at: u64) -> Ask {
        Ask {
            probe: true,
            ..Ask::new(line, at, at + 1)
        }
    }
    /// Where a reader read last.
    fn latest(&self) -> Option<&Run> {
        let active = self.runs.iter().filter(|r| r.active);
        active.max_by_key(|r| r.used)
    }

    /// The connection for the next request, if there is room for one.
    fn turn(&mut self, now: Instant) -> Option<usize> {
        if self.speed.many() {
            // One that has more under way than it should does not keep the others from working.
            let due = |(k, l): (usize, &Line)| l.flying.min(self.speed.room(k));
            let full = self.lines.iter().enumerate().map(due).sum::<u64>() >= self.speed.window();
            return self.free(full, now);
        }
        let mut usable = 0..self.usable_lines();
        if !self.speed.slow {
            if self.flying() >= self.speed.window() {
                return None;
            }
            // Stay with the connection in use, else take the fastest.
            return usable
                .filter(|&i| self.lines[i].online)
                .max_by_key(|&i| (self.lines[i].flying > 0, self.lines[i].received));
        }
        // Two connections in turn, and the next answer follows the last one without a pause.
        let busy = self.lines.iter().filter(|l| l.works()).count();
        if busy > 1 || !self.due(self.coming(), self.speed.round, now) {
            return None;
        }
        let idle = usable.clone().filter(|&i| self.lines[i].idle());
        let free = idle.clone().count();
        if free >= 2 || (busy == 0 && free == 1) {
            // Everyone gets a turn, so that the free one is fast as well.
            idle.min_by_key(|&i| self.lines[i].received)
        } else {
            // The last idle one waits for the next jump. Queue behind the one in use.
            usable.find(|&i| {
                let l = &self.lines[i];
                !self.solo && l.online && l.asked.len() == 1 && !l.asked[0].spare
            })
        }
    }

    /// More for one of the places in use, while `flying` bytes are under way.
    pub(super) fn read_ahead(
        &mut self,
        line: usize,
        flying: u64,
        coming: Option<Coming>,
        now: Instant,
    ) -> Option<Ask> {
        self.speed.idle = true;
        let (slow, many) = (self.speed.slow, self.speed.many());
        let (window, reach) = (self.speed.window(), self.reach());
        let mut order: Vec<usize> = (0..self.runs.len())
            .filter(|&i| self.runs[i].active && self.follows(i, now))
            .collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.runs[i].used));
        let bdp = self.speed.all.peak() as f64;
        // A slow server gets the next request shortly before the last answer ends there.
        let lead = self.rtt() + OVERLAP;
        let early = slow && !many && !self.due(coming, lead, now);
        let overlap = self.flow() * lead.as_secs_f64();
        let piece = self.piece(line, now);
        let portion = self.portion();
        for limited in [true, false] {
            for &i in &order {
                let consumed = self.runs[i].consumed;
                let promised = self.promised(self.runs[i].pos);
                let full = FIRST.max(window).max(2 * reach) + 6 * consumed;
                let full = portion.min(full.max(promised));
                let goal = if limited { full.min(FIRST) } else { full };
                let r = &mut self.runs[i];
                let (have, held) = (r.have(), r.held());
                // With enough in hand, keep little outstanding, so that a jump does not wait for it.
                let resting = held >= 4 << 20 && !(slow && self.speed.sinks());
                let calm = if slow {
                    overlap
                } else if held >= goal / 2 {
                    bdp / 2.0
                } else if many {
                    bdp * 2.0
                } else {
                    bdp
                };
                if !limited && resting && (early || flying as f64 >= calm.max((128 << 10) as f64)) {
                    continue;
                }
                if !limited && !r.refill(have, goal, now.saturating_duration_since(self.last)) {
                    continue;
                }
                if have >= goal {
                    continue;
                }
                let from = r.front.saturating_mul(CELL);
                let until = r.pos.saturating_add(if slow { full } else { goal });
                let len = if many {
                    piece
                } else if slow {
                    self.long(consumed, resting.then_some(goal - have))
                } else {
                    let len = (window / 4)
                        .max(have / 4)
                        .clamp(CELL, 1 << 20)
                        .next_multiple_of(CELL)
                        .min(window / 2 / CELL * CELL);
                    // Half of the last piece may stick out: without that a slow line is partly
                    // idle. But much more makes a queue that a skip has to wait for, or that
                    // overflows then.
                    if flying > 0 && flying + len / 2 > window {
                        self.speed.idle = false;
                        return None;
                    }
                    len
                };
                if let Some((start, end)) = self.missing(from, until, len.next_multiple_of(CELL)) {
                    self.speed.idle = false;
                    self.last = now;
                    return Some(Ask::new(line, start, end));
                }
            }
        }
        None
    }

    /// How much more a slow server is asked for at once. `rest`: enough is in hand, and so much is
    /// missing until the buffer is full.
    fn long(&self, consumed: u64, rest: Option<u64>) -> u64 {
        if let Some(missing) = rest {
            // As much as comes in while a jump can wait for it. Two connections take turns, also for
            // the last refill. So neither has to start slowly when a jump needs it.
            let brief = (self.flow() * 0.15) as u64;
            return brief.min(missing / 2).clamp(1 << 20, 8 << 20);
        }
        // Long enough that the other connection can be ready in time.
        // A long run without jumps, such as an index, may ask for more.
        let most = if consumed >= 2 << 20 {
            // No more than a second, or a skip leaves too much of it behind.
            (self.speed.rate() as u64).clamp(2 << 20, 16 << 20)
        } else {
            2 << 20
        };
        (2 * self.reach()).max(consumed).clamp(1 << 20, most)
    }

    /// Whether the last answer of a slow server will have arrived in no more than `lead`.
    pub(super) fn due(&mut self, coming: Option<Coming>, lead: Duration, now: Instant) -> bool {
        let Some(a) = coming else {
            return true;
        };
        let takes = Duration::from_secs_f64(a.bytes as f64 / self.flow());
        if !a.begun {
            // A short one may be over at the server before its first byte gets here.
            let t = a.sent + (self.speed.round + takes).saturating_sub(lead);
            if now < t {
                self.wake = Some(self.wake.map_or(t, |w| w.min(t)));
                return false;
            }
        }
        takes <= lead
    }
    /// Seconds until connection `k` would have brought `n` bytes more.
    fn before(&self, k: usize, n: u64, now: Instant) -> f64 {
        let l = &self.lines[k];
        let rtt = self.rtt().as_secs_f64();
        let think = self.think().as_secs_f64() * (l.asked.len() + 1) as f64;
        if !self.speed.many() {
            let full = (self.flow() * rtt) as u64;
            let trips = self.speed.trips(k, l.flying, n, full, false, now);
            return trips.max(1.) * rtt + think;
        }
        // A connection that has carried little, or nothing lately, starts slowly.
        let cold = if self.speed.line[k].cold(now, self.speed.round) {
            1.5 * rtt
        } else {
            0.0
        };
        let rate = self.rate(k, now);
        cold + (l.flying as f64 / rate).max(rtt) + think + n as f64 / rate
    }
    /// The connection for the next piece when several are in use. If enough is under way, only one
    /// that has nothing to do gets any.
    fn free(&self, full: bool, now: Instant) -> Option<usize> {
        (0..self.lines.len().min(self.speed.width))
            .filter(|&k| {
                let l = &self.lines[k];
                l.online
                    && (l.asked.is_empty()
                        || (!full && !self.solo && l.flying < self.speed.room(k)))
            })
            .min_by(|&a, &b| {
                let cost = |k| self.before(k, CELL, now);
                cost(a).total_cmp(&cost(b))
            })
    }
    /// How much to ask at once when several are in use: enough that the pause before each answer
    /// hardly matters.
    fn piece(&self, k: usize, now: Instant) -> u64 {
        let pause = if self.solo {
            self.speed.round
        } else {
            self.think()
        };
        let least = (4. * self.rate(k, now) * pause.as_secs_f64()) as u64;
        least.max(self.speed.piece(k)).clamp(CELL, 2 << 20)
    }

    /// How much of an old request may still come on connection `k` after a skip. It takes a part
    /// of the line, but a new connection needs some round trips and starts slowly. So does another
    /// one that has carried little.
    pub(super) fn bearable(&self, k: usize, now: Instant) -> f64 {
        let time = (4. * self.speed.round.as_secs_f64()).max(0.6);
        if self.slow() && !self.speed.many() {
            // A burst says too little about something this long.
            (self.speed.rate() * time).max((2 << 20) as f64)
        } else {
            (self.rate(k, now) * time).max(256e3)
        }
    }

    /// The connection on which a new place arrives first. Requests that no longer matter are given up.
    pub(super) fn quickest(&mut self, at: u64, now: Instant) -> Option<usize> {
        let usable = |&k: &usize| {
            let l = &self.lines[k];
            l.online && !(self.solo && !l.asked.is_empty())
        };
        let i = (0..self.usable_lines()).filter(usable).min_by(|&a, &b| {
            let last = |k: usize| self.lines[k].last;
            self.before(a, CELL, now)
                .total_cmp(&self.before(b, CELL, now))
                .then(last(b).cmp(&last(a)))
        })?;
        let far = |a: &Asked| {
            a.end.saturating_add(1 << 20) <= at || a.start >= at.saturating_add(8 << 20)
        };
        for k in 0..self.lines.len() {
            let l = &self.lines[k];
            if k != i
                && !l.asked.is_empty()
                && l.flying as f64 > self.bearable(k, now)
                && l.asked
                    .iter()
                    .all(|a| a.index.is_none() && far(a) && self.announced.shared(a) == 0)
                && !self.runs.iter().any(|r| {
                    r.active
                        && r.pos != at
                        && l.asked
                            .iter()
                            .any(|a| a.end > r.pos && a.start < r.pos.saturating_add(self.ahead))
                })
            {
                self.lost(k);
            }
        }
        Some(i)
    }
}
