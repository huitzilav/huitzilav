// SPDX-License-Identifier: MPL-2.0
//! What the connections of one file carry, and how many of them are worth using. Shared by the
//! planners for HTTP/1.1 (HTTP-D62) and HTTP/2 (HTTP-D64). No I/O, the caller passes the time.
use super::*;

/// The most connections for one file.
pub(super) const LINKS: usize = 8;
/// How long a comparison holds.
const KNOWN: Duration = Duration::from_secs(60);
const PAUSE: Duration = Duration::from_secs(2);
/// How long hardly anything may be in hand before more connections are tried.
const DRY: Duration = Duration::from_secs(1);
const SHORTEST: Duration = Duration::from_millis(5);
/// What a server sends at first on a new connection, or after a rest: ten packets (RFC 6928).
const FLIGHT: u64 = 14 << 10;
/// The most to ask at once of a long part of the index.
const LARGE: u64 = 1 << 20;

/// A connection says nothing. It may be dead, or the server needs long for that part of the file. If
/// another one gets an answer for the same part, it is dead (HTTP-D80).
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) enum Second {
    /// There is no doubt, or nothing that another one could be asked for.
    #[default]
    None,
    /// Another one could be asked.
    Open,
    /// It was, and has not answered yet.
    Asked,
    /// It has answered, so this one is dead. The reader may have gone on by now.
    Came,
}
/// What a connection still has to bring.
#[derive(Clone, Copy, Default)]
pub(super) struct Owed {
    pub bytes: u64,
    /// Since the oldest request for it was sent.
    pub age: Duration,
    /// Since its last byte.
    pub heard: Duration,
    /// How often the next of these bytes were given up on a connection before.
    pub tries: u32,
    /// The answer that should bring the next of these bytes has begun.
    pub begun: bool,
    /// Whether only that part of the file is slow, if the answer has not begun.
    pub doubt: Second,
    /// It has brought data before and takes more requests.
    pub ready: bool,
    /// It has never brought anything.
    pub fresh: bool,
    /// It has to bring what a reader needs next. Closing any other one would only waste what is on
    /// its way.
    pub next: bool,
}
/// What one connection delivers, or all together.
pub(super) struct Pace {
    start: Instant,
    recent: u64,
    /// Bytes per round trip, without the rounds that say nothing about the line.
    rounds: VecDeque<u64>,
    /// What the rounds say, see the functions of these names. The planners ask with every piece of data.
    grows: bool,
    rises: bool,
    steady: bool,
    best: u64,
    mean: u64,
    /// How many of them count for the mean.
    span: usize,
    heard: Option<Instant>,
    total: u64,
    /// The same since the connection last rested.
    carried: u64,
}
impl Pace {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            recent: 0,
            rounds: VecDeque::new(),
            grows: true,
            rises: true,
            steady: false,
            best: 0,
            mean: 0,
            span: 5,
            heard: None,
            total: 0,
            carried: 0,
        }
    }
    fn arrived(&mut self, n: u64, now: Instant, round: Duration) {
        if self.rested(now, round) {
            self.carried = 0;
        }
        self.carried += n;
        self.recent += n;
        self.total += n;
        self.heard = Some(now);
    }
    /// Ends a round when it is time. `full`: enough was asked for all the time, and it was coming.
    /// Returns what a round says about the line.
    fn tick(&mut self, now: Instant, round: Duration, full: bool) -> Option<Option<u64>> {
        let elapsed = now.duration_since(self.start);
        if elapsed < round {
            return None;
        }
        self.start = now;
        // The caller may look later than one round after the last time.
        let received = std::mem::take(&mut self.recent) as f64;
        let received = (received * round.as_secs_f64() / elapsed.as_secs_f64()) as u64;
        if !full
            && received
                <= self
                    .rounds
                    .iter()
                    .rev()
                    .take(10)
                    .copied()
                    .max()
                    .unwrap_or_default()
        {
            return Some(None);
        }
        self.rounds.push_back(received);
        self.span = ((0.3 / round.as_secs_f64()) as usize).max(5);
        while self.rounds.len() > self.span.max(10) {
            self.rounds.pop_front();
        }
        self.sum_up();
        Some(full.then_some(received))
    }
    /// Bytes per round trip at best, over the last ten.
    pub fn peak(&self) -> u64 {
        if self.growing() {
            let last = self.rounds.back().copied().unwrap_or_default();
            return last.max(self.recent);
        }
        self.best
    }
    /// The rounds are different ones now.
    fn sum_up(&mut self) {
        let last = self.rounds.iter().rev();
        let mut threes = self.threes().rev();
        let now = threes.next();
        let before = threes.max();
        // Fewer than three say little.
        let grows = before <= now
            && last
                .clone()
                .zip(last.skip(1))
                .take(2)
                .all(|(b, a)| b * 5 > a * 6);
        self.best = now.max(before).unwrap_or_default();
        self.grows = self.rounds.len() < 3 || grows;
        let before = self.threes().rev().skip(3).max();
        self.rises = self.grows
            || before.is_none_or(|n| self.threes().next_back().is_some_and(|m| m * 5 > n * 6));
        self.steady = !self.grows
            && self.rounds.len() >= 6
            && self
                .threes()
                .rev()
                .step_by(3)
                .take(2)
                .all(|n| n * 10 >= self.best * 9)
            && self
                .rounds
                .iter()
                .rev()
                .take(6)
                .all(|n| n * 4 <= self.best * 5);
        self.mean = self.last(self.span);
    }
    /// The averages of three round trips in a row, oldest first. Behind a lost packet nothing
    /// arrives for a while, and then everything at once, so one round trip alone says little.
    fn threes(&self) -> impl DoubleEndedIterator<Item = u64> + '_ {
        let last = self.rounds.len().saturating_sub(2);
        (last.saturating_sub(8)..last).map(|i| self.rounds.range(i..i + 3).sum::<u64>() / 3)
    }
    /// The speed is still rising.
    fn rising(&self) -> bool {
        self.rises
    }
    /// The last six round trips brought as much as the best: the line is full.
    fn steady(&self) -> bool {
        self.steady
    }
    /// The mean of the last five, and of at least 300 ms: if a line gets longer, nothing comes for
    /// many of the old round trips.
    pub fn mean(&self) -> u64 {
        self.mean
    }
    fn last(&self, n: usize) -> u64 {
        let n = self.rounds.len().min(n);
        self.rounds.iter().rev().take(n).sum::<u64>() / n.max(1) as u64
    }
    /// Each of the last round trips brought more than the one before. If it was as fast before those,
    /// it only recovers, and more under way would make packets get lost again.
    pub fn growing(&self) -> bool {
        self.grows
    }
    /// Its server starts slowly again, or never got further.
    pub fn cold(&self, now: Instant, round: Duration) -> bool {
        self.total < 4 * CELL || self.rested(now, round)
    }
    fn rested(&self, now: Instant, round: Duration) -> bool {
        let long = |t| now.duration_since(t) > (4 * round).max(Duration::from_secs(1));
        self.heard.is_none_or(long)
    }
    /// What the next round trip can bring. It is twice as much each time, until the line is `full`.
    pub fn next(&self, now: Instant, round: Duration, full: u64) -> u64 {
        let before = if self.rested(now, round) {
            0
        } else {
            // With the first bytes, the others of that round trip are here soon.
            self.carried.max(FLIGHT)
        };
        (FLIGHT + before).min(full)
    }
}

/// The speed over longer times, in bytes per round trip.
#[derive(Default)]
struct Trend {
    sum: u64,
    rounds: u32,
    /// How long nothing arrived in these rounds.
    silent: Duration,
    /// Means of the last two stretches, and how many there were since the last change.
    last: [u64; 2],
    count: usize,
    /// The part of the two in which nothing arrived.
    pauses: [f64; 2],
    /// The best stretch among the last 50 to 100.
    best: [u64; 2],
    age: u32,
    /// What one connection brought when it had filled the line, for the next comparison.
    full: Option<u64>,
}
impl Trend {
    /// True at the end of a stretch. `silent`: how long nothing arrived in this round.
    fn add(&mut self, n: u64, silent: Duration, round: Duration) -> bool {
        self.sum += n;
        self.silent += silent.min(round);
        self.rounds += 1;
        if self.rounds < 4 || self.rounds * round < Duration::from_millis(100) {
            return false;
        }
        let mean = self.sum / u64::from(self.rounds);
        self.last = [self.last[1], mean];
        let pauses = self.silent.as_secs_f64() / (self.rounds * round).as_secs_f64();
        self.pauses = [self.pauses[1], pauses];
        self.count += 1;
        self.age += 1;
        if self.age > 50 {
            self.best = [0, self.best[0]];
            self.age = 0;
        }
        self.best[0] = self.best[0].max(mean);
        self.pause();
        true
    }
    fn pause(&mut self) {
        (self.sum, self.rounds, self.silent) = (0, 0, Duration::ZERO);
    }
    fn mean(&self) -> u64 {
        (self.last[0] + self.last[1]) / 2
    }
    fn best(&self) -> u64 {
        self.best[0].max(self.best[1])
    }
    /// It is still speeding up by itself, and quickly. A server that has left its quick start may
    /// grow by only 5 % per round trip, which is 22 % here.
    fn rising(&self) -> bool {
        self.last[1] * 2 > self.last[0] * 3
    }
    /// It was as fast as ever for two stretches.
    fn level(&self) -> bool {
        self.last.iter().all(|n| n * 10 > self.best() * 9)
    }
    /// The last two stretches brought about as much as the best one.
    fn even(&self) -> bool {
        self.last.iter().all(|n| n * 4 > self.best() * 3)
    }
    /// In one of the two stretches data kept coming, so something on the way was full. A connection
    /// that is held back by lost packets brings a burst per round trip and is silent in between.
    fn flows(&self) -> bool {
        self.pauses.iter().any(|&p| p < 0.6)
    }
}
/// A full stock goes up and down by less, as it is filled up in parts.
const SWING: u64 = 3 << 20;
/// What the reader has in hand, looked at after each stretch.
struct Stock {
    held: u64,
    last: u64,
    grew: bool,
    /// How many stretches in a row it has been falling, and since when and from where.
    falls: u32,
    top: (u64, Instant),
    /// It has been falling by more than `SWING`, and rising by less since.
    sinks: bool,
    /// The most in hand while it does not sink, the least while it does.
    turn: u64,
}
impl Stock {
    fn hold(&mut self, held: u64) {
        self.held = held;
        self.turn = if self.sinks {
            self.turn.min(held)
        } else {
            self.turn.max(held)
        };
        if held.abs_diff(self.turn) > SWING {
            (self.turn, self.sinks) = (held, !self.sinks);
        }
    }
    fn look(&mut self, now: Instant) {
        self.grew = self.held > self.last;
        if self.held < self.last {
            self.falls += 1;
        } else {
            self.falls = 0;
            self.top = (self.held, now);
        }
        self.last = self.held;
    }
    /// The reader is elsewhere, where nothing is in hand.
    fn restart(&mut self, now: Instant) {
        (self.held, self.last, self.grew, self.falls) = (0, 0, false, 0);
        self.top = (0, now);
        (self.turn, self.sinks) = (0, false);
    }
    /// It keeps falling and will be used up within ten seconds.
    fn ending(&self, now: Instant) -> bool {
        let lost = self.top.0.saturating_sub(self.held) as f64;
        let took = now.saturating_duration_since(self.top.1).as_secs_f64();
        self.falls >= 2 && self.held as f64 * took < 10. * lost
    }
}
/// Why less arrives than before.
#[derive(Clone, Copy, PartialEq)]
enum Doubt {
    /// It does not, or nobody asked yet.
    None,
    /// A ping has to tell. Until it is back, nothing changes.
    Asked,
    /// The line is slower. No more pings until it is as fast as before.
    Slower,
}
/// Before more connections are tried, one that rests is asked whether the line is full.
#[derive(Clone, Copy, PartialEq)]
enum Probe {
    None,
    Wanted,
    Sent(Instant),
}
/// While another number of connections is tried.
#[derive(Clone, Copy)]
struct Trial {
    before: usize,
    /// The speed it had.
    speed: u64,
    /// The one to stay with when there is no time to compare.
    safe: usize,
    /// Enough was in hand at some time since it began.
    eased: bool,
}
#[derive(Debug, PartialEq)]
pub(super) enum Recovery {
    /// It rests, so it may answer while all others are silent.
    Ask(usize),
    /// Dead, like all others that it was in use with.
    Replace(usize),
    /// Silent while another one delivers. The server may only take its time for that part of the
    /// file.
    Late(usize),
}

pub(super) struct Speed {
    last_byte: Option<(usize, Instant)>,
    question: Option<Instant>,
    questions: u32,
    pub opened: Option<usize>,
    pub line: [Pace; LINKS],
    /// All connections together.
    pub all: Pace,
    /// The shortest connect: one round trip without any server time.
    pub connect: Duration,
    /// How long the last requests took that met an idle line.
    quiet: VecDeque<Duration>,
    /// Those that took much longer than expected, since the last that did not. And when the
    /// request for the first of them was sent.
    late: (u32, Instant),
    /// How long the last answers took, as long as all of them were late.
    delayed: VecDeque<Duration>,
    /// The first answers have shown the server's own time.
    known: bool,
    /// One more answer has to show it, see `warmed`.
    again: bool,
    /// Round trip and server time.
    pub round: Duration,
    /// The server's own time for each request, as the first answers showed it.
    pub think: Duration,
    /// More could have been under way at some time in this round, but the reader needs no more.
    pub idle: bool,
    /// Enough is in hand that nothing is urgent.
    calm: bool,
    /// So much is in hand that one connection has the time to take over from several.
    plenty: bool,
    /// Since when hardly anything is.
    dry: Option<Instant>,
    stock: Stock,
    /// A skip leaves a gap that is nobody's fault.
    settled: Instant,
    doubt: Doubt,
    /// A connection rests, so what is asked there waits for nothing but the line.
    pub rests: bool,
    /// It can take a ping.
    pub pings: bool,
    /// The server needs time for every request (HTTP/1.1).
    pub slow: bool,
    /// So much may be under way until the first round trips have shown what the line can do.
    pub beginning: u64,
    /// How long nothing arrived in this round, apart from what is usual between two packets.
    pauses: Duration,
    probe: Probe,
    /// Answers began to be late, so a ping should tell why.
    suspect: bool,
    /// It told that the way is as short as before, and no answer was quick since.
    denied: bool,
    /// The round trip before a ping said that it is longer now, until another one confirms that.
    was: Option<Duration>,
    trend: Trend,
    /// How many connections carry the pieces. One alone gets everything in order, but where
    /// packets get lost or a server holds each connection back, several together are faster.
    pub width: usize,
    trial: Option<Trial>,
    /// Bytes per second of one connection, if it was steady before several were tried for the first
    /// time. Then the server holds each one back.
    alone: Option<f64>,
    tried: bool,
    /// When more or fewer may be tried again.
    more: Instant,
    fewer: Instant,
    pause: Duration,
}
impl Speed {
    /// `think` is the time this server needed for a request before, if known.
    pub fn new(connect: Duration, think: Duration, now: Instant) -> Self {
        let connect = connect.max(SHORTEST);
        Self {
            last_byte: None,
            question: None,
            questions: 0,
            opened: None,
            line: std::array::from_fn(|_| Pace::new(now)),
            all: Pace::new(now),
            connect,
            quiet: VecDeque::new(),
            late: (0, now),
            delayed: VecDeque::new(),
            known: !think.is_zero(),
            again: false,
            round: connect + think,
            think,
            idle: false,
            calm: false,
            plenty: false,
            dry: None,
            stock: Stock {
                held: 0,
                last: 0,
                grew: false,
                falls: 0,
                top: (0, now),
                sinks: false,
                turn: 0,
            },
            settled: now,
            doubt: Doubt::None,
            rests: false,
            pings: false,
            slow: false,
            beginning: 0,
            pauses: Duration::ZERO,
            probe: Probe::None,
            suspect: false,
            denied: false,
            was: None,
            trend: Trend::default(),
            width: 1,
            trial: None,
            alone: None,
            tried: false,
            more: now,
            fewer: now,
            pause: PAUSE,
        }
    }
    pub fn connected(&mut self, took: Duration) {
        self.connect = self.connect.min(took).max(SHORTEST);
    }
    pub fn many(&self) -> bool {
        self.width > 1
    }
    /// How many connections to keep.
    pub fn links(&self) -> usize {
        self.width.max(self.trial.map_or(2, |t| t.before))
    }
    /// A new connection takes the place of number `k`.
    pub fn renew(&mut self, k: usize, now: Instant) {
        self.line[k] = Pace::new(now);
        self.probe = Probe::None;
    }
    pub fn arrived(&mut self, k: usize, n: u64, now: Instant) {
        if n > 0 {
            self.heard(k, now);
        }
        if let Some(heard) = self.all.heard {
            let pause = now.saturating_duration_since(heard);
            let packet = Duration::from_secs_f64(CELL as f64 / 2. / self.rate());
            if pause > packet.max(self.connect / 4) {
                self.pauses += pause;
            }
        }
        self.line[k].arrived(n, now, self.round);
        self.all.arrived(n, now, self.round);
    }
    pub fn heard(&mut self, k: usize, now: Instant) {
        self.last_byte = Some((k, now));
        self.question = None;
        self.questions = 0;
        self.opened = None;
    }
    pub fn opened(&mut self, k: usize) {
        self.opened = Some(k);
    }
    pub fn silent(&self, owed: &[Owed; LINKS], now: Instant) -> Duration {
        let age = owed
            .iter()
            .filter(|o| o.bytes > 0)
            .map(|o| o.age)
            .max()
            .unwrap_or_default();
        self.last_byte
            .map_or(age, |(_, t)| age.min(now.saturating_duration_since(t)))
    }
    /// The round trip without the server's own time.
    fn way(&self) -> Duration {
        self.round.saturating_sub(self.think).max(SHORTEST)
    }
    /// How long a connection that works may bring nothing. The server's own time counts once, and not
    /// at all in the middle of an answer.
    fn longest(&self, begun: bool) -> Duration {
        let think = if begun { Duration::ZERO } else { self.think };
        DRY.max(8 * self.way() + think)
    }
    /// The same for all connections together.
    pub fn dead_after(&self, owed: &[Owed; LINKS]) -> Duration {
        self.longest(owed.iter().any(|o| o.bytes > 0 && o.next && o.begun))
    }
    /// How long to wait for the answer to one more request. The server may take longer this time.
    fn grace(&self, begun: bool) -> Duration {
        let think = if begun { Duration::ZERO } else { self.think };
        (5 * self.way() + 2 * think).max(Duration::from_millis(300))
    }
    /// The server may still be busy with that part of the file. A new request would start from the
    /// beginning, so this one stays in place much longer than one that is surely dead.
    fn held(&self, o: &Owed) -> bool {
        let tries = 2u32.pow(o.tries.min(6));
        let limit = match o.doubt {
            Second::None | Second::Came => return false,
            // It never brought anything, so perhaps the server doesn't want this many.
            Second::Open if o.fresh => return false,
            // Perhaps no other one has room for a request.
            Second::Open => self.doubted(o).mul_f32(1.5),
            Second::Asked => 4 * self.longest(false) * tries,
        };
        o.age.min(o.heard) < limit
    }
    /// After how long another connection is asked for the next bytes of this one as well.
    fn doubted(&self, o: &Owed) -> Duration {
        let patience = if !self.calm && (self.many() || o.fresh) {
            self.grace(false)
        } else {
            self.longest(false)
        };
        patience * 2u32.pow(o.tries.min(6))
    }
    /// The connection whose next bytes another one should be asked for as well.
    pub fn doubtful(&self, owed: &[Owed; LINKS]) -> Option<usize> {
        (0..LINKS).find(|&k| {
            let o = &owed[k];
            o.doubt == Second::Open
                && !o.fresh
                && o.bytes > 0
                && o.age.min(o.heard) >= self.doubted(o)
        })
    }
    /// `skip`: the reader waits for something that was not asked yet.
    pub fn outage(
        &mut self,
        owed: &[Owed; LINKS],
        rest: Option<usize>,
        pending: Option<usize>,
        skip: bool,
        now: Instant,
    ) -> Option<Recovery> {
        let limit = self.dead_after(owed);
        let patience = self.grace(false);
        let next = |o: &Owed| o.next && o.bytes > 0 && o.age.min(o.heard) >= limit;
        // Another connection has delivered since this one went quiet. A new request starts from the
        // beginning, so each gets twice as long. After a skip nobody needs those bytes any more, but
        // the connection must not get the next request.
        if let Some((line, t)) = self.last_byte
            && let Some(k) = (0..LINKS).find(|&k| {
                let o = &owed[k];
                let quiet = o.age.min(o.heard);
                let tries = if o.next { o.tries.min(6) } else { 0 };
                k != line
                    && !self.held(o)
                    && o.bytes > 0
                    && (o.next || skip || o.doubt == Second::Came)
                    && quiet >= self.longest(o.begun) * 2u32.pow(tries)
                    && now.saturating_duration_since(t) < quiet
            })
        {
            return Some(Recovery::Late(k));
        }
        let silence = self.silent(owed, now);
        if silence < limit {
            return None;
        }
        if let Some(k) = pending {
            let waited = self
                .question
                .map_or(silence - limit, |sent| now.saturating_duration_since(sent));
            return (waited >= patience * (1 << self.questions.saturating_sub(1)))
                .then_some(Recovery::Replace(k));
        }
        if let Some(sent) = self.question
            && self.opened.is_none()
            && now.saturating_duration_since(sent) < patience * (1 << self.questions.min(4))
        {
            return None;
        }
        if let Some(k) = rest {
            // Count even a request whose dial fails before it can be sent.
            self.question = Some(now);
            self.questions = (self.questions + 1).min(5);
            self.opened = None;
            return Some(Recovery::Ask(k));
        }
        // A skip can take back the question before its answer, or take the connection for itself.
        let over = self.question.is_none_or(|sent| {
            now.saturating_duration_since(sent) >= patience * (2 << self.questions.min(4))
        });
        if silence >= limit + patience && over {
            let k = owed.iter().position(next)?;
            // A new connection can ask the same without taking this request back.
            let spare = |o: &Owed| !o.next && o.bytes > 0 && o.age.min(o.heard) >= limit;
            let other = owed.iter().position(spare).filter(|_| self.held(&owed[k]));
            return Some(Recovery::Replace(other.unwrap_or(k)));
        }
        None
    }
    /// How many round trips `n` bytes take on connection `k` behind `queue` others, where the line
    /// has room for `full` in each. `turns`: the server sends its answers in turns.
    pub fn trips(
        &self,
        k: usize,
        queue: u64,
        mut n: u64,
        full: u64,
        turns: bool,
        now: Instant,
    ) -> f64 {
        // As long as the speed is rising, nobody knows how much it is.
        let full = if self.all.growing() { u64::MAX } else { full };
        let mut next = self.line[k].next(now, self.round, full);
        // Before it takes turns, it sends what the network has already taken from it: what is under
        // way, as much again, and a frame or two.
        n += if turns { queue.min(3 * next) } else { queue };
        let mut trips = 0.;
        while n > next && next < full {
            n -= next;
            next *= 2;
            trips += 1.;
        }
        trips + n as f64 / next.min(full) as f64
    }
    /// How much of a long part of the index to ask on connection `k`, which has `queue` bytes to
    /// bring while `flying` are under way in all. Three times what the next round trip brings keeps
    /// a connection busy. More would take the room of a part that is needed first.
    pub fn stretch(&self, k: usize, queue: u64, flying: u64, now: Instant) -> u64 {
        if self.many() {
            return self.piece(k).clamp(CELL, LARGE);
        }
        let growing = self.all.growing();
        if !growing && flying >= self.window() {
            return 0;
        }
        let full = if growing { u64::MAX } else { self.all.peak() };
        let room = (3 * self.line[k].next(now, self.round, full)).saturating_sub(queue);
        // On a slow line that is always little, but one without work can take some.
        if room < CELL / 2 && queue > 0 {
            return 0;
        }
        room.clamp(CELL, LARGE)
    }
    /// Bytes per second, if enough came to know it. Those of one connection if the server holds
    /// each one back. Where packets get lost, what several bring together counts.
    #[cfg(feature = "http3")]
    pub fn proven(&self) -> Option<f64> {
        (self.all.rounds.len() >= 10 && !self.all.growing())
            .then(|| self.alone.unwrap_or_else(|| self.rate()))
    }
    /// Bytes per second at best.
    pub fn rate(&self) -> f64 {
        (self.all.peak() as f64 / self.round.as_secs_f64()).max(100e3)
    }
    /// Bytes per round trip on connection `k` when several are in use.
    pub fn share(&self, k: usize, now: Instant) -> u64 {
        let mut share = self.line[k].mean().max(CELL / 4);
        // One that carried nothing lately gets the benefit of the doubt.
        if self.line[k].cold(now, self.round) {
            let all: u64 = self.line.iter().map(Pace::mean).sum();
            share = share.max(all / (2 * self.width as u64));
        }
        share
    }
    /// What connection `k` brought per round trip lately.
    fn recent(&self, k: usize) -> u64 {
        let p = &self.line[k];
        let last = p.rounds.back().copied().unwrap_or_default();
        p.mean().max(last).max(p.recent)
    }
    /// How much to ask of connection `k` at once: no more than it brings in a round trip or two, so
    /// that nothing waits long for a slow one.
    pub fn piece(&self, k: usize) -> u64 {
        (self.window() / (4 * self.width as u64)).min(2 * self.recent(k))
    }
    /// How much of what a round trip brings may be under way. An answer can take much longer than
    /// the shortest round trip, so anything less than twice as much holds a server back that could
    /// send more, or three times as much while it speeds up. On a full line this makes a queue. A
    /// skip has to wait for that, so there is none while enough is in hand.
    fn margin(&self, line: &Pace) -> f64 {
        if line.rising() {
            3.
        } else if self.calm && self.all.steady() {
            1.2
        } else {
            2.
        }
    }
    /// How much may be under way in all.
    pub fn window(&self) -> u64 {
        let mut least = 2 * CELL * self.width as u64;
        // A new connection brings twice as much with each round trip, and a request takes one to
        // get there. Asking only for what has come before would hold it back.
        if self.all.growing() && self.all.total < self.beginning {
            least = least.max(self.beginning);
        }
        let mut peak = self.all.peak();
        if self.doubt == Doubt::Asked {
            peak = peak.max(self.trend.best());
        }
        let n = peak as f64 * (self.margin(&self.all) + 0.005 / self.round.as_secs_f64());
        (n as u64).clamp(least, 16 << 20)
    }
    /// How much connection `k` may have under way when several are in use.
    pub fn room(&self, k: usize) -> u64 {
        let recent = self.recent(k) as f64;
        ((recent * (self.margin(&self.line[k]) + 0.005 / self.round.as_secs_f64())) as u64)
            .max(CELL / 2)
    }
    /// If connection `k` needs long for the `owed` bytes and another one is at least as fast, how
    /// many of them it should keep. The others bring the rest sooner. A new one has yet to show what
    /// it can do.
    pub fn enough(&self, k: usize, owed: u64, now: Instant) -> Option<u64> {
        let line = &self.line[k];
        if !self.many() || self.calm || line.growing() || line.cold(now, self.round) {
            return None;
        }
        let round = self.recent(k).max(CELL / 4);
        let another =
            |j: usize| j != k && !self.line[j].cold(now, self.round) && self.recent(j) >= round;
        (owed > 8 * round && (0..LINKS).any(another)).then_some(3 * round)
    }
    /// A connection that owes more than it brings in eight round trips, or brings nothing at all,
    /// while one that is three times as fast has room. It slowed down after it was asked, and
    /// everything behind its pieces waits. With one connection in use, only one that never brought
    /// anything counts: a server can take a connection and leave it at that.
    pub fn stuck(&self, owed: [Owed; LINKS], now: Instant) -> Option<usize> {
        if self.calm {
            return None;
        }
        let rounds = (0.3 / self.round.as_secs_f64()).max(8.);
        // A new connection has no speed yet and would be replaced again and again. The same goes
        // for a place in the file that takes the server longer than others.
        (0..LINKS).find(|&k| {
            let o = &owed[k];
            let patience = self.grace(o.begun) * 2u32.pow(o.tries.min(6));
            if !(o.next || o.doubt == Second::Came)
                || o.bytes == 0
                || o.age < patience
                || self.held(o)
            {
                return false;
            }
            let silent = o.heard >= patience;
            if !self.many() {
                // The others rest, so they say nothing either.
                return silent && o.fresh && owed.iter().any(|o| o.ready);
            }
            let soon = (rounds * self.recent(k) as f64) as u64;
            (silent || o.bytes > soon.max(4 * CELL))
                && owed.iter().enumerate().any(|(j, o)| {
                    j != k
                        && o.ready
                        && o.heard < self.grace(false)
                        && o.bytes < self.room(j)
                        && (silent || self.share(j, now) > 3 * self.recent(k))
                })
        })
    }
    /// A read has to wait for something that was not asked yet.
    pub fn urgent(&mut self, now: Instant) {
        self.stock(0, u64::MAX, now);
        match self.trial {
            // No time for trying fewer.
            Some(t) if t.before > self.width => self.decide(t.safe, now),
            // Enough came before there was a result, or it shows no gain. So the few may be as good,
            // and they are warm.
            Some(t) if t.before < self.width && (t.eased || self.trend.count >= 2) => {
                let known = self.trend.count >= 2;
                let speed = if known {
                    self.trend.mean()
                } else {
                    self.trend.last[1]
                };
                if self.trend.count > 0 && speed * 10 > t.speed * 12 {
                    self.keep(now);
                } else {
                    self.turn(t.before);
                    self.more = now + self.pause;
                    if known {
                        self.pause = (2 * self.pause).min(KNOWN);
                    }
                }
            }
            _ => {}
        }
    }
    pub fn skipped(&mut self, now: Instant) {
        self.settled = now + 3 * self.round;
        self.trend.pause();
        self.dry = Some(now);
        self.stock.restart(now);
        self.probe = Probe::None;
    }
    /// The reader has used more than what came in for some time.
    pub fn sinks(&self) -> bool {
        self.stock.sinks
    }
    /// `held` bytes are in hand for a reader that wants `ahead`.
    pub fn stock(&mut self, held: u64, ahead: u64, now: Instant) {
        self.stock.hold(held);
        self.calm = held >= (4 << 20).min(ahead / 2);
        self.plenty = self.calm && held >= ((3. * self.rate()) as u64).min(ahead / 2);
        if held >= (1 << 20).min(ahead / 4) {
            self.dry = None;
        } else {
            self.dry.get_or_insert(now);
        }
        if let Some(t) = &mut self.trial {
            t.eased |= self.calm;
        }
    }
    /// An answer began after `took`. `silence` is the last pause on its connection before that,
    /// `carried` what came on all of them meanwhile.
    pub fn answer(&mut self, now: Instant, took: Duration, silence: Duration, carried: u64) {
        // The connections share the line, so it must not have carried much either, compared with
        // what it brings lately. Its best speed ever would make a queue on a line that got slower
        // look like a pause.
        let best = self.all.peak() as f64;
        let could = best * took.as_secs_f64() / self.round.as_secs_f64();
        // Answers can come in two or three groups per round trip, so the pauses are shorter then.
        let pause = silence >= took / 2 || silence > 2 * self.round;
        let little = (could / 2.).max(CELL as f64);
        let quiet = pause && (best == 0. || (carried as f64) < little);
        if !self.known {
            if quiet || took < self.round {
                self.first(took, now);
            }
            return;
        }
        if 2 * took <= 3 * self.round {
            self.late.0 = 0;
            self.denied = false;
            self.delayed.clear();
        } else {
            self.delayed.push_back(took);
            if self.delayed.len() > 6 {
                self.delayed.pop_front();
            }
            if quiet {
                if self.late.0 == 0 {
                    self.late.1 = now.checked_sub(took).unwrap_or(now);
                    self.suspect = !self.denied;
                }
                self.late.0 += 1;
            }
        }
        if !quiet && took >= self.round {
            return;
        }
        self.quiet.push_back(took.max(SHORTEST));
        if self.quiet.len() > 6 {
            self.quiet.pop_front();
        }
        // The line has changed when nothing is as fast as before for two round trips. With lost
        // packets some answers are late as well, but not all. On HTTP/2 they are late together,
        // so an idle connection is asked first. If only the server takes longer now, that shows
        // later.
        let asked = self.pings && self.rests;
        let (many, rounds) = if asked { (8, 6) } else { (3, 2) };
        if self.late.0 >= many && now.saturating_duration_since(self.late.1) >= rounds * took {
            // The first of them may have been on its way while the line changed.
            self.quiet.drain(..self.quiet.len().saturating_sub(2));
            self.late.0 = 0;
        }
        let round = self.quiet.iter().min().copied().unwrap_or(self.round);
        // Crowded or interrupted late answers can evict the last quick sample.
        if 2 * round > 3 * self.round && self.late.0 != 0 {
            return;
        }
        self.adjust(round, now);
    }
    /// The shortest of the last three answers if the last six were all late.
    pub fn delay(&self) -> Option<Duration> {
        let last = self.delayed.iter().skip(3).min().copied();
        last.filter(|_| self.delayed.len() == 6)
    }
    /// The round trip is `round` now, whatever the last answers say.
    pub fn assume(&mut self, round: Duration, now: Instant) {
        self.quiet = [round].into();
        self.late.0 = 0;
        self.delayed.clear();
        self.adjust(round, now);
    }
    /// The first answers show how much longer than a connect a request takes. A lost packet costs
    /// at least 200 ms, so one that took that much longer needs another one that confirms it.
    fn first(&mut self, took: Duration, now: Instant) {
        self.quiet.push_back(took.max(SHORTEST));
        if took < self.connect + Duration::from_millis(200) || self.quiet.len() > 1 {
            self.known = true;
            let round = self.quiet.iter().min().copied().unwrap_or(self.round);
            self.adjust(round, now);
            self.think = self.round.saturating_sub(self.connect);
        }
    }
    /// The answer to the request that only warms a connection, sent one round trip after the first
    /// one. If the first one was slow and this one quicker by about that much, both waited for the
    /// same thing, such as the file being opened. The server may never need that time again, but as
    /// soon as a slow line is full no answer is quick any more. So one more is asked for at once.
    pub fn warmed(&mut self, took: Duration) {
        let first = self.quiet.front().copied().unwrap_or_default();
        self.again = self.sluggish() && took + self.connect / 2 < first;
    }
    /// The same for HTTP/2, where no such request goes out: ask once more after a slow first answer.
    pub fn suspect(&mut self) {
        self.again = self.sluggish();
    }
    /// The server's own time matters next to the round trip.
    fn sluggish(&self) -> bool {
        self.think > SHORTEST && 4 * self.think > self.connect
    }
    pub fn recheck(&mut self) -> bool {
        std::mem::take(&mut self.again)
    }
    /// The round trip is a different one from now on.
    fn adjust(&mut self, round: Duration, now: Instant) {
        if 2 * round > 3 * self.round {
            // Too little was asked until now, so what came says nothing about the connections.
            if let Some(t) = self.trial {
                self.turn(t.safe);
            }
            self.trend.count = 0;
            self.trend.pause();
            self.probe = Probe::None;
            self.settled = now + 3 * round;
            self.dry = self.dry.map(|_| now);
        }
        // The speed stays the same, so a longer round trip carries more.
        let scale = round.as_secs_f64() / self.round.as_secs_f64();
        let scale = |n: &mut u64| *n = (*n as f64 * scale) as u64;
        self.round = round;
        self.think = self.think.min(round.saturating_sub(self.connect));
        for p in self.line.iter_mut().chain([&mut self.all]) {
            p.rounds.iter_mut().for_each(scale);
            p.sum_up();
        }
        let t = &mut self.trend;
        let old = t.last.iter_mut().chain(&mut t.best);
        old.chain(&mut t.full).for_each(scale);
        scale(&mut t.sum);
        if let Some(t) = &mut self.trial {
            scale(&mut t.speed);
        }
    }
    /// True if a ping should tell why much less arrives than before. Either the line is slower, or
    /// the way is longer and too little is under way.
    pub fn ask(&mut self, now: Instant) -> bool {
        let suspect = std::mem::take(&mut self.suspect);
        if self.rests && (self.probe(now) || suspect) {
            self.doubt = Doubt::Asked;
            return true;
        }
        if 4 * self.all.last(5) >= 3 * self.trend.best() {
            self.doubt = Doubt::None;
        } else if self.doubt == Doubt::None {
            self.doubt = Doubt::Asked;
            return true;
        }
        false
    }
    /// The ping came back after `took`. `silence` is the longest pause in the film's data since the
    /// last before it was sent. True if another one should follow.
    pub fn echo(&mut self, now: Instant, took: Duration, silence: Duration) -> bool {
        let took = took.max(SHORTEST);
        let before = self.was.take();
        // It does not wait for the server's own time.
        let way = self.round.saturating_sub(self.think).max(SHORTEST);
        // Data that keeps coming means a queue: the line is slower, not longer. If both ways got
        // longer, what a server sends all the time stops for half of the difference. Anything less
        // than twice as long is covered by the margin of the window.
        if took > 2 * way && silence >= way.max((took - way) / 3) {
            // Perhaps a packet got lost, so the next ping has to say the same.
            self.was = before.or(Some(self.round));
            self.assume(took + self.think, now);
            self.doubt = Doubt::Asked;
            return true;
        }
        if let Some(before) = before
            && 3 * took < 2 * way
        {
            self.quiet = [before].into();
            self.adjust(before, now);
        }
        self.doubt = Doubt::Slower;
        (self.denied, self.late.0) = (self.rests, 0);
        self.probed(took, self.round - self.think, now);
        false
    }
    /// True if a small request should go out on a connection that rests, see `probed`.
    pub fn probe(&mut self, now: Instant) -> bool {
        let wanted = self.probe == Probe::Wanted;
        if wanted {
            self.probe = Probe::Sent(now);
        }
        wanted
    }
    /// It took so long, and usually takes so long when nothing is under way. On a full line it
    /// waits in the same queue as the film, and more connections would only make that longer.
    pub fn probed(&mut self, took: Duration, usual: Duration, now: Instant) {
        if std::mem::replace(&mut self.probe, Probe::None) == Probe::None || self.many() {
            return;
        }
        // The queue may be short: the film leaves gaps between its answers, or the server's own window
        // has yet to grow. A few milliseconds can also be a busy computer.
        if took > usual + (usual / 4).max(SHORTEST).min(usual / 2) {
            self.trend.full = Some(self.trend.mean());
            self.more = now + self.pause;
            self.pause = (2 * self.pause).min(KNOWN / 4);
        } else {
            self.attempt(BASE, 1, now);
        }
    }
    /// The ping never came back.
    pub fn unanswered(&mut self) {
        self.was = None;
        self.doubt = Doubt::Slower;
    }
    /// `streaming`: which connections are in the middle of an answer.
    pub fn tick(&mut self, now: Instant, streaming: [bool; LINKS]) {
        for (p, on) in self.line.iter_mut().zip(streaming) {
            p.tick(now, self.round, on && !self.idle);
        }
        let full = streaming.contains(&true) && !self.idle;
        let Some(received) = self.all.tick(now, self.round, full) else {
            return;
        };
        self.idle = false;
        let silent = std::mem::take(&mut self.pauses);
        if let Some(n) = received
            && now >= self.settled
        {
            if self.trend.add(n, silent, self.round) {
                self.stock.look(now);
            }
            self.judge(now);
        }
    }
    fn turn(&mut self, width: usize) {
        self.width = width;
        self.probe = Probe::None;
        self.trial = None;
        self.trend.count = 0;
        self.trend.pause();
    }
    /// Use `width` connections and compare with the speed so far.
    fn attempt(&mut self, width: usize, safe: usize, now: Instant) {
        let (before, mut speed) = (self.width, self.trend.mean());
        if before == 1 {
            // After lost packets it brings much less for a second or more, and compared with that
            // any number looks better. The line may have changed too, so this counts only once.
            speed = speed.max(self.trend.full.take().unwrap_or_default());
            if !std::mem::replace(&mut self.tried, true) && self.trend.even() {
                self.alone = Some(self.trend.mean() as f64 / self.round.as_secs_f64());
            }
        }
        self.turn(width);
        self.trial = Some(Trial {
            before,
            speed,
            safe,
            eased: false,
        });
        self.settled = now + 3 * self.round;
    }
    /// The end of a trial with fewer connections.
    fn decide(&mut self, width: usize, now: Instant) {
        let known = self.trial.is_some_and(|t| t.safe == t.before);
        if width == self.width || !known {
            (self.more, self.fewer) = (self.more, now + self.pause);
            // More connections cannot help on a full line, and a trial costs some round trips.
            let (least, most) = if self.trend.level() {
                (40 * self.round, KNOWN)
            } else {
                (PAUSE, KNOWN / 4)
            };
            if width == self.width {
                self.more = now + self.pause.max(least);
            }
            self.pause = (2 * self.pause).min(most);
        } else {
            self.fewer = now + KNOWN;
        }
        self.turn(width);
    }
    /// The connections that were added are worth it.
    fn keep(&mut self, now: Instant) {
        self.turn(self.width);
        (self.more, self.fewer) = (now, now + KNOWN);
        self.pause = PAUSE;
    }
    /// How long hardly anything may be in hand before more connections are tried.
    fn patience(&self) -> Duration {
        // A full line is steady, and more connections would only compete with each other. A server
        // that limits each connection looks the same, so the first trial does not wait as long.
        let level = self.trend.level();
        let wait = if self.rests && !self.many() {
            // One that rests is asked first, which costs next to nothing.
            DRY
        } else if level && self.pause > PAUSE {
            5 * DRY
        } else if level || self.all.steady() {
            2 * DRY
        } else {
            DRY
        };
        // After a skip it takes some round trips until much can come.
        let rounds = if self.saturated() { 20 } else { 8 };
        wait.max(rounds * self.round)
    }
    /// The way to a slow server is full. The question on a connection that rests can miss that,
    /// because the queue is behind the CDN.
    fn saturated(&self) -> bool {
        self.slow && !self.many() && self.trend.flows()
    }
    /// More connections may help.
    fn expand(&mut self, now: Instant) {
        if self.many() {
            self.attempt(LINKS, self.width, now);
            return;
        }
        let long = (8 * self.round).max(DRY);
        match self.probe {
            Probe::None if self.rests => self.probe = Probe::Wanted,
            Probe::Wanted if self.rests => {}
            Probe::Sent(t) if now < t + long => {}
            // On HTTP/1.1 that many are open anyway.
            _ => self.attempt(BASE, 1, now),
        }
    }
    fn judge(&mut self, now: Instant) {
        let t = &self.trend;
        let mean = t.mean();
        match self.trial {
            Some(Trial { before, speed, .. }) if before < self.width => {
                let clear = t.count >= 2 && mean * 10 > speed * 15;
                if clear || (t.count >= 4 && mean * 10 > speed * 12) {
                    self.keep(now);
                    if self.width < LINKS && self.dry.is_some() && !self.stock.grew {
                        self.attempt(LINKS, self.width, now);
                    }
                } else if (t.count >= 4 && self.plenty)
                    || (t.count >= 2 && !self.calm && mean * 10 < speed * 8)
                {
                    // Perhaps the few were just lucky before, so look at them again. But the one
                    // that is left had only a part of the line and is slow at first.
                    self.attempt(before, before, now);
                }
            }
            Some(Trial {
                before,
                speed,
                safe,
                ..
            }) => {
                // A connection that had only a part of the line needs seconds to take all of it.
                let over = if safe == before {
                    !self.calm
                } else {
                    t.count >= 2
                };
                if t.count >= 2 && mean * 13 > speed * 10 {
                    self.decide(self.width, now);
                } else if over {
                    self.decide(before, now);
                }
            }
            None if t.count >= 2 => {
                let poor = self.width == 1
                    && !self.saturated()
                    && t.last.iter().all(|n| n * 100 < t.best() * 65);
                // While it grows, those in use bring more than is read.
                let dry = self.dry.is_some_and(|t| now > t + self.patience()) && !self.stock.grew;
                // While the speed still grows, a comparison would only show that.
                let more = (poor || dry || self.stock.ending(now)) && !t.rising();
                if self.doubt == Doubt::Asked {
                    // More connections do not help if the line got longer.
                } else if more && self.width < LINKS && now >= self.more {
                    self.expand(now);
                } else if self.width > 1 && self.plenty && now >= self.fewer {
                    self.attempt(if self.width > BASE { BASE } else { 1 }, self.width, now);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "speed_tests.rs"]
mod tests;
