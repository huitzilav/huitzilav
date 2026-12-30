// SPDX-License-Identifier: MPL-2.0
//! HTTP-D64. The dispatcher supplies a snapshot of the connections and
//! advances the clocks. Only cells, cursors and the speed are shared with HTTP/1.1.
use super::backlog::Backlog;
use super::speed::{LINKS, Speed};
use super::*;

/// The most to ask at once for one place on one connection.
const LONG: u64 = 16 << 20;
/// The same with several.
const PIECE: u64 = 1 << 20;
/// About what a player needs to go on after a skip. A connection that has carried little can bring
/// the first bytes sooner than these.
const PICTURES: u64 = 1 << 20;

/// What a connection is chosen for.
#[derive(Clone, Copy, PartialEq)]
enum Need {
    /// The reader waits for this.
    Now,
    /// The same for a part of the index. The film stays where it is.
    Page,
    /// Something for later, as long as there is room.
    Soon,
    /// Enough is under way, but one that has nothing to do gets some.
    Work,
}
#[derive(Default, Clone, Copy)]
pub(super) struct Load {
    pub bytes: u64,
    /// Those for the index.
    pub index: u64,
    pub streams: usize,
    pub limit: usize,
    /// The first request after a skip has no answer yet.
    pub waiting: bool,
    /// Some answer has begun and is not complete.
    pub streaming: bool,
    /// The first of these answers.
    pub coming: Option<Coming>,
}
pub(super) struct Planner {
    pub primary: usize,
    /// Data of cancelled requests still comes first until about then.
    busy: [Instant; LINKS],
    /// So much is in hand that little needs to be under way.
    resting: bool,
    /// The last request for a new place asked only for what the reader needs first there.
    short: bool,
    /// How much a slow server may have under way.
    brief: Option<u64>,
    /// How much each connection may, while plenty is in hand.
    pub backlog: [Backlog; LINKS],
    /// Which servers hear at once of free room (HTTP/3).
    pub prompt: [bool; LINKS],
}
/// Bytes per round trip on a line that several connections share.
fn full(speed: &Speed) -> u64 {
    speed.all.peak().max(CELL)
}
impl Planner {
    pub fn new(now: Instant) -> Self {
        Self {
            primary: 0,
            busy: [now; LINKS],
            resting: false,
            short: false,
            brief: None,
            backlog: Default::default(),
            prompt: [false; LINKS],
        }
    }
    /// How much the server may have under way on connection `k`.
    pub fn window(&self, speed: &Speed, k: usize) -> u64 {
        let n = if speed.many() {
            // Its pieces are the limit.
            (2 * speed.room(k)).max(4 * CELL)
        } else if self.resting {
            speed.all.peak()
        } else {
            let n = self.brief.unwrap_or(speed.window());
            // The others always have between two thirds and all of this.
            if self.prompt[k] { n } else { n * 5 / 4 }
        };
        n.min(self.backlog[k].limit().unwrap_or(n))
            .clamp(2 * CELL, 16 << 20)
    }
    /// The connection that would deliver one more cell first.
    fn choose(
        &self,
        speed: &Speed,
        load: &[Load; LINKS],
        need: Need,
        n: u64,
        now: Instant,
    ) -> Option<usize> {
        let urgent = matches!(need, Need::Now | Need::Page);
        let many = speed.many();
        let used = |k: usize| load[..k].iter().filter(|l| l.limit > 0).count() < speed.width;
        let ready = |k: &usize| {
            (!many || used(*k))
                && load[*k].streams < load[*k].limit
                && (!many
                    || match need {
                        Need::Now | Need::Page => true,
                        Need::Soon => load[*k].bytes < speed.room(*k),
                        Need::Work => load[*k].streams == 0,
                    })
        };
        let round = speed.round.as_secs_f64();
        let old = self
            .busy
            .map(|t| t.saturating_duration_since(now).as_secs_f64());
        let last = old.into_iter().fold(0., f64::max);
        let cost = |k: usize| {
            let busy = old[k];
            let queue = load[k].bytes.min(self.window(speed, k));
            if !many {
                let trips = speed.trips(k, queue, n, full(speed), true, now);
                if !urgent {
                    return busy + round * trips;
                }
                // What still comes for the last place shares the line, whatever connection this
                // takes.
                let shared = if need == Need::Now && !speed.all.growing() {
                    last + round * n as f64 / full(speed) as f64
                } else {
                    0.
                };
                return (busy + round * trips.max(1.)).max(shared);
            }
            let rate = speed.share(k, now) as f64 / round;
            let mut before = busy + queue as f64 / rate;
            if urgent {
                before = before.max(round);
            }
            if speed.line[k].cold(now, speed.round) {
                before += 1.5 * round;
            }
            before + n as f64 / rate
        };
        let best = (0..LINKS)
            .filter(ready)
            .min_by(|&a, &b| cost(a).total_cmp(&cost(b)))?;
        let i = self.primary;
        let enough = match need {
            Need::Now => cost(i) <= 1.3 * cost(best),
            Need::Page => cost(i) <= cost(best),
            _ => true,
        };
        let stay = !many && ready(&i) && enough;
        Some(if stay { i } else { best })
    }
    /// How much of the rest of an answer may still come after a skip. A long one would only share
    /// the line with what the reader waits for.
    pub fn wanted(s: &State, a: &Asked, now: Instant) -> u64 {
        if Self::whole(s, a, now) {
            a.end - a.start
        } else {
            s.announced.shared(a)
        }
    }
    fn whole(s: &State, a: &Asked, now: Instant) -> bool {
        if a.index.is_some() {
            return true;
        }
        let n = a.end - a.start;
        // For a cancelled answer a CDN closes a connection to the server behind it. The next
        // request may have to wait until it has opened another one.
        if s.speed.slow && n as f64 <= s.bearable(0, now) {
            return true;
        }
        (s.speed.slow || n <= PIECE)
            && !s.leaving()
            && s.runs
                .iter()
                .any(|r| r.active && a.end > r.pos && a.start < r.pos.saturating_add(s.ahead))
    }
    /// `dropped` is what each connection still had to deliver for requests just cancelled.
    pub fn next(
        &mut self,
        s: &mut State,
        load: &[Load; LINKS],
        dropped: [u64; LINKS],
        now: Instant,
    ) -> Option<Ask> {
        if load.iter().map(|l| l.streams).sum::<usize>() >= 32 {
            return None;
        }
        for (k, n) in dropped.into_iter().enumerate().filter(|d| d.1 > 0) {
            let trips = if s.speed.many() {
                n as f64 / s.speed.share(k, now) as f64
            } else {
                s.speed.trips(k, 0, n, full(&s.speed), true, now)
            };
            self.busy[k] = now + s.speed.round.mul_f64(trips);
        }
        // A skip can end a trial, so it comes before everything that depends on the number.
        let urgent = s.urgent();
        if urgent.is_some() {
            s.speed.urgent(now);
        }
        let many = s.speed.many();
        // Answers do not wait for each other, so the first ones have shown the server's own time.
        s.thinks.clear();
        s.thinks.push_back(s.speed.think);
        let slow = !many && s.slow();
        s.speed.slow = slow;
        self.brief = slow.then(|| s.brief());
        let flying: u64 = load.iter().map(|l| l.bytes).sum();
        let peak = s.speed.all.peak();
        let window = s.speed.window();
        // One place, one connection: one long answer. Everything comes in order then, whatever the
        // server does with several. The connection's window limits what is under way.
        let long = !many && s.runs.iter().filter(|r| r.active).count() == 1;
        // Nobody needs a refill soon. Pieces of it on every connection only cost both sides more.
        let refill = many && s.topped_up();
        let piece = |s: &State, k| {
            let n = if long {
                LONG.min(s.ahead.max(FIRST))
            } else if refill {
                PIECE
            } else if many {
                s.speed.piece(k).clamp(CELL, PIECE)
            } else {
                (window / 4).clamp(CELL, PIECE)
            };
            n.next_multiple_of(CELL)
        };
        let ask = |line, (start, end)| Ask {
            line,
            start,
            end,
            extra: false,
            index: None,
            probe: false,
        };
        // Before the film fills the line.
        if urgent.is_none()
            && !many
            && let Some(k) =
                (0..LINKS).find(|&k| k != self.primary && load[k].streams < load[k].limit)
            && let Some(ask) = s.recheck(k)
        {
            return Some(ask);
        }
        let page = s.announced.next();
        let first = s.demand.is_none() && page.is_some_and(|p| p.2 && p.1 - p.0 <= CELL);
        if let Some(at) = urgent
            && !first
        {
            let line = self.choose(&s.speed, load, Need::Now, PICTURES, now)?;
            #[cfg(test)]
            let line = (0..LINKS)
                .find(|&k| s.fixed.reserve && k != self.primary && load[k].streams < load[k].limit)
                .unwrap_or(line);
            // Behind old data, or a packet that got lost there, the answer comes late. One that
            // rests can bring the first bytes meanwhile, which hardly costs the other anything.
            if !many
                && !slow
                && (peak >= 8 * CELL || s.speed.all.growing())
                && (dropped[line] > CELL || load[line].streams > 0)
                && s.extra.as_ref().is_none_or(|e| e.0 != at)
                && let Some(k) = (0..LINKS)
                    .filter(|&k| k != line && load[k].streams == 0 && load[k].limit > 0)
                    .max_by_key(|&k| s.speed.line[k].next(now, s.speed.round, u64::MAX))
            {
                return Some(s.extra_request(k, at));
            }
            let n = if slow {
                s.first_length().min(s.ahead.max(FIRST))
            } else if many {
                // Keep the first picture on the warm connection so rested connections do not delay it.
                piece(s, line).max(FIRST)
            } else if long {
                piece(s, line)
            } else {
                // One round trip's worth.
                window.clamp(CELL, 4 << 20).next_multiple_of(CELL)
            };
            // A reader goes on there only after the index, so the rest must not be in its way.
            let until = match s.target {
                Some((at, len)) if s.demand.is_none() && !s.index_soon() => at + len,
                _ => s.size,
            };
            let range = s.missing(at, until, n)?;
            self.short = until < s.size;
            s.speed.skipped(now);
            s.jumped = Some(s.read);
            self.primary = line;
            self.resting = false;
            return Some(ask(line, range));
        }
        if let Some((start, end, _)) = page {
            // The film's long answer has more to come than fits on the line. It can wait then.
            let stocked = s.stocked();
            let bytes = load.iter().map(|l| if stocked { l.index } else { l.bytes });
            let mut free = *load;
            for (k, l) in free.iter_mut().enumerate() {
                if s.stretch((start, end), k, bytes.clone(), now).is_none() {
                    l.limit = 0;
                }
            }
            let n = s.weight((start, end));
            let line = self.choose(&s.speed, &free, Need::Page, n, now)?;
            let end = s.stretch((start, end), line, bytes, now)?;
            return Some(Ask {
                index: Some(Index::Page),
                ..ask(line, (start, end))
            });
        }
        if s.searching(now) {
            return None;
        }
        // Many servers take turns between requests, so nothing may compete with the first one.
        // But if that was kept short because of the index, the rest follows as soon as it may.
        if !many && !slow && load[self.primary].waiting && !self.short {
            return None;
        }
        s.trim();
        // It changes even when nothing is asked for a long time.
        s.stock(now);
        if load[self.primary].streams < load[self.primary].limit
            && let Some(a) = s.background(self.primary, now)
        {
            return Some(a);
        }
        if slow {
            return self.in_turn(s, load, now);
        }
        self.resting = long
            && flying > 0
            && (s.runs.iter()).any(|r| r.active && r.held() >= 4 << 20 && r.held() >= s.ahead / 2);
        // The line could do more then, and what arrives doesn't tell how much.
        s.speed.idle |= self.resting || (!many && self.backlog[self.primary].limit().is_some());
        if refill && flying > 0 {
            s.speed.idle = true;
            return None;
        }
        let need = if many {
            // One that has more under way than it should does not keep the others from working.
            let due = |(k, l): (usize, &Load)| l.bytes.min(s.speed.room(k));
            if load.iter().enumerate().map(due).sum::<u64>() < window {
                Need::Soon
            } else {
                Need::Work
            }
        } else if flying < window && (s.announced.open() == 0 || flying < full(&s.speed)) {
            // The end of the index must not get stuck behind a queue.
            Need::Soon
        } else {
            return None;
        };
        let line = self.choose(&s.speed, load, need, CELL, now)?;
        let len = piece(s, line);
        s.speed.idle = true;
        if s.cells.len() > s.most() {
            return None;
        }
        let mut order: Vec<_> = (0..s.runs.len())
            .filter(|&i| s.runs[i].active && s.follows(i, now))
            .collect();
        order.sort_by_key(|&i| (s.runs[i].have(), std::cmp::Reverse(s.runs[i].used)));
        let goal = s.portion();
        let rest = now.saturating_duration_since(s.last);
        for i in order {
            let r = &mut s.runs[i];
            let (from, pos) = (r.front.saturating_mul(CELL), r.pos);
            let (have, held) = (r.have(), r.held());
            if !r.refill(have, goal, rest)
                || (held >= 4 << 20 && held >= goal / 2 && flying >= (peak / 2).max(2 * CELL))
            {
                continue;
            }
            if let Some(range) = s.missing(from, pos.saturating_add(goal), len) {
                s.speed.idle = false;
                s.last = now;
                return Some(ask(line, range));
            }
        }
        None
    }
    /// A slow server is asked as on HTTP/1.1, with streams in place of connections: two answers in
    /// turn, the next one right after the last. A CDN needs a connection to the server behind it
    /// for each of them, so one that it has used lately is free when a skip needs it.
    fn in_turn(&mut self, s: &mut State, load: &[Load; LINKS], now: Instant) -> Option<Ask> {
        self.resting = false;
        let coming = load.iter().find_map(|l| l.coming);
        let busy: usize = load.iter().map(|l| l.streams).sum();
        if busy > 1 || !s.due(coming, s.speed.round, now) || s.cells.len() > s.most() {
            return None;
        }
        let line = self.choose(&s.speed, load, Need::Soon, CELL, now)?;
        s.read_ahead(line, load.iter().map(|l| l.bytes).sum(), coming, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (State, Planner, [Load; LINKS], Instant) {
        let t = Instant::now();
        let mut load = [Load::default(); LINKS];
        load[0].limit = 16;
        (
            State::new(
                64 << 20,
                16 << 20,
                Profile::default(),
                Duration::from_millis(10),
                t,
            ),
            Planner::new(t),
            load,
            t,
        )
    }

    #[test]
    fn one_after_skip_and_eof() {
        for places in [1, 2] {
            let (mut s, mut p, mut l, t) = setup();
            s.speed.arrived(0, 8 << 20, t);
            s.cursor(8 << 20);
            if places == 2 {
                s.cursor(0);
                s.cursor(8 << 20);
            }
            s.demand = Some((8 << 20, 1));
            let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
            assert_eq!(a.end - a.start, if places == 1 { LONG } else { 4 << 20 });
            s.reserve(a.start, a.end);
            l[0].waiting = true;
            assert!(p.next(&mut s, &l, [0; LINKS], t).is_none());
            s.demand = Some((s.size - 1, 1));
            assert_eq!(p.next(&mut s, &l, [0; LINKS], t).unwrap().end, s.size);
        }
    }

    #[test]
    fn long_answer_and_small_buffer() {
        for (ahead, expected) in [(1, FIRST), (3 << 20, 3 << 20), (32 << 20, LONG)] {
            let (mut s, mut p, l, t) = setup();
            s.ahead = ahead;
            s.demand = Some((0, 1));
            assert_eq!(p.next(&mut s, &l, [0; LINKS], t).unwrap().end, expected);
            s.demand = None;
            assert_eq!(
                p.next(&mut s, &l, [0; LINKS], t).unwrap().end,
                expected.min(ahead.next_multiple_of(CELL))
            );
        }
    }

    #[test]
    fn flow_window_and_rest_after_skip() {
        let (mut s, mut p, mut l, t) = setup();
        assert_eq!(p.window(&s.speed, 0), 2 * CELL * 5 / 4);
        s.speed.arrived(0, 4 * CELL, t);
        assert_eq!(p.window(&s.speed, 0), 14 * CELL * 5 / 4);
        p.prompt[0] = true;
        assert_eq!(p.window(&s.speed, 0), 14 * CELL);
        assert_eq!(p.window(&s.speed, 1), 14 * CELL * 5 / 4);
        s.reserve(0, LONG);
        s.store(0, &vec![0; LONG as usize / 2]);
        l[0].bytes = LONG / 2;
        assert!(p.next(&mut s, &l, [0; LINKS], t).is_none());
        assert_eq!(p.window(&s.speed, 0), 4 * CELL);
        assert_eq!(Planner::wanted(&s, &Asked::new(0, PIECE), t), PIECE);
        assert_eq!(Planner::wanted(&s, &Asked::new(0, PIECE + 1), t), 0);
        s.cursor(32 << 20);
        s.demand = Some((32 << 20, 1));
        assert!(p.next(&mut s, &l, [0; LINKS], t).is_some());
        assert!(!p.resting);
        s.speed.width = 4;
        assert_eq!(p.window(&s.speed, 0), 2 * s.speed.room(0));
        assert_eq!(p.window(&s.speed, 1), 4 * CELL);
        s.speed.arrived(0, LONG, t);
        assert_eq!(p.window(&s.speed, 0), LONG);
        s.speed.width = 1;
        assert_eq!(p.window(&s.speed, 0), LONG);
        p.resting = true;
        let (s, ..) = setup();
        assert_eq!(p.window(&s.speed, 0), 2 * CELL);
    }

    /// A film that plays on connection 0, with `held` in hand and 4 MiB per round trip.
    fn playing(held: u64) -> (State, Planner, [Load; LINKS], Instant) {
        let (mut s, mut p, mut l, mut t) = setup();
        (s.size, s.ahead) = (4 << 30, 180 << 20);
        l[1].limit = 16;
        for _ in 0..20 {
            t += s.speed.round;
            s.speed.arrived(0, 4 << 20, t);
            s.speed.tick(t, [true; LINKS]);
        }
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        s.reserve(a.start, a.end);
        s.reserve(a.end, held + LONG);
        for i in 0..held / CELL {
            s.store(i * CELL, &[0; CELL as usize]);
        }
        (l[0].streams, l[0].bytes, l[0].streaming) = (1, LONG, true);
        s.advance();
        (s, p, l, t)
    }

    #[test]
    fn little_under_way_with_plenty_in_hand() {
        for (held, relaxed) in [(4 << 20, false), (40 << 20, true)] {
            let (mut s, mut p, ..) = playing(held);
            assert_eq!(s.relaxed(), relaxed);
            let window = p.window(&s.speed, 0);
            p.backlog[0].begin(1 << 20, window);
            assert_eq!(p.window(&s.speed, 0), 1 << 20);
            assert_eq!(p.window(&s.speed, 1), window);
            s.demand = Some((1 << 30, 1));
            assert!(!s.relaxed());
        }
    }

    /// One request brings a refill, also where several connections load faster than one.
    #[test]
    fn one_request_tops_up_a_full_buffer() {
        const HELD: u64 = 40 << 20;
        for (missing, one) in [(5 * CELL, true), (8 << 20, false)] {
            let (mut s, mut p, mut l, t) = playing(HELD);
            for at in (HELD..HELD + LONG).step_by(CELL as usize) {
                s.store(at, &[0; CELL as usize]);
            }
            s.advance();
            s.speed.width = 8;
            s.ahead = HELD + LONG + missing;
            (l[0].streams, l[0].bytes, l[0].streaming) = (0, 0, false);
            l.iter_mut().for_each(|l| l.limit = 16);
            let t = t + Duration::from_millis(200);
            let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
            assert_eq!(a.start, HELD + LONG);
            assert_eq!(a.end == s.ahead, one);
            s.reserve(a.start, a.end);
            (l[a.line].streams, l[a.line].bytes) = (1, a.end - a.start);
            // The film goes on, and so there is something to ask for again.
            s.cursor(4 * CELL);
            let next = p.next(&mut s, &l, [0; LINKS], t + Duration::from_millis(200));
            assert_eq!(next.is_none(), one);
            // The line could do more, so this says nothing about its speed.
            assert_eq!(s.speed.idle, one);
        }
    }

    /// After a skip with several connections, the warm connection asks for at least `FIRST`
    /// so the first picture does not wait on connections that have rested.
    #[test]
    fn a_skip_with_several_connections_asks_at_least_first() {
        let place = 1 << 30;
        let (mut s, mut p, mut l, t) = playing(40 << 20);
        s.speed.width = 8;
        s.cursor(place);
        s.demand = Some((place, 1));
        (l[0].streams, l[0].bytes, l[0].streaming) = (0, 0, false);
        l.iter_mut().for_each(|l| l.limit = 16);
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!(a.start, place);
        assert!(a.end - a.start >= FIRST, "got {} bytes", a.end - a.start);
    }

    #[test]
    fn a_skip_asks_a_resting_connection_as_well() {
        let place = (1 << 30) + 5;
        let (mut s, mut p, mut l, t) = playing(40 << 20);
        s.cursor(place);
        s.demand = Some((place, 1));
        (l[0].streams, l[0].bytes, l[0].streaming) = (0, 0, false);
        let mut dropped = [0; LINKS];
        dropped[0] = 4 << 20;
        // The first bytes come from there, while the other one still brings the last place.
        let a = p.next(&mut s, &l, dropped, t).unwrap();
        assert_eq!((a.line, a.start, a.extra), (1, place, true));
        assert_eq!(a.end, place + CELL);
        l[1].streams = 1;
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!((a.line, a.extra), (0, false));
        assert!((a.start..a.end).contains(&place));
        s.reserve(a.start, a.end);
        (l[0].streams, l[0].waiting) = (1, true);
        assert!(p.next(&mut s, &l, [0; LINKS], t).is_none());

        // Nothing is in the way of the answer.
        let (mut s, mut p, mut l, t) = playing(40 << 20);
        s.cursor(place);
        s.demand = Some((place, 1));
        (l[0].streams, l[0].bytes, l[0].streaming) = (0, 0, false);
        assert!(!p.next(&mut s, &l, [0; LINKS], t).unwrap().extra);
    }

    /// While the film fills a slow line, no answer shows any more that only the first was slow.
    #[test]
    fn a_slow_first_answer_is_checked_at_once() {
        for (first, expected) in [(90, true), (52, false)] {
            let (mut s, mut p, mut l, t) = setup();
            s.speed = Speed::new(Duration::from_millis(50), Duration::ZERO, t);
            s.speed
                .answer(t, Duration::from_millis(first), Duration::MAX, 0);
            s.speed.suspect();
            s.cursor(0);
            s.reserve(0, 10 * CELL);
            // The other connection is still being opened at first.
            let mut probes = vec![];
            for limit in [0, 100, 100] {
                l[1].limit = limit;
                let a = p.next(&mut s, &l, [0; LINKS], t);
                probes.push(a.filter(|a| a.probe).map(|a| (a.line, a.start)));
            }
            let probe = expected.then_some((1, 10 * CELL));
            assert_eq!(probes, [None, probe, None]);
        }
    }

    #[test]
    fn pieces_window_and_streams() {
        let (mut s, mut p, mut l, t) = setup();
        s.speed.arrived(0, 10 * CELL, t);
        assert_eq!(p.next(&mut s, &l, [0; LINKS], t).unwrap().end, LONG);
        s.ahead = 32 << 20;
        s.cursor(32 << 20);
        s.cursor(0);
        for n in [0, 8 << 20] {
            s.reserve(32 << 20, (32 << 20) + n);
            s.reserve(0, n);
            let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
            assert_eq!((a.start, a.end - a.start), (n, 9 * CELL));
        }
        l[0].bytes = 35 * CELL;
        assert!(p.next(&mut s, &l, [0; LINKS], t).is_none());
        l[0].bytes = 1;
        l[0].streams = 2;
        l[0].limit = 2;
        assert!(p.next(&mut s, &l, [0; LINKS], t).is_none());
        l[0].limit = 100;
        l[0].streams = 31;
        assert!(p.next(&mut s, &l, [0; LINKS], t).is_some());
        l[1].streams = 1;
        assert!(p.next(&mut s, &l, [0; LINKS], t).is_none());
    }

    #[test]
    fn reserve_after_cancellation() {
        for (bytes, expected) in [(CELL, 0), (16 * CELL, 1)] {
            let (mut s, mut p, mut l, t) = setup();
            l[1] = l[0];
            for k in 0..2 {
                s.speed.arrived(k, 2 << 20, t);
            }
            s.cursor(8 << 20);
            s.demand = Some((8 << 20, 1));
            let mut dropped = [0; LINKS];
            dropped[0] = bytes;
            assert_eq!(p.next(&mut s, &l, dropped, t).unwrap().line, expected);
        }
    }

    #[test]
    fn index_pages_before_film_data() {
        use huitzil_core::{HintPriority::Now, TransportHint::*};
        let (mut s, mut p, mut l, t) = setup();
        let (offset, len) = (40 << 20, 100);
        s.hint(WillRead {
            offset,
            len,
            priority: Now,
        });
        s.hint(Landing {
            offset: 8 << 20,
            len,
        });
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!((a.start, a.index), (offset, Some(Index::Page)));
        s.announced.sent(&a.request());
        l[0].streams = 1;
        let b = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!(b.start, 8 << 20);
        s.reserve(b.start, b.start + CELL);
        // The film may follow there, but not where the index is read.
        s.cursor(40 << 20);
        s.runs.iter_mut().for_each(|r| r.active = true);
        let c = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!((c.start, c.index), (b.start + CELL, None));
        s.reserve(c.start, b.start + s.portion());
        assert_eq!(p.next(&mut s, &l, [0; LINKS], t), None);
    }

    #[test]
    fn an_answer_with_the_index_outlives_a_landing() {
        use huitzil_core::TransportHint::{Landing, SeekTarget};
        // The opening asked for the beginning of the file, and the index begins there.
        let (mut s, _, _, t) = setup();
        s.reserve(0, LONG);
        page(&mut s, 15_000, 8 * CELL);
        s.hint(Landing {
            offset: 40 << 20,
            len: 100,
        });
        let rest = Asked::new(2 * CELL + 5, LONG);
        assert_eq!(Planner::wanted(&s, &rest, t), 9 * CELL - rest.start);
        assert_eq!(Planner::wanted(&s, &Asked::new(9 * CELL, LONG), t), 0);
        // After another skip only what is announced then counts.
        s.hint(SeekTarget { offset: 0, len: 0 });
        assert_eq!(Planner::wanted(&s, &rest, t), 0);
        page(&mut s, 3 * CELL, 100);
        assert_eq!(Planner::wanted(&s, &rest, t), 4 * CELL - rest.start);
    }

    /// Two connections on a full line. The first one has carried all of it.
    fn full_line(bytes: u64) -> (State, Planner, [Load; LINKS], Instant) {
        let (mut s, p, mut l, mut t) = setup();
        l[1] = l[0];
        for _ in 0..12 {
            t += s.speed.round;
            s.speed.arrived(0, bytes, t);
            s.speed.tick(t, [true; LINKS]);
        }
        assert!(!s.speed.all.growing());
        (s, p, l, t)
    }
    fn page(s: &mut State, offset: u64, len: u64) {
        s.hint(huitzil_core::TransportHint::WillRead {
            offset,
            len,
            priority: huitzil_core::HintPriority::Now,
        });
    }

    #[test]
    fn a_page_counts_with_its_beginning_and_a_skip_with_its_pictures() {
        // Connection 0 has a queue of two round trips, the other one is new: 16 KiB take it two, and
        // 1 MiB at least six.
        for (skip, queue, line) in [
            (false, 0, 0),
            (false, 3 * CELL, 1),
            (true, 3 * CELL, 0),
            (true, 100 * CELL, 0),
        ] {
            let (mut s, mut p, mut l, t) = full_line(CELL);
            l[0].bytes = queue;
            l[0].streams = usize::from(queue > 0);
            if skip {
                s.cursor(40 << 20);
                s.demand = Some((40 << 20, 1));
            } else {
                page(&mut s, 40 << 20, 16384);
            }
            let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
            assert_eq!(a.line, line, "{skip} {queue}");
        }
    }

    #[test]
    fn a_skip_does_not_flee_from_what_shares_the_line() {
        // What was cancelled still comes, on whatever connection the skip goes. Without a full line
        // the other connection would be quicker.
        let (mut s, mut p, l, t) = full_line(CELL);
        for k in 1..2 {
            s.speed.arrived(k, 2 << 20, t);
        }
        s.cursor(40 << 20);
        s.demand = Some((40 << 20, 1));
        let mut dropped = [0; LINKS];
        dropped[0] = 2 * CELL;
        assert_eq!(p.next(&mut s, &l, dropped, t).unwrap().line, 0);
    }

    #[test]
    fn long_parts_wait_for_room_and_reads_do_not() {
        let (mut s, mut p, mut l, t) = full_line(2 * CELL);
        page(&mut s, 40 << 20, 1 << 20);
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!((a.start, a.end - a.start), (40 << 20, 6 * CELL));
        s.announced.sent(&a.request());
        l[0].bytes = s.speed.window();
        l[0].streams = 1;
        assert_eq!(p.next(&mut s, &l, [0; LINKS], t), None);
        s.announced.waiting = Some(a.end + 10);
        let b = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!((b.start, b.end - b.start), (a.end, CELL));
        s.announced.sent(&b.request());
        // Now the read waits for what is under way.
        assert_eq!(p.next(&mut s, &l, [0; LINKS], t), None);
        // A small part needs no room.
        page(&mut s, 50 << 20, CELL);
        assert_eq!(p.next(&mut s, &l, [0; LINKS], t).unwrap().start, 50 << 20);
    }

    #[test]
    fn a_skip_gets_long_parts_at_once() {
        // Its landing depends on all of the part, so many small requests don't help. All of it
        // takes the warm connection fewer round trips, while its beginning came sooner on the other.
        let (mut s, mut p, mut l, t) = full_line(8 * CELL);
        (l[0].bytes, l[0].streams) = (16 * CELL, 1);
        s.hint(huitzil_core::TransportHint::SeekTarget { offset: 9, len: 0 });
        page(&mut s, 40 << 20, 900 << 10);
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!((a.line, a.end - a.start), (0, 900 << 10));
    }

    #[test]
    fn long_parts_do_not_wait_for_the_whole_film() {
        // The film's long answer always has more to come than the window, and plenty is in hand.
        let (mut s, mut p, mut l, t) = full_line(2 * CELL);
        s.reserve(0, 4 << 20);
        s.cells.values_mut().for_each(|c| c.flying = false);
        s.reserve(4 << 20, 20 << 20);
        s.stock(t);
        (l[0].bytes, l[0].streams, l[0].streaming) = (16 << 20, 1, true);
        s.hint(huitzil_core::TransportHint::WillRead {
            offset: 40 << 20,
            len: 2 * CELL,
            priority: huitzil_core::HintPriority::Soon,
        });
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        assert_eq!((a.start, a.index), (40 << 20, Some(Index::Page)));
    }

    #[test]
    fn a_landing_asks_for_its_length_while_much_of_the_index_is_missing() {
        for (index, len) in [(2 * CELL, LONG), (2 * CELL + 1, 2 * CELL)] {
            let (mut s, mut p, mut l, t) = full_line(CELL);
            page(&mut s, 40 << 20, index);
            s.hint(huitzil_core::TransportHint::Landing {
                offset: 8 << 20,
                len: CELL + 1,
            });
            let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
            assert_eq!((a.start, a.end - a.start), (8 << 20, len));
            s.reserve(a.start, a.end);
            (l[0].streams, l[0].bytes, l[0].waiting) = (1, len, true);
            let mut pages = vec![];
            while let Some(a) = p.next(&mut s, &l, [0; LINKS], t) {
                assert_eq!(a.index, Some(Index::Page));
                s.announced.sent(&a.request());
                pages.push(a.request());
            }
            // The index is there before the answer. The film goes on behind a short one.
            for a in pages {
                s.deliver(&a, a.start, &vec![0; (a.end - a.start) as usize]);
            }
            let b = p.next(&mut s, &l, [0; LINKS], t);
            assert_eq!(b.map(|b| b.start), (len < LONG).then_some(a.end));
        }
    }

    #[test]
    fn the_end_of_the_index_gets_no_queue_in_front() {
        // 4 cells per round trip. The window would allow a quarter more.
        for (bytes, film) in [(3 * CELL, true), (4 * CELL, false)] {
            let (mut s, mut p, mut l, t) = full_line(4 * CELL);
            page(&mut s, 40 << 20, CELL);
            let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
            s.announced.sent(&a.request());
            s.hint(huitzil_core::TransportHint::Landing {
                offset: 8 << 20,
                len: 100,
            });
            s.reserve(8 << 20, (8 << 20) + CELL);
            (l[0].streams, l[0].bytes) = (2, bytes);
            assert!(bytes < s.speed.window());
            let a = p.next(&mut s, &l, [0; LINKS], t);
            assert_eq!(a.map(|a| a.start), film.then_some((8 << 20) + CELL));
        }
    }

    #[test]
    fn both_cursors() {
        let (mut s, mut p, l, t) = setup();
        s.cursor(32 << 20);
        s.cursor(0);
        let a = p.next(&mut s, &l, [0; LINKS], t).unwrap();
        s.reserve(a.start, a.end);
        assert_eq!(p.next(&mut s, &l, [0; LINKS], t).unwrap().start, 32 << 20);
    }
}
