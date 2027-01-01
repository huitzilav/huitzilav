// SPDX-License-Identifier: MPL-2.0
use super::*;

const HOST: &str = "a.test";
const RTT: Duration = Duration::from_millis(40);
const ROUND: u64 = 64 << 10;

/// A server that is known to speak HTTP/3, its connections over TCP and over QUIC, and the time that has passed.
struct Line {
    known: Arc<Alternatives>,
    received: [Arc<AtomicU64>; 2],
    /// When the one over QUIC was made.
    made: Instant,
    clock: Instant,
}

impl Line {
    fn new() -> Self {
        let clock = Instant::now();
        let line = Self {
            known: Arc::new(Alternatives::default()),
            received: Default::default(),
            made: clock,
            clock,
        };
        // `persist` keeps the offer when the network changes.
        let offer = std::iter::once(&br#"h3=":443"; persist=1"#[..]);
        line.known.learn(HOST, 443, offer, 0, SystemTime::now());
        line.known.connected(HOST, 443, 443, RTT, line.clock);
        line
    }
    fn allows(&self, later: bool, now: SystemTime) -> bool {
        let offer = self.known.for_part(HOST, 443, later, now, self.clock);
        offer.is_some()
    }
    /// Every part may use HTTP/3.
    fn used(&self) -> bool {
        self.allows(false, SystemTime::now())
    }
    /// One that playback gets to later may.
    fn tries(&self) -> bool {
        self.allows(true, SystemTime::now())
    }
    /// How long HTTP/3 rests, in seconds.
    fn rests(&self) -> Option<u64> {
        let until = self.known.entries()[0].rests?;
        let left = until.duration_since(SystemTime::now()).ok()?;
        Some(left.as_secs_f64().ceil() as u64)
    }
    /// That time is over.
    fn wakes_up(&mut self) {
        self.known.entries()[0].rests = None;
        self.clock += RTT;
        self.made = self.clock;
    }
    fn asks(&self, quic: bool) -> Witness {
        let received = self.received[usize::from(quic)].clone();
        let connection = (received, quic.then_some(self.made));
        Witness::new(&self.known, (HOST, 443), connection, RTT, self.clock)
    }
    fn begin(&self, quic: bool) -> Witness {
        let mut w = self.asks(quic);
        w.runs(true, self.clock);
        w
    }
    /// So many round trips, with so many times 64 KiB in each over TCP and over QUIC. Returns what the last
    /// answer was told.
    fn pass(&mut self, rounds: u32, n: [u64; 2], answers: &mut [&mut Witness]) -> Option<u64> {
        let mut told = None;
        for _ in 0..rounds * 4 {
            self.clock += RTT / 4;
            for (received, n) in self.received.iter().zip(n) {
                received.fetch_add(n * ROUND / 4, Relaxed);
            }
            for w in &mut *answers {
                told = w.arrived(self.clock);
            }
        }
        told
    }
    /// One answer alone.
    fn answer(&mut self, quic: bool, rounds: u32, n: u64) -> Option<u64> {
        let mut w = self.begin(quic);
        let told = self.pass(rounds, if quic { [0, n] } else { [n, 0] }, &mut [&mut w]);
        w.runs(false, self.clock);
        told
    }
}

#[test]
fn tcp_goes_first_where_nothing_is_known() {
    let mut line = Line::new();
    line.answer(false, 3, 4);
    assert!(!line.tries(), "768 KiB");
    line.answer(false, 3, 4);
    assert!(line.tries());
    // A skip doesn't wait for something that may be slow.
    assert!(!line.used());
    line.answer(false, 12, 8);
    assert!(!line.used());
    // An answer that takes less time than a measurement can also show it.
    line.answer(true, 6, 3);
    assert!(!line.used());
    line.answer(true, 6, 7);
    assert!(line.used());
    // Then it is known after a restart.
    let again = Alternatives::default();
    again.restore(line.known.export(SystemTime::now()), SystemTime::now());
    line.known = Arc::new(again);
    assert!(line.used());
}

/// What the app has stored about files says less about lists.
#[test]
fn files_say_little_about_lists() {
    let mut line = Line::new();
    let now = SystemTime::now();
    line.known.reached(HOST, 443, false, 12e6, now);
    assert!(!line.used());
    line.answer(false, 12, 8);
    line.answer(true, 21, 1);
    assert_eq!(line.rests(), Some(60));
    line.known.reached(HOST, 443, true, 12e6, now);
    line.wakes_up();
    assert!(!line.used());
    // The version before stored it like this after a rest.
    let mut stored = line.known.export(now);
    (stored[0].slower_films, stored[0].rests_until) = (0, Some(now + RTT));
    let again = Alternatives::default();
    again.restore(stored, now);
    line.known = Arc::new(again);
    assert!(!line.allows(false, now + RTT * 2));
}

#[test]
fn clearly_slower_answers_move() {
    let mut line = Line::new();
    line.answer(false, 12, 8);
    // An answer that is over says nothing about the round trips that it didn't fill.
    assert_eq!(line.answer(true, 19, 3), None);
    assert!(line.tries(), "one measurement");
    let mut three = [line.begin(true), line.begin(true), line.begin(true)];
    let [a, b, c] = &mut three;
    assert_eq!(
        line.pass(10, [0, 3], &mut [&mut *a, &mut *b, &mut *c]),
        None
    );
    assert!(line.tries());
    // What comes in 16 round trips isn't worth it.
    let told = line.pass(1, [0, 3], &mut [&mut *a, &mut *b, &mut *c]);
    assert_eq!(told, Some(1 << 20));
    assert!(!line.tries());
    assert_eq!(line.rests(), Some(60));
    // Who stays there doesn't make it worse.
    line.pass(40, [0, 3], &mut [&mut *a, &mut *b, &mut *c]);
    assert_eq!(line.rests(), Some(60));
    drop(three);
    // TCP carries everything meanwhile, and goes first when that is over.
    line.answer(false, 30, 8);
    assert!(!line.tries());
    line.wakes_up();
    assert!(!line.tries());
    line.answer(false, 12, 8);
    assert!(line.tries());
    assert_eq!(line.answer(true, 21, 3), Some(3 << 20));
    assert_eq!(line.rests(), Some(86400));
}

/// The answers of the first try are still coming then.
#[test]
fn a_second_try_takes_a_new_connection() {
    let mut line = Line::new();
    line.answer(false, 12, 8);
    let mut old = line.begin(true);
    line.pass(21, [0, 3], &mut [&mut old]);
    let made = line.made;
    assert!(line.known.outdated(HOST, 443, made));
    line.wakes_up();
    line.answer(false, 12, 8);
    assert!(line.tries());
    assert!(line.known.outdated(HOST, 443, made));
    assert!(!line.known.outdated(HOST, 443, line.made));
    let mut new = line.begin(true);
    assert_eq!(line.pass(21, [0, 7], &mut [&mut old, &mut new]), None);
    assert!(line.pass(1, [0, 7], &mut [&mut new, &mut old]).is_some());
    assert!(!line.used(), "they share the line");
    old.runs(false, line.clock);
    assert_eq!(line.pass(21, [0, 7], &mut [&mut new]), None);
    assert!(line.used());
}

/// A connection that began on a full line.
#[test]
fn getting_faster_is_not_slow() {
    let mut line = Line::new();
    line.answer(false, 12, 16);
    let mut w = line.begin(true);
    for n in [4, 5, 6, 7, 8] {
        assert_eq!(line.pass(10, [0, n], &mut [&mut w]), None);
    }
    assert!(line.tries());
    assert!(line.pass(11, [0, 8], &mut [&mut w]).is_some());
    assert!(!line.tries());
}

/// Lost packets make some measurements slow.
#[test]
fn after_a_good_one_it_takes_more() {
    let mut line = Line::new();
    line.answer(false, 12, 8);
    line.answer(true, 12, 8);
    let mut w = line.begin(true);
    for n in [1, 8, 1] {
        assert_eq!(line.pass(79, [0, n], &mut [&mut w]), None, "{n}");
        assert!(line.used());
    }
    assert!(line.pass(4, [0, 1], &mut [&mut w]).is_some());
    assert!(!line.tries());
}

#[test]
fn what_is_not_slower() {
    // Nearly as fast, and a gap behind a lost packet.
    let mut line = Line::new();
    line.answer(false, 12, 9);
    for _ in 0..3 {
        assert_eq!(line.answer(true, 20, 6), None);
        let mut w = line.begin(true);
        for n in [9, 0, 9, 0] {
            line.pass(5, [0, n], &mut [&mut w]);
        }
    }
    assert!(line.used());
    // Several answers share the line, also one that has no room here, and one over TCP that was given up.
    let mut one = line.begin(true);
    for shares in [[0, 7], [7, 2], [1, 6]] {
        line.pass(40, shares, &mut [&mut one]);
        assert!(line.used(), "{shares:?}");
    }
    // The player has enough.
    for _ in 0..12 {
        line.pass(8, [0, 2], &mut [&mut one]);
        one.runs(false, line.clock);
        line.pass(30, [0, 2], &mut []);
        one.runs(true, line.clock);
    }
    assert!(line.used());
}

/// Its server needs a while between the head and the body, and HTTP/3 has a little left from before.
#[test]
fn a_late_body_over_tcp_says_nothing() {
    let mut line = Line::new();
    line.answer(false, 12, 8);
    for _ in 0..4 {
        let mut w = line.begin(false);
        line.pass(1, [0, 1], &mut [&mut w]);
        line.pass(11, [0, 0], &mut [&mut w]);
        line.pass(12, [8, 0], &mut [&mut w]);
    }
    assert!(line.tries());
    assert_eq!(line.rests(), None);
}

/// TCP never had the time to show what it can do.
#[test]
fn short_answers_over_tcp() {
    let mut line = Line::new();
    for _ in 0..4 {
        line.answer(false, 3, 2);
    }
    // As fast as that says nothing, and much slower is too slow.
    line.answer(true, 12, 2);
    assert!(line.tries() && !line.used());
    line.answer(true, 21, 1);
    assert_eq!(line.rests(), Some(60));
}

/// How fast TCP was earlier doesn't matter.
#[test]
fn a_line_that_became_slower() {
    let mut line = Line::new();
    line.answer(false, 12, 20);
    line.answer(true, 21, 3);
    assert_eq!(line.rests(), Some(60));
    for _ in 0..20 {
        line.clock += FRESH / 2;
        line.answer(false, 12, 6);
    }
    line.wakes_up();
    line.answer(false, 12, 6);
    line.answer(true, 21, 6);
    assert!(line.used());
    // And with answers that are too short for a measurement.
    let mut line = Line::new();
    for n in [8, 4, 4] {
        line.answer(false, 9, n);
    }
    line.answer(true, 21, 4);
    assert!(line.tries());
    assert_eq!(line.rests(), None);
}

/// An answer couldn't move, and the player had enough for a while.
#[test]
fn an_old_connection_says_nothing_new() {
    let mut line = Line::new();
    line.answer(false, 12, 8);
    let mut old = line.begin(true);
    line.pass(21, [0, 1], &mut [&mut old]);
    assert_eq!(line.rests(), Some(60));
    old.runs(false, line.clock);
    line.wakes_up();
    line.answer(false, 12, 8);
    old.runs(true, line.clock);
    line.pass(40, [0, 1], &mut [&mut old]);
    assert_eq!(line.rests(), None);
    assert!(line.tries());
    assert!(!line.known.outdated(HOST, 443, line.made));
    // Also when both bring something.
    let mut new = line.begin(true);
    line.pass(40, [0, 2], &mut [&mut old, &mut new]);
    assert_eq!(line.rests(), None);
    drop(old);
    line.pass(40, [0, 1], &mut [&mut new]);
    assert_eq!(line.rests(), Some(86400));
}

/// It is all here before anybody looks at its head.
#[test]
fn what_came_before_the_head_counts() {
    let mut line = Line::new();
    for quic in [false, true] {
        let mut w = line.asks(quic);
        line.clock += RTT * 2;
        line.received[usize::from(quic)].fetch_add(FIRST, Relaxed);
        w.runs(true, line.clock);
        w.runs(false, line.clock);
        assert!(line.tries(), "{quic}");
    }
    let least = line.known.entries()[0].parts.least.unwrap().0;
    assert_eq!(least, FIRST as f64 / (RTT * 2).as_secs_f64());
}

/// The line itself may have become slower.
#[test]
fn tcp_shows_again_what_it_can_do() {
    for (tcp, good) in [(3, true), (8, false)] {
        let mut line = Line::new();
        line.answer(false, 12, 8);
        line.answer(true, 12, 8);
        assert!(line.used());
        line.clock += FRESH;
        assert!(line.answer(true, 81, 2).is_some());
        assert!(!line.tries());
        assert_eq!(line.rests(), None);
        line.answer(false, 12, tcp);
        assert!(line.tries() && !line.used());
        line.made = line.clock;
        line.answer(true, 21, 2);
        assert_eq!((line.used(), line.tries()), (good, good));
        assert_eq!(line.rests(), (!good).then_some(60));
    }
}

#[test]
fn another_network_begins_again() {
    let mut line = Line::new();
    line.answer(false, 12, 8);
    line.answer(true, 12, 8);
    let mut w = line.begin(true);
    line.known.network_changed();
    line.pass(30, [0, 1], &mut [&mut w]);
    drop(w);
    line.known.connected(HOST, 443, 443, RTT, line.clock);
    assert!(!line.tries());
    assert_eq!(line.answer(true, 30, 1), None);
    line.answer(false, 12, 2);
    assert!(line.tries());
}

/// HTTP-D120
#[test]
fn a_server_that_answers_in_turn() {
    let mut line = Line::new();
    line.answer(false, 12, 8);
    line.answer(true, 12, 8);
    assert!(line.used());
    let mut old = line.begin(true);
    line.known.answers_in_turn(HOST, 443, line.clock);
    assert!(!line.tries());
    assert!(line.known.outdated(HOST, 443, line.made));
    // What is under way has no reason to move.
    assert_eq!(line.pass(30, [0, 8], &mut [&mut old]), Some(u64::MAX));
    drop(old);
    line.answer(false, 12, 8);
    assert!(!line.tries());
    // It's tried again after a minute, and then after a day.
    for rest in [PAUSE, DAY, DAY] {
        line.clock += rest - Duration::from_secs(10);
        assert!(!line.tries(), "{rest:?}");
        line.clock += Duration::from_secs(10);
        assert!(line.tries() && !line.used(), "{rest:?}");
        line.made = line.clock;
        line.answer(true, 12, 8);
        assert!(line.used(), "{rest:?}");
        line.known.answers_in_turn(HOST, 443, line.clock);
        line.clock += RTT;
        // That is the same time.
        line.known.answers_in_turn(HOST, 443, line.clock);
        line.answer(false, 12, 8);
    }
    // Films go on over HTTP/3.
    let now = SystemTime::now();
    assert!(line.known.find(HOST, 443, now, line.clock).is_some());
    // After a restart TCP goes first, and then it is found out again. The same on another network.
    let again = Alternatives::default();
    again.restore(line.known.export(now), now);
    let before = std::mem::replace(&mut line.known, Arc::new(again));
    assert!(!line.used());
    line.answer(false, 12, 8);
    assert!(line.tries());
    line.known = before;
    line.known.network_changed();
    line.known.connected(HOST, 443, 443, RTT, line.clock);
    line.answer(false, 12, 8);
    assert!(line.tries());
}

impl Line {
    /// HTTP/3 was good, and then the later one of two answers has no room any more.
    fn with_a_full_one() -> (Self, [Witness; 2]) {
        let mut line = Self::new();
        line.answer(false, 12, 8);
        line.answer(true, 12, 8);
        let (needed, mut later) = (line.begin(true), line.begin(true));
        later.room(false, line.clock);
        (line, [needed, later])
    }
    /// So many round trips with four packets in each over QUIC.
    fn trickle(&mut self, rounds: u32, needed: &mut Witness) -> Option<u64> {
        let mut told = None;
        for _ in 0..rounds {
            self.clock += RTT;
            self.received[1].fetch_add(5_000, Relaxed);
            told = needed.arrived(self.clock);
        }
        told
    }
}

/// HTTP-D121
#[test]
fn an_answer_that_trickles_moves() {
    let (mut line, [mut needed, mut later]) = Line::with_a_full_one();
    assert_eq!(line.pass(20, [0, 8], &mut [&mut needed]), None);
    assert_eq!(line.trickle(8, &mut needed), None);
    assert!(line.used());
    // Then it's worth it for little.
    let little = |told: Option<u64>| assert!((70_000..90_000).contains(&told.unwrap()));
    little(line.trickle(2, &mut needed));
    assert!(!line.tries());
    assert_eq!(line.rests(), None);
    // The other one moves as soon as it goes on.
    later.room(true, line.clock);
    little(line.trickle(1, &mut later));
    // So do answers that stayed when it was found out that they come in turn.
    let (mut line, [mut needed, _later]) = Line::with_a_full_one();
    line.known.answers_in_turn(HOST, 443, line.clock);
    assert_eq!(line.trickle(8, &mut needed), Some(u64::MAX));
    little(line.trickle(2, &mut needed));
}

#[test]
fn what_is_no_trickle() {
    let stays = |case: &str, line: &Line| assert!(line.used(), "{case}");
    let (mut line, [mut needed, mut later]) = Line::with_a_full_one();
    for _ in 0..4 {
        line.trickle(7, &mut needed);
        line.pass(1, [0, 8], &mut [&mut needed]);
    }
    stays("It comes in bursts", &line);
    line.trickle(6, &mut needed);
    line.clock += RTT * 6;
    line.trickle(6, &mut needed);
    stays("The line was down", &line);
    let mut tcp = line.begin(false);
    for _ in 0..20 {
        line.pass(1, [1, 0], &mut [&mut tcp]);
        line.received[1].fetch_add(5_000, Relaxed);
        needed.arrived(line.clock);
    }
    drop(tcp);
    stays("Something else fills the line", &line);
    later.room(true, line.clock);
    line.trickle(15, &mut needed);
    stays("There is room for everything", &line);
    later.room(false, line.clock);
    line.trickle(6, &mut needed);
    drop(later);
    line.trickle(6, &mut needed);
    stays("Nobody wants the other one any more", &line);
    drop(needed);
    let (mut line, [mut needed, _later]) = Line::with_a_full_one();
    line.known.entries()[0].parts.speed = Some((1e6, line.clock));
    line.trickle(15, &mut needed);
    stays("The line is that slow", &line);
}
