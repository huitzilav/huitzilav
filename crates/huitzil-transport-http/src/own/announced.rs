// SPDX-License-Identifier: MPL-2.0
//! HTTP-D68. Index pages have no cursor and can begin anywhere in a cell.
use super::*;
use huitzil_core::{HintPriority, TransportHint};
use std::{collections::BTreeSet, ops::Range};

const PAGES: u64 = 4 << 20;
const KEEP: u64 = 32 << 20;
const REQUEST: u64 = 1 << 20;
/// A reader that has got a page of the index says in less time where it goes on.
const TURN: Duration = Duration::from_millis(10);
/// The same for a reader that has just opened the file. This is a quarter of a round trip where that
/// is longer. The first answer is still coming then, so nothing is lost, but not more than this.
const FIRST_TURN: Duration = Duration::from_millis(50);
/// Going through an index part by part takes about so many more round trips after the first answer.
/// What comes in that time may as well come whole.
const TRIPS: u64 = 3;
#[derive(Default)]
pub(super) struct Piece {
    start: u64,
    pub(super) end: u64,
    data: Vec<u8>,
    soon: bool,
    /// It goes on from the first answer, so it is the rest of an index that a reader is at.
    rest: bool,
    /// It did not come the first time.
    failed: bool,
    flight: Option<(u64, u64)>,
    used: u64,
}
impl Piece {
    fn ready(&self) -> u64 {
        self.start + self.data.len() as u64
    }
    fn open(&self) -> bool {
        self.ready() < self.end
    }
}
#[derive(Default)]
pub(super) struct Announced {
    pages: Vec<Piece>,
    pub(super) kept: Vec<Piece>,
    pub(super) waiting: Option<u64>,
    /// A skip has begun, and only the index can say where it goes.
    skips: bool,
    /// There were announcements.
    pub(super) guided: bool,
    /// Where the reader goes on in the film, and up to where it surely reads.
    lands: Option<Range<u64>>,
    /// Cells with parts of the index that a reader needs at once. A request for the film brings
    /// them.
    shared: BTreeSet<u64>,
    clock: u64,
    /// When a page that a reader needs at once came or was read last.
    came: Option<Instant>,
    /// Until then a reader that has opened the file may say where it goes on.
    opening: Option<Instant>,
    retry: Option<Instant>,
    delay: u64,
}
impl Announced {
    fn all(&self) -> impl Iterator<Item = &Piece> {
        self.pages.iter().chain(&self.kept)
    }
    fn add(
        &mut self,
        mut start: u64,
        end: u64,
        keep: bool,
        soon: bool,
        mut covered: Vec<(u64, u64)>,
    ) {
        if start >= end {
            return;
        }
        let (pieces, limit) = if keep {
            (&mut self.kept, KEEP)
        } else {
            (&mut self.pages, PAGES)
        };
        let mut room = limit;
        for p in pieces.iter_mut() {
            room -= p.end - p.start;
            covered.push((p.start, p.end));
            if !soon && p.start < end && p.end > start {
                p.soon = false;
            }
        }
        covered.sort_unstable();
        for (from, to) in covered.into_iter().chain([(end, end)]) {
            let stop = from.min(end);
            if start < stop {
                if !keep {
                    while room < stop - start {
                        let Some((i, _)) = pieces
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| !p.open() && (p.end <= start || p.start >= end))
                            .min_by_key(|(_, p)| p.used)
                        else {
                            break;
                        };
                        let old = pieces.remove(i);
                        room += old.end - old.start;
                    }
                }
                let len = room.min(stop - start);
                if len == 0 {
                    break;
                }
                self.clock += 1;
                pieces.push(Piece {
                    start,
                    end: start + len,
                    soon,
                    used: self.clock,
                    ..Default::default()
                });
                room -= len;
            }
            start = start.max(to);
            if start >= end {
                break;
            }
        }
    }

    // A reader cannot wait for stock to build up, nor for a background request that may be on a
    // slow connection. Ask once as a page, so a refusal still falls through to the normal read
    // and its retries.
    pub(super) fn prepare_read(&mut self, at: u64, len: u64) {
        if let Some(p) = self.kept.iter().find(|p| (p.ready()..p.end).contains(&at)) {
            let end = p.end.min(at.saturating_add(len.min(PAGES)));
            self.add(at, end, false, false, vec![]);
        }
    }

    pub(super) fn copy(&mut self, at: u64, out: &mut [u8]) -> Option<usize> {
        let p = self
            .kept
            .iter_mut()
            .find(|p| (p.start..p.ready()).contains(&at))
            .or_else(|| {
                self.pages
                    .iter_mut()
                    .find(|p| (p.start..p.end).contains(&at))
            })?;
        self.clock += 1;
        p.used = self.clock;
        let bytes = p.data.get((at - p.start) as usize..).unwrap_or_default();
        let n = bytes.len().min(out.len());
        out[..n].copy_from_slice(&bytes[..n]);
        if n == 0 {
            // Now a read waits for it.
            p.soon = false;
        } else if !p.soon {
            self.came = Some(Instant::now());
        }
        Some(n)
    }

    /// A reader goes through the index. It waits for a page, or has just got one and is about to
    /// say where the next one is. Film data would be in its way. The time is when to look again.
    pub(super) fn busy(&self, now: Instant) -> (bool, Option<Instant>) {
        let until = self.came.map(|t| t + TURN).max(self.opening);
        let until = until.filter(|&t| t > now);
        let open = self.pages.iter().any(|p| !p.soon && p.open());
        (open || until.is_some(), until)
    }
    /// How much of the rest of the answer `a` a reader needs for the index.
    pub(super) fn shared(&self, a: &Asked) -> u64 {
        let mut cells = self.shared.range(a.start / CELL..a.end.div_ceil(CELL));
        cells
            .next_back()
            .map_or(0, |k| (k * CELL + CELL).min(a.end) - a.start)
    }

    /// The next pages to ask for, and whether a reader needs them at once.
    pub(super) fn next(&self) -> Option<(u64, u64, bool)> {
        let busy = self.pages.iter().any(|p| p.soon && p.flight.is_some());
        let mut pending: Vec<_> = self
            .pages
            .iter()
            .filter(|p| {
                p.open()
                    && p.flight.is_none()
                    && !(busy && p.soon)
                    && !self
                        .pages
                        .iter()
                        .filter_map(|q| q.flight)
                        .any(|(a, b)| a < p.end && b > p.ready())
            })
            .collect();
        // What a read waits for comes first, long parts last.
        let waits = |p: &Piece| {
            self.waiting
                .is_some_and(|at| (p.ready()..p.end).contains(&at))
        };
        pending.sort_unstable_by_key(|p| (p.soon, !waits(p), p.end - p.ready() > CELL, p.ready()));
        let first = *pending.first()?;
        let start = first.ready();
        let limit = start.saturating_add(REQUEST);
        let mut end = first.end.min(limit);
        for p in &pending[1..] {
            if p.soon != first.soon
                || p.ready() < end
                || p.ready() >= limit
                || p.ready().saturating_sub(end) >= 4096
                || self
                    .pages
                    .iter()
                    .filter_map(|p| p.flight)
                    .any(|(a, b)| a < p.ready() && b > end)
            {
                break;
            }
            end = p.end.min(limit);
        }
        Some((start, end, !first.soon))
    }
    /// How much of what a reader needs at once has yet to come.
    pub(super) fn open(&self) -> u64 {
        let needed = self.pages.iter().filter(|p| !p.soon);
        needed.map(|p| p.end - p.ready()).sum()
    }
    pub(super) fn sent(&mut self, a: &Asked) {
        let pieces = if a.index == Some(Index::Keep) {
            &mut self.kept
        } else {
            &mut self.pages
        };
        let mut rest = None;
        for p in &mut *pieces {
            if p.open() && (a.start..a.end).contains(&p.ready()) {
                if (a.index == Some(Index::Page) || p.rest) && p.end > a.end {
                    rest = Some(Piece {
                        start: a.end,
                        end: p.end,
                        soon: p.soon,
                        rest: p.rest,
                        used: p.used,
                        ..Default::default()
                    });
                    p.end = a.end;
                }
                p.flight = Some((a.start, a.end));
            }
        }
        pieces.extend(rest);
    }
    pub(super) fn deliver(&mut self, a: &Asked, at: u64, bytes: &[u8]) {
        // A page may be under way twice, once in the background.
        let keep = a.index == Some(Index::Keep);
        let pieces = if keep {
            &mut self.kept
        } else {
            &mut self.pages
        };
        for p in pieces {
            if p.flight != Some((a.start, a.end)) {
                continue;
            }
            let start = p.ready();
            let end = p.end.min(at + bytes.len() as u64);
            if start < end {
                p.data
                    .extend_from_slice(&bytes[(start - at) as usize..(end - at) as usize]);
            }
            if p.ready() == p.end.min(a.end) {
                p.flight = None;
                if keep {
                    self.delay = 0;
                    self.retry = None;
                } else if !p.soon {
                    self.came = Some(Instant::now());
                }
            }
        }
    }
    pub(super) fn release(&mut self, a: &Asked, failed: bool, now: Instant) {
        let flight = Some((a.start, a.end));
        if a.index == Some(Index::Keep) {
            for p in self.kept.iter_mut().filter(|p| p.flight == flight) {
                p.flight = None;
                if failed {
                    self.delay = (2 * self.delay).clamp(1, 60);
                    self.retry = Some(now + Duration::from_secs(self.delay));
                }
            }
            return;
        }
        self.pages.retain_mut(|p| {
            if p.flight != flight {
                return true;
            }
            p.flight = None;
            // Try another connection before the read has to go its own way.
            let again = !failed || !p.failed;
            p.failed |= failed;
            again
        });
    }
    /// Whether some page is not complete, and whether one of them has the byte at `at`.
    #[cfg(feature = "fuzzing")]
    pub(super) fn pages(&self, at: u64) -> (bool, bool) {
        let has = |p: &Piece| (p.start..p.ready()).contains(&at);
        (
            self.pages.iter().any(Piece::open),
            self.pages.iter().any(has),
        )
    }
    #[cfg(any(test, feature = "fuzzing"))]
    pub(super) fn check(&self) {
        for (pieces, cap) in [(&self.pages, PAGES), (&self.kept, KEEP)] {
            assert!(pieces.iter().map(|p| p.end - p.start).sum::<u64>() <= cap);
            for (i, p) in pieces.iter().enumerate() {
                assert!(p.ready() <= p.end);
                assert!(
                    pieces[..i]
                        .iter()
                        .all(|q| q.start >= p.end || q.end <= p.start)
                );
            }
        }
    }
}

impl State {
    /// The first answer began at `now`.
    pub(super) fn opened(&mut self, now: Instant) {
        let turn = (self.speed.round / 4).clamp(TURN, FIRST_TURN);
        self.announced.opening = Some(now + turn);
    }
    pub(super) fn hint(&mut self, hint: TransportHint) {
        use TransportHint::*;
        self.announced.guided = true;
        match hint {
            Landing { offset, len } | SeekTarget { offset, len } => {
                if matches!(hint, SeekTarget { .. }) {
                    self.announced
                        .pages
                        .retain(|p| !p.open() || p.flight.is_some());
                    self.announced.shared.clear();
                    self.target = None;
                }
                self.announced.skips = len == 0;
                self.announced.lands = (len > 0).then(|| offset..offset.saturating_add(len));
                if len > 0 && offset < self.size && self.demand.is_none() {
                    if matches!(hint, SeekTarget { .. }) {
                        // The index has been read, so nothing more of it.
                        self.runs.iter_mut().for_each(|r| r.active = false);
                    }
                    let i = self.cursor(offset);
                    self.runs[i].advance(&self.cells);
                    self.target =
                        (!self.has_cell(offset)).then_some((offset, len.min(self.size - offset)));
                }
            }
            Keep { offset, len } => {
                let end = offset.saturating_add(len).min(self.size);
                // HTTP-D99. What the first answer brings is left out.
                let rest = self.cells.contains_key(&(offset / CELL));
                let covered = if rest {
                    self.covered(offset, end)
                } else {
                    vec![]
                };
                let before = self.announced.kept.len();
                self.announced.add(offset, end, true, false, covered);
                for p in &mut self.announced.kept[before..] {
                    p.rest = rest;
                }
            }
            WillRead {
                offset,
                len,
                priority,
            } => {
                let soon = priority == HintPriority::Soon;
                let end = offset.saturating_add(len.min(PAGES)).min(self.size);
                let flying = |k: &u64| self.cells.get(k).is_some_and(|c| c.flying);
                self.announced.shared.retain(flying);
                if !soon {
                    let coming = (offset / CELL..end.div_ceil(CELL)).filter(flying);
                    self.announced.shared.extend(coming);
                }
                for r in self.runs.iter_mut().filter(|r| r.active) {
                    r.advance(&self.cells);
                    // The film being read is announced when its first bytes have been read.
                    let from = if soon && end > r.pos {
                        offset.max(r.pos)
                    } else {
                        offset
                    };
                    if from >= r.pos
                        && (from <= r.front.saturating_mul(CELL)
                            || (soon && end <= r.pos.saturating_add(self.ahead)))
                    {
                        return;
                    }
                }
                if self.target.is_some_and(|(at, _)| at == offset) {
                    return;
                }
                let mut covered: Vec<_> = self
                    .announced
                    .kept
                    .iter()
                    .map(|p| (p.start, p.ready()))
                    .collect();
                covered.extend(self.covered(offset, end));
                self.announced.add(offset, end, false, soon, covered);
            }
            Sequential | IndexAt { .. } => {}
        }
    }

    /// The parts between `offset` and `end` that are here or coming with the film.
    fn covered(&self, offset: u64, end: u64) -> Vec<(u64, u64)> {
        (offset / CELL..end.div_ceil(CELL))
            .filter_map(|k| {
                let c = self.cells.get(&k)?;
                Some((k * CELL + c.from, (k * CELL).saturating_add(CELL)))
            })
            .collect()
    }

    pub(super) fn resident(&self, mut at: u64, len: u64) -> bool {
        let Some(end) = at.checked_add(len).filter(|&e| e <= self.size) else {
            return false;
        };
        while at < end {
            let cell = cell_for(&self.cells, at).map_or(0, |c| at - at % CELL + c.filled());
            let next = self
                .announced
                .all()
                .filter(|p| p.start <= at)
                .map(Piece::ready)
                .fold(cell, u64::max);
            if next <= at {
                return false;
            }
            at = next;
        }
        true
    }

    /// Copies what is there from `at` on, as far as [`Self::resident`] reaches. It doesn't count as
    /// a read, so nothing changes.
    pub(super) fn peek(&self, at: u64, out: &mut [u8]) -> usize {
        let mut n = 0;
        while n < out.len() {
            let Some(at) = at.checked_add(n as u64) else {
                break;
            };
            let cell = cell_for(&self.cells, at).map(|c| (at % CELL - c.from, &c.data));
            let mut parts = self
                .announced
                .all()
                .filter_map(|p| Some((at.checked_sub(p.start)?, &p.data)))
                .chain(cell)
                .filter_map(|(skip, data)| data.get(usize::try_from(skip).ok()?..));
            let Some(part) = parts.find(|p| !p.is_empty()) else {
                break;
            };
            let k = part.len().min(out.len() - n);
            out[n..n + k].copy_from_slice(&part[..k]);
            n += k;
        }
        n
    }

    /// Where a long part of the index from `start` to `end` ends that connection `k` should bring
    /// now, if any. `load` is what each connection has to bring.
    pub(super) fn stretch(
        &self,
        (start, end): (u64, u64),
        k: usize,
        load: impl Iterator<Item = u64> + Clone,
        now: Instant,
    ) -> Option<u64> {
        // A slow server takes its time for each request. A skip can go on only when all of the part
        // is there.
        if end - start <= CELL || self.speed.slow || (self.leaving() && !self.speed.many()) {
            return Some(end);
        }
        let waits = self.announced.waiting;
        let first = waits.is_some_and(|at| (start..end).contains(&at)) || self.leaving();
        let flying = if first { 0 } else { load.clone().sum() };
        let queue = load.clone().nth(k).unwrap_or_default();
        let n = self.speed.stretch(k, queue, flying, now);
        let n = if first { n.max(CELL) } else { n };
        (n > 0).then(|| end.min(start + n))
    }

    /// How much of a part of the index from `start` to `end` counts when a connection is chosen for
    /// it. Usually its beginning says where the next part is.
    pub(super) fn weight(&self, (start, end): (u64, u64)) -> u64 {
        let most = if self.leaving() { u64::MAX } else { BEGINNING };
        (end - start).min(most)
    }

    /// A skip waits for pages of the index. The film at the last place would be in their way.
    pub(super) fn leaving(&self) -> bool {
        self.announced.skips && self.announced.pages.iter().any(|p| !p.soon && p.open())
    }

    /// No more of the index is missing than comes in about one round trip.
    pub(super) fn index_soon(&self) -> bool {
        let coming = |k: &&u64| self.cells.get(k).is_some_and(|c| c.flying);
        let shared = self.announced.shared.iter().filter(coming).count() as u64;
        self.announced.open() + shared * CELL <= self.speed.all.peak().max(2 * CELL)
    }
    /// A reader goes through the index, so nothing else may start. If it is known where the reader
    /// goes on after that, the film there may come right behind the index.
    pub(super) fn searching(&mut self, now: Instant) -> bool {
        let (busy, until) = self.announced.busy(now);
        if let Some(t) = until {
            self.wake = Some(self.wake.map_or(t, |w| w.min(t)));
        }
        busy && (self.announced.lands.is_none() || !self.index_soon())
    }
    /// Whether more may come at the place of cursor `i` now.
    pub(super) fn follows(&self, i: usize, now: Instant) -> bool {
        let at = self.runs[i].pos;
        let near = |l: &Range<u64>| at >= l.start && at - l.start <= self.ahead;
        self.announced.lands.as_ref().is_some_and(near) || !self.announced.busy(now).0
    }
    /// How much a landing said that the reader at `at` still needs.
    pub(super) fn promised(&self, at: u64) -> u64 {
        let here = self.announced.lands.as_ref().filter(|l| l.contains(&at));
        here.map_or(0, |l| l.end - at)
    }

    /// HTTP-D99. While a reader goes through a short index part by part, the rest of it comes as well.
    pub(super) fn rest_of_index(&self, now: Instant) -> Option<Ask> {
        let rest = || self.announced.kept.iter().filter(|p| p.rest && p.open());
        let missing: u64 = rest().map(|p| p.end - p.ready()).sum();
        if missing > TRIPS * self.speed.all.peak()
            || !self.announced.busy(now).0
            || self.announced.retry.is_some_and(|t| t > now)
        {
            return None;
        }
        let p = rest().find(|p| p.flight.is_none())?;
        let (start, end) = (p.ready(), p.end.min(p.ready() + REQUEST));
        let line = self.line_for_index(end - start, now, |_| true)?;
        Some(Ask {
            index: Some(Index::Keep),
            ..Ask::new(line, start, end)
        })
    }

    pub(super) fn background(&mut self, line: usize, now: Instant) -> Option<Ask> {
        if self.announced.kept.is_empty()
            || self.demand.is_some()
            || self.target.is_some()
            || self.announced.waiting.is_some()
            || self.announced.pages.iter().any(Piece::open)
            || !self.stocked()
        {
            return None;
        }
        if let Some(t) = self.announced.retry.filter(|&t| t > now) {
            self.wake = Some(self.wake.map_or(t, |w| w.min(t)));
            return None;
        }
        let len = ((self.flow() * 0.1) as u64 / CELL * CELL).clamp(CELL, REQUEST);
        let kept = &mut self.announced.kept;
        loop {
            let i = kept.iter().position(Piece::open)?;
            let p = &mut kept[i];
            if p.flight.is_some() {
                return None;
            }
            if p.data.is_empty()
                && p.data
                    .try_reserve_exact((p.end - p.start) as usize)
                    .is_err()
            {
                kept.remove(i);
                continue;
            }
            return Some(Ask {
                index: Some(Index::Keep),
                ..Ask::new(line, p.ready(), p.end.min(p.ready().saturating_add(len)))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn through_small_gaps_and_across_a_request_limit() {
        let mut a = Announced::default();
        a.add(100, 200, false, false, vec![]);
        a.add(50, 300, false, false, vec![]);
        a.add(300 + 4095, 5000, false, false, vec![]);
        a.add(5000 + 4096, u64::MAX, false, false, vec![]);
        assert_eq!(a.next(), Some((50, 5000, true)));
        let first = Asked {
            index: Some(Index::Page),
            ..Asked::new(50, 5000)
        };
        a.sent(&first);
        a.deliver(&first, 50, &vec![8; 4950]);
        assert!(a.copy(300, &mut [0]).is_none());
        assert_eq!(a.copy(100, &mut [0; 150]), Some(100));
        assert_eq!(a.next(), Some((9096, 9096 + REQUEST, true)));
        let second = Asked {
            index: Some(Index::Page),
            ..Asked::new(9096, 9096 + REQUEST)
        };
        a.sent(&second);
        a.deliver(&second, 9096, &[7; 20]);
        a.release(&second, false, Instant::now());
        assert_eq!(a.next(), Some((9116, 9116 + REQUEST, true)));
        a.check();
    }

    #[test]
    fn large_announcement_goes_out_in_parallel() {
        let mut a = Announced::default();
        a.add(2, 2 + PAGES, false, false, vec![]);
        for i in 0..4 {
            let start = 2 + i * REQUEST;
            assert_eq!(a.next(), Some((start, start + REQUEST, true)));
            a.sent(&Asked {
                index: Some(Index::Page),
                ..Asked::new(start, start + REQUEST)
            });
        }
        assert!(a.next().is_none());
    }
}
