// SPDX-License-Identifier: MPL-2.0
//! The dispatcher, up to eight receivers and one reader, stepped by the input.
use super::*;
use multiplex::{Load, Planner};
use speed::LINKS;

struct Model {
    s: State,
    now: Instant,
    // Receivers advance their own positions, leaving the queued requests intact.
    delivered: [u64; LINKS],
    cursor: usize,
    pos: u64,
    budget: u64,
}

const BUDGET: u64 = 1 << 20;

// A period one byte longer than a cell makes neighbouring cells differ.
fn file(at: u64, len: usize) -> &'static [u8] {
    const PERIOD: u64 = CELL + 1;
    static DATA: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
        (0..PERIOD + BUDGET)
            .map(|n| ((n % PERIOD).wrapping_mul(0x9e3779b97f4a7c15) >> 56) as u8)
            .collect()
    });
    &DATA[(at % PERIOD) as usize..][..len]
}

impl Model {
    fn open(size: u64, ahead: u64, profile: Profile) -> Self {
        let now = Instant::now();
        let mut s = State::new(size, ahead, profile, Duration::from_millis(10), now);
        if ahead / CELL % 4 == 3 {
            s.keep(2 << 20);
        }
        if profile.waits() {
            s.opened(now);
        }
        let (first, tail) = profile.opening();
        s.queue(0, Asked::new(0, first.min(size)));
        s.lines[0].online = true;
        let mut end = Asked::end(tail);
        (end.start, end.end) = (size.saturating_sub(tail), size);
        end.spare = size < first + tail;
        s.queue(1, end);
        let mut spare = Asked::spare();
        spare.early = true;
        s.queue(2, spare);
        // Its receiver has seen that the question went out with the connection.
        s.lines[2].asks = true;
        Self {
            s,
            now,
            delivered: [0; LINKS],
            cursor: 0,
            pos: 0,
            budget: BUDGET,
        }
    }

    fn receive(&mut self, i: usize, count: u64) {
        if self.report(i) {
            return;
        }
        let s = &mut self.s;
        let l = &mut s.lines[i];
        let Some(a) = l.asked.front().copied() else {
            return;
        };
        let at = a.start + self.delivered[i];
        let n = count.min(a.end - at).min(self.budget);
        self.budget -= n;
        l.flying = l.flying.saturating_sub(n);
        l.received += n;
        l.last = Some(self.now);
        l.begun = true;
        // The connections of the opening count as soon as their first answer begins.
        l.online |= l.serial == 0 && (a.spare || a.suffix);
        if !a.spare {
            let bytes = file(at, n as usize);
            s.deliver(&a, at, bytes);
            s.arrived(i, n, self.now);
        }
        self.delivered[i] += n;
        if s.lines[i].cut && s.lines[i].flying == 0 {
            // Others got the rest, so this connection ends here.
            self.delivered[i] = 0;
            s.lost(i);
        }
    }

    /// A receiver says that its answer is complete a moment after the last byte. The planner can
    /// look at the line in between.
    fn report(&mut self, i: usize) -> bool {
        let front = self.s.lines[i].asked.front();
        if front.is_none_or(|a| self.delivered[i] < a.end - a.start) {
            return false;
        }
        self.delivered[i] = 0;
        if !self.s.completed(i, self.now) {
            self.s.lost(i);
        }
        true
    }

    fn retry_read(&mut self) {
        let s = &mut self.s;
        let Some((at, len)) = s.demand else { return };
        let mut out = [0; 4096];
        let n = s.copy(at, &mut out[..len as usize]);
        if n > 0 {
            assert!(at + n as u64 <= s.size);
            assert_eq!(&out[..n], file(at, n));
            self.pos = at + n as u64;
            s.consumed(self.cursor, self.pos, n as u64);
            s.demand = None;
        }
    }

    // A suffix leaves the first partial cell for a normal request.
    fn outstanding(&self) -> impl Iterator<Item = (u64, u64, &Asked)> + '_ {
        self.s
            .lines
            .iter()
            .zip(self.delivered)
            .flat_map(|(l, received)| {
                l.asked
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| !a.spare && a.index.is_none())
                    .map(move |(j, a)| {
                        let pos = a.start + if j == 0 { received } else { 0 };
                        let start = if a.suffix {
                            pos.max(a.start.next_multiple_of(CELL))
                        } else {
                            pos
                        };
                        (start, a.end, a)
                    })
                    .filter(|(start, end, _)| start < end)
            })
    }

    // Abandoning a request must leave every completed cell in place.
    fn complete(&self) -> Vec<u64> {
        self.s
            .cells
            .iter()
            .filter_map(|(&k, c)| (!c.flying).then_some(k))
            .collect()
    }

    fn preserved(&self, complete: &[u64]) {
        for &k in complete {
            let c = &self.s.cells[&k];
            assert!(!c.flying);
            assert_eq!(c.data, file(k * CELL + c.from, c.data.len()));
        }
    }

    fn fail(&mut self, i: usize) {
        let complete = self.complete();
        self.s.lost(i);
        self.delivered[i] = 0;
        self.preserved(&complete);
    }

    fn dispatch(&mut self) {
        let complete = self.complete();
        let known = |s: &State| -> [_; LINKS] {
            std::array::from_fn(|i| s.lines.get(i).map(|l| (l.serial, l.cut)))
        };
        let before = known(&self.s);
        let next = self.s.next(self.now);
        // At most 1 MiB of completed cells can be held, below the smallest history here.
        if known(&self.s) != before {
            self.preserved(&complete);
        }
        while self.s.lines.len() < self.s.speed.links() {
            self.s.lines.push(Line::default());
        }
        // The receiver of one that is no longer needed ends, but not before the request it gets now.
        let taken = next.as_ref().map(|a| a.line);
        let most = self.s.speed.links().max(BASE);
        for (i, line) in self.s.lines.iter_mut().enumerate().skip(most) {
            if line.asked.is_empty() && taken != Some(i) {
                line.online = false;
            }
        }
        let s = &self.s;
        // quickest can give up another connection.
        for (i, l) in s.lines.iter().enumerate() {
            if l.asked.is_empty() {
                self.delivered[i] = 0;
            }
        }
        if let Some((at, _)) = s.demand
            && s.lines
                .iter()
                .take(s.speed.width.max(BASE))
                .any(|l| l.online && l.asked.is_empty())
        {
            let pending = self
                .outstanding()
                .any(|(from, to, _)| from <= at && at < to);
            assert!(pending || next.as_ref().is_some_and(|a| a.start <= at && at < a.end));
        }
        let many = s.speed.many();
        let idle =
            |(k, l): (usize, &Line)| l.online && l.asked.is_empty() && k < s.speed.width.max(BASE);
        let rests = s.lines.iter().enumerate().any(idle);
        let load = std::array::from_fn(|k| s.lines.get(k).map_or(0, |l| l.flying));
        self.check_page(next.as_ref(), rests, load);
        let Some(Ask {
            line: i,
            start,
            end,
            extra,
            probe,
            index,
        }) = next
        else {
            return;
        };
        // A page can also go behind the question that a connection was opened with.
        let joins = index.is_some() && s.lines[i].asks && s.lines[0].online;
        assert!(start < end && end <= s.size && (s.lines[i].online || joins));
        if !extra && !probe && index.is_none() {
            self.check_new(start, end);
            for (from, to, a) in self.outstanding().filter(|o| !o.2.extra) {
                // Only the cell in which a skip began can be asked for again, from its beginning.
                let again = (from.max(start) / CELL..to.min(end).div_ceil(CELL))
                    .all(|k| a.origin > k * CELL);
                assert!(again || end.div_ceil(CELL) <= from / CELL || start >= to);
            }
        }
        let s = &mut self.s;
        let mut a = Asked::new(start, end);
        a.index = index;
        a.sent = self.now;
        a.alone = s.lines[i].asked.is_empty();
        (a.extra, a.spare) = (extra, probe);
        // A jump can bypass the window. For normal refill, allow the last piece
        // on each connection to cross it. A later tick can shrink the window.
        // Among several, one that has nothing to do always gets a piece, and
        // the others only count with what they should have under way.
        let refill =
            index.is_none() && s.urgent().is_none() && !extra && !probe && !(many && a.alone);
        // The end of a small file is asked for twice, and that one does not count.
        let works = |l: &&Line| l.asked.iter().any(|a| !a.spare);
        let busy = s.lines.iter().any(|l| works(&l));
        let before: u64 = s.lines.iter().filter(works).map(|l| l.flying).sum();
        s.queue(i, a);
        if refill && !many && s.slow() {
            // The next request goes out when the rest comes within a round trip.
            assert!(!busy || before as f64 <= s.flow() * s.speed.round.as_secs_f64());
        } else if refill {
            let pieces: u64 = s
                .lines
                .iter()
                .enumerate()
                .map(|(k, l)| {
                    l.asked
                        .iter()
                        .enumerate()
                        .map(|(j, a)| a.end - a.start - if j == 0 { self.delivered[k] } else { 0 })
                        .max()
                        .unwrap_or_default()
                })
                .sum();
            let due = |(k, l): (usize, &Line)| {
                let most = if many { s.speed.room(k) } else { u64::MAX };
                l.flying.min(most)
            };
            let due: u64 = s.lines.iter().enumerate().map(due).sum();
            assert!(due <= s.speed.window() + pieces);
        }
        if a.alone {
            s.lines[i].online = false;
            s.lines[i].starting = true;
            assert!(s.next(self.now).is_none());
            s.lines[i].starting = false;
            s.lines[i].online = true;
        }
    }

    // Reuse the same byte, coverage and storage checks. One receiver per
    // connection supplies a possible order in which its streams complete.
    fn multiplex(&mut self, planner: &mut Planner, limit: usize) {
        while self.s.lines.len() < self.s.speed.links() {
            self.s.lines.push(Line {
                online: true,
                ..Default::default()
            });
        }
        let mut dropped = [0; LINKS];
        for (i, n) in dropped.iter_mut().enumerate().take(self.s.lines.len()) {
            let l = &self.s.lines[i];
            let kept = |a: &Asked| Planner::wanted(&self.s, a, self.now) > 0;
            if self.s.urgent().is_some() && !l.asked.iter().all(kept) {
                *n = l.flying;
                self.fail(i);
                self.s.lines[i].online = true;
            }
        }
        let load = std::array::from_fn(|k| {
            let Some(l) = self.s.lines.get(k) else {
                return Load::default();
            };
            Load {
                bytes: l.flying,
                index: (l.asked.iter().filter(|a| a.index.is_some()))
                    .map(|a| a.end - a.start)
                    .sum::<u64>()
                    .min(l.flying),
                streams: l.asked.len(),
                limit: if l.online { limit } else { 0 },
                waiting: !l.begun && !l.asked.is_empty(),
                streaming: l.begun,
                coming: l.asked.front().map(|a| Coming {
                    bytes: l.flying,
                    begun: l.begun,
                    sent: a.sent,
                }),
            }
        });
        self.s.speed.tick(self.now, load.map(|l| l.streaming));
        if self.s.relaxed() {
            for (k, l) in load.iter().enumerate().filter(|(_, l)| l.streaming) {
                let speed = &self.s.speed;
                let window = planner.window(speed, k);
                planner.backlog[k].begin(speed.line[k].peak(), window);
                // Behind what is under way. Now and then a packet gets lost.
                let (way, n) = (speed.round - speed.think, (l.bytes / CELL % 8) as u32);
                let silence = if n == 7 { way * n } else { Duration::ZERO };
                planner.backlog[k].echo(planner.window(speed, k), way, way + way * n, silence);
            }
        } else {
            planner.backlog = Default::default();
        }
        let next = planner.next(&mut self.s, &load, dropped, self.now);
        for k in 0..LINKS {
            let limit = planner.backlog[k].limit();
            assert!((2 * CELL..=16 << 20).contains(&planner.window(&self.s.speed, k)));
            assert!(limit.is_none_or(|n| n >= 4 * CELL));
        }
        let taken = load.iter().map(|l| l.streams).sum::<usize>();
        let used = |k: usize| !self.s.speed.many() || k < self.s.speed.width;
        let rests = |(k, l): (usize, &Load)| used(k) && l.limit > 0 && l.streams == 0;
        let rests = load.iter().enumerate().any(rests);
        let stocked = self.s.stocked();
        let under_way = load.map(|l| if stocked { l.index } else { l.bytes });
        self.check_page(next.as_ref(), taken < 32 && rests, under_way);
        if let Some(a) = next {
            assert!(a.start < a.end && a.end <= self.s.size);
            assert!(load[a.line].streams < load[a.line].limit);
            assert!(load.iter().map(|l| l.streams).sum::<usize>() < 32);
            if a.index.is_none() && !a.extra {
                self.check_new(a.start, a.end);
            }
            self.s.queue(a.line, a.request());
        }
    }

    /// A request brings only cells that are missing, and only a skip starts inside one.
    fn check_new(&self, start: u64, end: u64) {
        let s = &self.s;
        let missing = |k: u64| !s.has_cell(start.max(k * CELL));
        assert!((start / CELL..end.div_ceil(CELL)).all(missing));
        let at = s.demand.or(s.target).map(|d| d.0);
        let cell = start / CELL;
        let inside = cell >= PINNED && !s.cells.contains_key(&cell) && at == Some(start);
        assert!(start.is_multiple_of(CELL) || inside);
    }

    /// What the planner says about the pages of the index. `rests`: some connection has nothing to
    /// do and takes requests. `load`: what counts as under way for them.
    fn check_page(&self, next: Option<&Ask>, rests: bool, load: [u64; LINKS]) {
        let s = &self.s;
        let growing = s.speed.all.growing();
        let room = growing || load.iter().sum::<u64>() < s.speed.window();
        let page = s.announced.next();
        let Some(a) = next else {
            // With room and a free connection, nothing may hold a page back for good.
            let held = page.is_some() && s.urgent().is_none() && s.wake.is_none();
            assert!(!(held && rests && (room || s.speed.many())));
            return;
        };
        if a.index != Some(Index::Page) {
            return;
        }
        assert!(!s.announced.pages(a.start).1, "it is already here");
        let Some((start, end, _)) = page else {
            panic!("nobody announced it")
        };
        assert!(a.start == start && a.end <= end);
        assert!(a.end == end || a.end - a.start >= CELL);
        let waits = s.announced.waiting;
        let first = waits.is_some_and(|at| (start..end).contains(&at)) || s.leaving();
        if end - start <= CELL || first || s.speed.slow || s.speed.many() {
            return;
        }
        // A new connection begins with ten packets, and brings twice as much each time.
        let l = &s.lines[a.line];
        let most = 3 * ((28 << 10) + l.received);
        assert!(room && (load[a.line] == 0 || load[a.line] < most));
    }

    /// From here on every answer comes. Then every page has to be asked for and arrive, and what a
    /// read waits for.
    fn drain(&mut self, mut planner: Option<Planner>) {
        self.s.resize(1);
        self.s.shortage.deny = 0;
        for i in 0..self.s.lines.len() {
            // Their film data would only take time.
            if self.s.lines[i].flying > BUDGET {
                self.fail(i);
            }
        }
        for _ in 0..2000 {
            if !self.s.announced.pages(0).0 && self.s.demand.is_none() {
                return;
            }
            self.now += self.s.speed.round / 2;
            for i in 0..self.s.lines.len() {
                self.budget = BUDGET;
                self.receive(i, u64::MAX);
                self.report(i);
                let used = i < self.s.speed.links().max(BASE);
                if used && self.s.lines[i].asked.is_empty() {
                    self.s.lines[i].online = true;
                }
            }
            self.budget = BUDGET;
            self.retry_read();
            match &mut planner {
                Some(p) => self.multiplex(p, 16),
                None => self.dispatch(),
            }
        }
        let (page, read) = (self.s.announced.next(), self.s.demand);
        panic!("never comes: page {page:?}, read {read:?}");
    }

    fn check(&self) {
        let s = &self.s;

        for (i, l) in s.lines.iter().enumerate() {
            let mut bytes = 0;
            for a in &l.asked {
                assert!(a.start < a.end && a.end <= s.size);
                bytes += a.end - a.start;
            }
            assert_eq!(l.flying, bytes - self.delivered[i]);
        }
        s.announced.check();
        // A look finds the file's bytes, and just those that are there.
        let mut out = [0; 256];
        let n = s.peek(self.pos, &mut out);
        assert_eq!(&out[..n], file(self.pos, n));
        assert!(n == 0 || s.resident(self.pos, n as u64));
        assert!(n == out.len() || !s.resident(self.pos, n as u64 + 1));
        // A page may be asked for although the background is about to bring it, but never twice. One
        // that has arrived can make room for others and be wanted again before its receiver reports.
        let coming = |(l, received): (&Line, u64)| {
            let arrived = l.asked.front().is_some_and(|a| a.end - a.start == received);
            l.asked
                .iter()
                .skip(usize::from(arrived))
                .copied()
                .collect::<Vec<_>>()
        };
        for kind in [Index::Page, Index::Keep] {
            let mut index: Vec<_> = s
                .lines
                .iter()
                .zip(self.delivered)
                .flat_map(coming)
                .filter(|a| a.index == Some(kind))
                .map(|a| (a.start, a.end))
                .collect();
            index.sort_unstable();
            assert!(index.windows(2).all(|w| w[0].1 <= w[1].0));
        }
        // A cell that nobody fills would block its reader for good.
        for (k, c) in s.cells.iter().filter(|(_, c)| c.flying) {
            let at = k * CELL + c.filled();
            assert!(
                self.outstanding()
                    .any(|(from, to, a)| !a.extra && from <= at && at < to)
            );
        }
        for (k, c) in &s.cells {
            assert!(c.from < CELL && (c.from == 0 || *k >= PINNED));
        }
        // What a reader has in hand, and where it goes on asking.
        for r in &s.runs {
            let first = r.pos / CELL;
            let count = |end: u64, any: bool| {
                let there = |(k, c): &(&u64, &Cell)| {
                    (first..end).contains(k)
                        && (any || !c.flying)
                        && s.has_cell(r.pos.max(*k * CELL))
                };
                s.cells.iter().filter(there).count() as u64
            };
            assert_eq!(count(r.ready, false), r.ready.saturating_sub(first));
            assert_eq!(count(r.front, true), r.front.saturating_sub(first));
        }
        // Resizing can leave protected and outstanding cells above the new target.
        let pending: u64 = self
            .outstanding()
            .filter(|(_, _, a)| !a.extra)
            .map(|(from, to, _)| to.div_ceil(CELL) - from / CELL)
            .sum();
        // Each finished cell cost CELL bytes except possibly the last one and those with a gap.
        let gaps = s.cells.values().filter(|c| c.from > 0).count() as u64;
        let complete = (BUDGET - self.budget).div_ceil(CELL) + gaps;
        assert!(s.cells.len() as u64 <= pending + complete);
        assert!(s.cells.len() as u64 <= (s.ahead + (16 << 20)) / CELL + pending);
        assert!(s.cells.len() as u64 <= s.size.div_ceil(CELL));
    }
}

pub fn http_plan(data: &[u8]) {
    let Some((&[scale, low, buffer], ops)) = data.split_first_chunk::<3>() else {
        return;
    };
    let base = u64::from(low) << (scale % 36);
    let size = match scale / 36 {
        0 => base + 1,
        1 => base.saturating_sub(1).max(1),
        _ => base.max(1),
    };
    let ahead = 1 + u64::from(buffer) * CELL;
    let profile = Profile {
        rate: f64::from(scale / 108) * 5e6,
        guided: true,
        middle: ops.len() % 4 == 2,
        at_end: ops.len() % 2 == 1,
        ..Default::default()
    };
    run(Model::open(size, ahead, profile), ops, None);
    let mut m = Model::open(size, ahead, profile);
    for i in 0..BASE {
        m.fail(i);
        m.s.lines[i].online = i < 2;
    }
    let planner = Planner::new(m.now);
    run(m, ops, Some(planner));
}

fn run(mut m: Model, ops: &[u8], mut h2: Option<Planner>) {
    let size = m.s.size;
    let mut ping = None;
    for op in ops.as_chunks::<2>().0.iter().take(64) {
        let i = usize::from(op[0] / 16) % m.s.lines.len();
        let v = u64::from(op[1]);
        let s = &mut m.s;
        use huitzil_core::{HintPriority::*, TransportHint::*};
        match op[0] % 16 {
            mode @ 0..=4 if op[0] >= 192 => {
                let offset = size * v / 256;
                let len = v * 8192;
                if mode == 1 {
                    // The next read can come a little before it.
                    m.pos = offset + v * 131;
                }
                s.hint(match mode {
                    0 => Keep { offset, len },
                    1 => Landing { offset: m.pos, len },
                    2 => SeekTarget {
                        offset,
                        len: if v % 2 == 0 { 0 } else { len },
                    },
                    _ => WillRead {
                        offset,
                        len,
                        priority: if mode == 3 { Now } else { Soon },
                    },
                });
            }
            mode @ 0..=4 if s.demand.is_none() => {
                let at = match mode {
                    0 => m.pos,
                    1 => m.pos.saturating_sub(v * 1024),
                    2 => m.pos + v * 8192,
                    3 => size * v / 256,
                    _ => size.saturating_sub(v),
                };
                if at < size {
                    s.target = None;
                    m.cursor = s.cursor(at);
                    s.demand = Some((at, 1 + v * 16));
                }
            }
            mode @ 5..=8 => {
                m.receive(i, if mode < 7 { 1 + v * v } else { u64::MAX });
                if mode % 2 == 1 || h2.is_some() {
                    m.report(i);
                }
            }
            9 => m.fail(i),
            10 if i < s.speed.links().max(BASE) && s.lines[i].asked.is_empty() => {
                s.lines[i].online = true;
                s.speed.renew(i, m.now);
            }
            11 => m.now += Duration::from_millis(v * 20),
            12 => {
                s.thinks.push_back(Duration::from_millis(v));
                if s.thinks.len() > 6 {
                    s.thinks.pop_front();
                }
            }
            13 => s.speed.connected(Duration::from_millis(v.max(5))),
            14 if op[0] >= 192 => s.shortage.deny = v as u32,
            14 => s.resize(1 + v * CELL),
            // Reach long trials even with a small input. A stalled receiver
            // keeps its queue while the others make progress.
            15 => match v % 4 {
                0 => s.solo = true,
                1 => s.speed.width = 1,
                2 => s.speed.width = BASE,
                _ => s.speed.width = LINKS,
            },
            _ => {}
        }
        m.retry_read();
        if let Some(p) = &mut h2 {
            let speed = &mut m.s.speed;
            (speed.rests, speed.pings) = (op[1] & 1 == 0, true);
            if let Some(sent) = ping {
                if v == 0 {
                    speed.unanswered();
                    ping = None;
                } else if m.now > sent {
                    let gap = Duration::from_millis(v);
                    ping = speed.echo(m.now, m.now - sent, gap).then_some(m.now);
                }
            } else if !speed.many() && speed.ask(m.now) {
                ping = Some(m.now);
            }
            m.multiplex(p, usize::from(op[1] % 40));
        } else {
            m.dispatch();
        }
        m.check();
        if m.budget == 0 {
            break;
        }
    }
    for (k, c) in &m.s.cells {
        assert_eq!(c.data, file(k * CELL + c.from, c.data.len()));
    }
    m.drain(h2);
}
