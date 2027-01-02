// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::collections::VecDeque;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A line with so many ms of round trip that brings `rate` bytes in each ms. Everything comes in pieces of `burst` ms.
struct Line {
    flow: Flow,
    way: u64,
    now: Instant,
    received: u64,
    ping: Option<Instant>,
}
impl Line {
    fn new(way: u64) -> Self {
        let now = Instant::now();
        Self {
            flow: Flow::new(ms(way), now),
            way,
            now,
            received: 0,
            ping: None,
        }
    }
    fn brings(&mut self, rate: u64, time: u64, burst: u64, full: bool) {
        for _ in 0..time / burst {
            self.now += ms(burst);
            self.received += rate * burst;
            self.flow.arrived(self.now, self.received, full);
            let sent = *self.ping.get_or_insert(self.now);
            if self.now - sent >= ms(self.way) {
                self.flow.ping(sent, self.now - sent);
                self.ping = None;
            }
        }
    }
    fn window(&self) -> u64 {
        self.flow.window().into()
    }
}

/// 40 Mbit/s.
const SLOW: u64 = 5_000;
/// 100 Mbit/s.
const FAST: u64 = 12_500;

#[test]
fn begins_as_before() {
    let line = Line::new(20);
    assert_eq!(line.flow.window(), START);
}

#[test]
fn follows_the_speed_and_the_distance() {
    for (way, rate, expected) in [
        (26, SLOW, 2 * 41 * SLOW),
        (130, FAST, 2 * 145 * FAST),
        // A server on the desk.
        (1, SLOW, 256 << 10),
    ] {
        let mut line = Line::new(way);
        line.brings(rate, 1_900, 2, false);
        let near = expected * 99 / 100..expected * 101 / 100;
        assert!(near.contains(&line.window()), "{way}: {}", line.window());
    }
}

#[test]
fn has_room_for_more_while_the_speed_rises() {
    let mut line = Line::new(130);
    for n in 0..7 {
        let rate = 110 << n;
        line.brings(rate, 130, 1, false);
        // The next round trip may bring twice as much, and the server has only two thirds of the window for sure.
        assert!(
            line.window() * 2 / 3 >= 2 * rate * 130,
            "{n}: {}",
            line.window()
        );
    }
}

#[test]
fn a_slower_line_gets_less() {
    let mut line = Line::new(26);
    line.brings(FAST, 1_000, 2, false);
    let before = line.window();
    line.brings(FAST / 4, 2_000, 2, false);
    assert!(line.window() < before / 3, "{}", line.window());
    line.brings(FAST, 100, 2, false);
    assert!(line.window() >= before, "{}", line.window());
}

#[test]
fn a_reader_with_enough_says_nothing_about_the_line() {
    let mut line = Line::new(26);
    line.brings(FAST, 1_000, 2, false);
    let before = line.window();
    line.brings(FAST / 4, 2_000, 2, true);
    assert_eq!(line.window(), before);
}

#[test]
fn pauses_say_nothing_about_the_speed() {
    let mut line = Line::new(26);
    line.brings(FAST, 1_000, 2, false);
    let before = line.window();
    for _ in 0..20 {
        if let Some(sent) = line.ping.take() {
            line.flow.ping(sent, ms(26));
        }
        line.now += Duration::from_secs(3);
        line.brings(FAST, 40, 2, false);
    }
    assert_eq!(line.window(), before);
}

/// The last bytes of an answer come as a look begins.
#[test]
fn a_look_at_the_end_of_an_answer_says_nothing_about_the_speed() {
    let mut line = Line::new(26);
    line.brings(FAST, 1_900, 2, false);
    let first = line.now;
    // Nobody answers this one.
    line.ping = Some(first + ms(1_000_000));
    while line.flow.look.is_none() {
        line.brings(FAST, 2, 2, false);
    }
    // Somebody else is on the line.
    line.flow.ping(first, ms(200));
    line.flow.ping(line.now + ms(20), ms(200));
    assert!(line.flow.look.is_none() && line.flow.crowded);
    assert_eq!(line.window(), 3_000 * FAST);
}

/// A look finds the line slow. Others may have their part of it, or it has become slower. The next one knows.
#[test]
fn in_doubt_there_are_others() {
    let mut line = Line::new(26);
    line.brings(FAST, 1_900, 2, false);
    for (crowded, wait) in [(true, 10), (false, 10)] {
        line.ping = Some(line.now + ms(1_000_000));
        while line.flow.look.is_none() {
            line.brings(500, 2, 2, false);
        }
        for took in [600, 120] {
            let sent = line.now;
            line.brings(500, took, 2, false);
            line.flow.ping(sent, ms(took));
        }
        assert!(line.flow.look.is_none());
        assert_eq!(line.flow.crowded, crowded);
        assert_eq!(line.flow.next - line.now, Duration::from_secs(wait));
        assert!(line.window() <= 3_000 * 510, "{}", line.window());
    }
}

/// What the server may still send from before can take long. The same if nobody answers pings.
#[test]
fn a_look_has_an_end() {
    let mut line = Line::new(26);
    line.ping = Some(line.now + ms(1_000_000));
    line.brings(SLOW, 2_100, 2, false);
    assert!(line.flow.look.is_some());
    line.brings(SLOW / 4, 9_000, 2, false);
    let before = line.flow.speed;
    line.brings(SLOW / 4, 1_000, 2, false);
    assert!(line.flow.look.is_none());
    // The speed is what came meanwhile.
    assert!(line.flow.speed < before / 3.0, "{}", line.flow.speed);
}

/// Like Wi-Fi: nothing for a while, and then everything at once.
#[test]
fn bursts_keep_the_line_busy() {
    for (way, burst) in [(10, 15), (26, 25), (130, 40)] {
        let mut line = Line::new(way);
        line.brings(FAST, 1_900, burst, false);
        assert_ne!(line.flow.speed, 0.0);
        let least = (way + burst) * FAST;
        assert!(line.window() * 2 / 3 >= least, "{way}: {}", line.window());
    }
    // With longer pauses only the speed within a burst counts.
    let mut line = Line::new(10);
    for _ in 0..20 {
        line.now += ms(40);
        line.brings(5 * FAST, 12, 1, false);
    }
    assert!(line.window() * 2 / 3 >= 60 * FAST, "{}", line.window());
}

/// A server that sends as much as it may, over a line with a queue that others may use as well. Everything in ms.
struct Shared {
    flow: Flow,
    begin: Instant,
    now: u64,
    way: u64,
    /// Bytes that the line brings in one ms.
    rate: u64,
    /// So much is always in the queue, because others fill it up.
    others: u64,
    /// The server sends no more than that in one ms.
    most: u64,
    /// Bytes, and whether they are ours.
    queue: VecDeque<(u64, bool)>,
    pings: VecDeque<u64>,
    /// What is between the line and here, or has been allowed and not yet heard of: when it arrives, and how much.
    down: VecDeque<(u64, u64)>,
    up: VecDeque<(u64, u64)>,
    /// What the server may still send, and what it has or will have by what was allowed.
    credit: u64,
    open: u64,
    received: u64,
    /// The same in whole records, because only those can be read (TLS).
    shown: u64,
    ping: Option<u64>,
}
impl Shared {
    fn new(handshake: u64, way: u64, rate: u64) -> Self {
        let begin = Instant::now();
        Self {
            flow: Flow::new(ms(handshake), begin),
            begin,
            now: 0,
            way,
            rate,
            others: 0,
            most: 10 * rate,
            queue: VecDeque::new(),
            pings: VecDeque::new(),
            down: VecDeque::new(),
            up: VecDeque::new(),
            credit: START.into(),
            open: START.into(),
            received: 0,
            shown: 0,
            ping: None,
        }
    }
    /// Which part of the line was ours.
    fn run(&mut self, time: u64) -> f64 {
        let before = self.received;
        for _ in 0..time {
            self.step();
        }
        (self.received - before) as f64 / (time * self.rate) as f64
    }
    fn step(&mut self) {
        self.now += 1;
        let (now, half) = (self.now, self.way / 2);
        while self.up.front().is_some_and(|u| u.0 <= now) {
            let n = self.up.pop_front().unwrap().1;
            if n == 0 {
                self.queue.push_back((0, true));
            }
            self.credit += n;
        }
        let n = self.credit.min(self.most);
        self.credit -= n;
        if n > 0 {
            self.queue.push_back((n, true));
        }
        let waiting: u64 = self.queue.iter().map(|q| q.0).sum();
        if waiting < self.others {
            self.queue.push_back((self.others - waiting, false));
        }
        let mut left = self.rate;
        while let Some((n, ours)) = self.queue.front_mut() {
            let taken = left.min(*n);
            (*n, left) = (*n - taken, left - taken);
            if *ours && taken > 0 {
                self.down.push_back((now + half, taken));
            }
            if *n > 0 {
                break;
            }
            if *ours && taken == 0 {
                self.pings.push_back(now + half);
            }
            self.queue.pop_front();
        }
        while self.down.front().is_some_and(|d| d.0 <= now) {
            let n = self.down.pop_front().unwrap().1;
            self.received += n;
            self.open -= n;
        }
        let at = |t| self.begin + ms(t);
        if self.pings.front().is_some_and(|p| *p <= now) {
            self.pings.pop_front();
            let sent = self.ping.take().unwrap();
            self.flow.ping(at(sent), ms(now - sent));
            // It ends a record.
            self.shown = self.received;
        }
        self.shown += (self.received - self.shown) >> 14 << 14;
        self.flow.arrived(at(now), self.shown, false);
        if self.flow.asks() && self.ping.is_none() {
            self.ping = Some(now);
            self.flow.asked(at(now));
            self.up.push_back((now + half, 0));
        }
        // Like h2, which speaks up once half of it is free.
        let target = u64::from(self.flow.window().min(16 << 20));
        if target > self.open && target - self.open >= self.open / 2 {
            self.up.push_back((now + half, target - self.open));
            self.open = target;
        }
    }
    fn busy(&self) -> Option<bool> {
        self.flow.busy(self.begin + ms(self.now))
    }
    /// The server has nothing to send for a while, and then something is asked for again, together with a ping.
    fn pause(&mut self, time: u64) {
        let most = std::mem::replace(&mut self.most, 0);
        self.run(time);
        self.most = most;
        self.flow.ping(self.begin + ms(self.now), ms(self.way));
    }
    /// Something that is asked for now waits no longer than two round trips or the smallest window take.
    fn is_short(&self) -> bool {
        let queued = self.queue.iter().map(|q| q.0).sum::<u64>() / self.rate;
        queued <= (2 * self.way).max(u64::from(LEAST) / self.rate) + 60
    }
}

#[test]
fn a_line_of_our_own_stays_busy_with_a_short_queue() {
    for (way, rate) in [
        (10, SLOW),
        (26, SLOW),
        (40, FAST),
        (130, FAST),
        (130, 2_500),
        // 4 to 12 Mbit/s.
        (5, 1_500),
        (5, 1_000),
        (10, 1_000),
        (10, 1_250),
        (26, 750),
        (130, 500),
    ] {
        let mut line = Shared::new(way, way, rate);
        line.run(3_000);
        for _ in 0..10 {
            let share = line.run(5_000);
            assert!(share > 0.96, "{way} {rate}: {share}");
            assert!(line.is_short() && !line.flow.crowded, "{way} {rate}");
            assert_eq!(line.busy(), Some(true), "{way} {rate}");
        }
    }
}

/// On a line of 26 ms and 30 Mbit/s that was full all the time, pings took 45 to 79 ms.
#[test]
fn a_ping_in_between_says_nothing() {
    for (took, busy) in [
        (26, Some(false)),
        (36, Some(false)),
        (45, None),
        (79, Some(true)),
    ] {
        let now = Instant::now();
        let mut flow = Flow::new(ms(26), now);
        for n in 0..10 {
            flow.arrived(now + ms(10 * n), 1_000 * n, false);
        }
        flow.ping(now + ms(20), ms(took));
        assert_eq!(flow.busy(now + ms(100)), busy, "{took}");
    }
    // Nothing came meanwhile.
    let now = Instant::now();
    let mut flow = Flow::new(ms(26), now);
    flow.arrived(now, 1_000, false);
    flow.ping(now + ms(1), ms(26));
    assert_eq!(flow.busy(now + ms(27)), None);
}

/// On a slow line the answer to the first ping that says something takes longer than the next segment may wait for it.
#[test]
fn a_ping_on_a_quiet_line_says_nothing() {
    for way in [10, 26, 130] {
        for rate in [375, 625, 900, 1_250, SLOW] {
            let mut line = Shared::new(way, way, rate);
            for pause in [100, 5_000, 12_000] {
                line.pause(pause);
                line.run(900);
                for _ in 0..30 {
                    line.run(100);
                    assert_eq!(line.busy(), Some(true), "{way} {rate} {pause}");
                }
            }
        }
    }
}

/// It gives each answer only a part of what the line could bring.
#[test]
fn a_server_that_holds_back_leaves_the_line_free() {
    for (way, rate) in [(10, SLOW), (40, FAST), (130, FAST)] {
        let mut line = Shared::new(way, way, rate);
        line.most = rate * 4 / 5;
        line.run(1_000);
        for _ in 0..40 {
            line.run(500);
            assert_eq!(line.busy(), Some(false), "{way} {rate}");
        }
        line.most = 10 * rate;
        line.run(2_000);
        assert_eq!(line.busy(), Some(true), "{way} {rate}");
    }
}

/// Somebody else in the house loads something, and the queue in the router is full from then on.
#[test]
fn others_on_the_line_leave_us_our_share() {
    for (way, rate, others) in [
        (26, SLOW, 210),
        (20, FAST, 200),
        (26, SLOW, 1_500),
        (40, SLOW, 2_500),
        (40, 1_250, 2_500),
        (26, FAST, 110),
        (130, FAST, 300),
        (26, 1_250, 400),
        (40, 500, 400),
    ] {
        let mut line = Shared::new(way, way, rate);
        line.run(5_000);
        line.others = others * rate;
        // It takes a few pings to find out.
        line.run(3_000 + 4 * others);
        for _ in 0..4 {
            let share = line.run(5_000);
            assert!(share > 0.5, "{way} {rate} {others}: {share}");
        }
        line.others = 0;
        line.run(25_000);
        assert!(line.is_short(), "{way} {rate} {others}");
    }
}

/// The queue holds more than one look can wait for, because nobody thought the line could become so slow.
#[test]
fn a_line_with_others_that_gets_much_slower_gets_short_again() {
    for (way, before, after) in [
        (26, SLOW, 1_000),
        (26, SLOW, 500),
        (26, FAST, 625),
        (80, SLOW, 500),
        (130, FAST, 940),
    ] {
        let mut line = Shared::new(way, way, before);
        line.run(5_000);
        line.others = 300 * before;
        line.run(10_000);
        assert!(line.flow.crowded, "{way} {before} {after}");
        (line.others, line.rate) = (0, after);
        line.run(80_000);
        for _ in 0..30 {
            line.run(1_000);
            assert!(line.is_short(), "{way} {before} {after}");
        }
    }
}

/// No look gets to its end there.
#[test]
fn others_with_a_very_long_queue_leave_us_something() {
    for (others, least) in [(5_000, 0.25), (8_000, 0.15)] {
        let mut line = Shared::new(26, 26, SLOW);
        line.run(5_000);
        line.others = others * SLOW;
        line.run(3_000 + 4 * others);
        for _ in 0..3 {
            let share = line.run(60_000);
            assert!(share > least, "{others}: {share}");
        }
    }
}

/// Like Wi-Fi in the next room. Our own bytes then take longer than the best speed explains.
#[test]
fn a_line_of_our_own_that_gets_slower_is_still_ours() {
    for way in [10, 26, 130] {
        for (before, after) in [
            (1_250, 312),
            (1_250, 400),
            (2_500, 500),
            (SLOW, 1_000),
            (SLOW, 500),
            (FAST, 2_500),
            (FAST, 1_250),
        ] {
            for begin in [4_000, 5_000, 6_500, 9_000, 11_000] {
                let mut line = Shared::new(way, way, before);
                line.run(begin);
                line.rate = after;
                // First it could also be others.
                line.run(25_000);
                for _ in 0..45 {
                    line.run(1_000);
                    assert!(line.is_short(), "{way} {before} {after} {begin}");
                }
            }
        }
    }
}

/// Each look lets go of our part of the line, and others take it. Beside them the speed goes up and down by itself.
#[test]
fn others_on_the_line_are_not_looked_at_often() {
    for others in [300, 2_500, 4_000] {
        let mut line = Shared::new(26, 26, SLOW);
        line.run(5_000);
        line.others = others * SLOW;
        line.run(3_000 + 4 * others);
        assert!(line.flow.crowded);
        let window = line.flow.window();
        let (mut looks, mut looked) = (0, false);
        for n in 0..60_000 {
            let slow = n / 4_000 % 2 == 0;
            line.most = if slow { SLOW / 3 } else { 10 * SLOW };
            line.step();
            let looks_now = line.flow.look.is_some();
            looks += u32::from(looks_now && !looked);
            looked = looks_now;
            // Less would mean less speed, and that again less under way.
            assert!(looks_now || line.flow.window() >= window, "{others} {n}");
        }
        assert!((1..=2).contains(&looks), "{others}: {looks}");
    }
}

/// Like Wi-Fi. Every look costs a little, and a line that is now fast and now slow gives a reason for one all the time.
/// With slow changes it can look like others.
#[test]
fn a_line_that_goes_up_and_down_stays_busy() {
    for (way, mean) in [(10, 1_250), (26, 2_500), (26, SLOW), (40, FAST)] {
        for (low, high, period) in [
            (50, 150, 200),
            (40, 160, 400),
            (70, 130, 300),
            (25, 175, 1_000),
        ] {
            let mut line = Shared::new(way, way, mean);
            let (mut looks, mut looked, mut crowded) = (0, false, 0);
            for n in 0..60_000 {
                line.rate = mean * if n / period % 2 == 0 { high } else { low } / 100;
                line.step();
                let looks_now = line.flow.look.is_some();
                looks += u32::from(looks_now && !looked);
                looked = looks_now;
                crowded += u32::from(line.flow.crowded);
            }
            let share = line.received as f64 / (60_000 * mean) as f64;
            let all = format!("{way} {mean} {low}-{high} {period}: {looks} {crowded} {share}");
            assert!(looks <= 60 && share > 0.9, "{all}");
            assert!(crowded == 0 || period == 1_000, "{all}");
        }
    }
}

/// Before they fill the queue so far that pings show it, we get less of the line.
#[test]
fn others_are_noticed_soon() {
    let mut line = Line::new(26);
    line.brings(FAST, 1_900, 2, false);
    line.flow.seen(line.now, OFTEN);
    line.brings(FAST, 2_000, 2, false);
    assert!(line.flow.look.is_none());
    line.brings(FAST * 6 / 10, 400, 2, false);
    assert!(line.flow.look.is_some());
}

/// Another route, or something in between that has answered the handshake.
#[test]
fn the_server_is_further_away_than_it_was() {
    for (before, after, rate) in [
        (5, 50, SLOW),
        (20, 60, SLOW),
        (5, 130, FAST),
        (26, 130, SLOW),
        (40, 240, FAST),
    ] {
        let mut line = Shared::new(before, after, rate);
        line.run(4_000);
        let share = line.run(10_000);
        assert!(share > 0.9, "always {before} {after} {rate}: {share}");
        assert!(line.is_short(), "{before} {after} {rate}");
        line.most = rate / 2;
        line.run(2_000);
        assert_eq!(line.busy(), Some(false), "{before} {after} {rate}");
        let mut line = Shared::new(before, before, rate);
        line.run(5_000);
        line.way = after;
        line.run(4_000);
        let share = line.run(10_000);
        assert!(share > 0.9, "{before} {after} {rate}: {share}");
    }
}
