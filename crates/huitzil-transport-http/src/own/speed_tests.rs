// SPDX-License-Identifier: MPL-2.0
use super::*;

const ROUND: Duration = Duration::from_millis(100);
const AHEAD: u64 = 16 << 20;

fn start() -> (Speed, Instant) {
    let t = Instant::now();
    (Speed::new(ROUND, Duration::ZERO, t), t)
}

fn feed(s: &mut Speed, now: &mut Instant, rounds: u32, bytes: u64) {
    for _ in 0..rounds {
        *now += s.round;
        s.arrived(0, bytes, *now);
        s.tick(*now, [true; LINKS]);
    }
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn first_answers_show_the_server_time() {
    let (mut s, t) = start();
    // It had to wait behind another answer.
    s.answer(t, ms(250), Duration::ZERO, CELL);
    assert_eq!((s.round, s.think), (ROUND, ms(0)));
    s.answer(t, ms(250), ms(250), 0);
    assert_eq!((s.round, s.think), (ms(250), ms(150)));
    // A faster one counts at once, a slower one no longer.
    s.answer(t, ms(180), Duration::ZERO, CELL);
    assert_eq!((s.round, s.think), (ms(180), ms(80)));
    s.answer(t, ms(400), ms(400), 0);
    assert_eq!((s.round, s.think), (ms(180), ms(80)));
}

#[test]
fn first_answer_after_a_lost_packet() {
    for second in [ms(110), ms(320)] {
        let (mut s, t) = start();
        s.answer(t, ms(350), ms(350), 0);
        assert_eq!(s.round, ROUND);
        s.answer(t, second, second, 0);
        assert_eq!((s.round, s.think), (second, second - ROUND));
    }
}

#[test]
fn late_answers_must_be_quiet_and_consecutive() {
    let (mut s, mut t) = start();
    feed(&mut s, &mut t, 8, CELL);
    s.answer(t, ROUND, ROUND, 0);
    let late = 2 * ROUND;
    for (silence, bytes) in [(Duration::ZERO, 0), (late, CELL)] {
        for _ in 0..8 {
            t += late;
            s.answer(t, late, silence, bytes);
            assert_eq!(s.round, ROUND);
        }
    }
    for _ in 0..3 {
        for _ in 0..2 {
            t += late;
            s.answer(t, late, late, 0);
            assert_eq!(s.round, ROUND);
        }
        t += ROUND;
        s.answer(t, ROUND, Duration::ZERO, CELL);
    }
}

#[test]
fn longer_round_preserves_rate_and_ends_trial() {
    let (mut s, mut t) = start();
    s.answer(t, ROUND, ROUND, 0);
    s.stock(0, AHEAD, t);
    feed(&mut s, &mut t, 21, CELL);
    assert_eq!(s.width, BASE);
    let rate = s.rate();
    for i in 1..=3 {
        s.answer(t + (i + 1) * ROUND, 2 * ROUND, 2 * ROUND, 0);
        assert_eq!(s.round, if i < 3 { ROUND } else { 2 * ROUND });
    }
    assert_eq!(s.rate(), rate);
    assert_eq!(s.line[0].mean(), 2 * CELL);
    assert_eq!(s.trend.best(), 2 * CELL);
    assert!(s.trial.is_none());
    assert_eq!(s.width, 1);
}

#[test]
fn margins_and_limits() {
    let (mut s, mut t) = start();
    assert_eq!(s.window(), 2 * CELL);
    s.width = 4;
    assert_eq!(s.window(), 8 * CELL);
    s.width = 1;
    let bytes = 200_000;
    feed(&mut s, &mut t, 1, bytes);
    assert_eq!(s.window(), 610_000);
    feed(&mut s, &mut t, 5, bytes);
    assert_eq!(s.window(), (bytes as f64 * 2.05) as u64);
    s.stock(4 << 20, AHEAD, t);
    assert_eq!(s.window(), 250_000);
    feed(&mut s, &mut t, 3, 10 << 20);
    assert_eq!(s.window(), 16 << 20);
}

#[test]
fn recovery_is_not_growth() {
    let (mut s, mut t) = start();
    feed(&mut s, &mut t, 12, 120_000);
    let window = s.window();
    for bytes in [10_000, 40_000, 90_000, 140_000] {
        feed(&mut s, &mut t, 1, bytes);
        assert_eq!(s.window(), window);
    }
    feed(&mut s, &mut t, 1, 200_000);
    assert_eq!(s.window(), 610_000);
}

#[test]
fn dry_or_below_best() {
    for (steady, held, delay) in [(false, 0, 10), (true, 0, 20), (true, 1 << 20, 40)] {
        let (mut s, mut t) = start();
        s.stock(held, AHEAD, t);
        for i in 0..=delay {
            assert_eq!(s.width, 1);
            let n = if steady || i / 4 % 2 == 0 { 100 } else { 85 };
            feed(&mut s, &mut t, 1, n * 1000);
        }
        assert_eq!(s.width, if held == 0 { BASE } else { 1 });
    }
    let (mut s, mut t) = start();
    s.stock(1 << 20, AHEAD, t);
    feed(&mut s, &mut t, 4, 100_000);
    feed(&mut s, &mut t, 8, 65_000);
    feed(&mut s, &mut t, 7, 64_000);
    assert_eq!(s.width, 1);
    feed(&mut s, &mut t, 1, 64_000);
    assert_eq!(s.width, BASE);
}

/// Round trips from a skip until more connections are tried on a slow server. Its data then comes in
/// so many parts per round trip, at so many percent of its best speed.
fn slow_server_trial(parts: u32, percent: u64) -> u32 {
    let round = ms(300);
    let (_, mut t) = start();
    let mut s = Speed::new(round, Duration::ZERO, t);
    s.slow = true;
    s.answer(t, round, round, 0);
    s.stock(4 << 20, AHEAD, t);
    feed(&mut s, &mut t, 12, 100_000);
    s.skipped(t);
    s.stock(0, AHEAD, t);
    let mut n = 0;
    while s.width == 1 {
        for _ in 0..parts {
            t += round / parts;
            s.arrived(0, 1000 * percent / u64::from(parts), t);
            s.tick(t, [true; LINKS]);
        }
        n += 1;
        assert!(n < 100);
    }
    n
}

#[test]
fn a_full_line_to_a_slow_server_gets_more_time() {
    // A burst per round trip, as when packets get lost.
    assert_eq!(slow_server_trial(1, 100), 9);
    assert_eq!(slow_server_trial(1, 50), 9);
    // Data that keeps coming, also when it is much slower than before.
    assert_eq!(slow_server_trial(4, 100), 21);
    assert_eq!(slow_server_trial(4, 50), 21);
}

#[test]
fn one_stretch_without_pauses_is_enough() {
    let mut t = Trend::default();
    for (silent, flows) in [
        (59, true),
        (100, true),
        (61, false),
        (59, true),
        (100, true),
    ] {
        for _ in 0..4 {
            t.add(CELL, ms(silent), ROUND);
        }
        assert_eq!(t.flows(), flows);
    }
}

#[test]
fn a_full_line_gets_no_more_connections() {
    let (mut s, mut t) = start();
    s.rests = true;
    s.stock(0, AHEAD, t);
    // One that rests is asked first, and again after two and four seconds.
    for (rounds, took) in [(11, 126), (20, 200), (40, 125)] {
        assert_eq!(s.width, 1);
        feed(&mut s, &mut t, rounds - 1, CELL);
        assert!(!s.probe(t));
        feed(&mut s, &mut t, 1, CELL);
        assert!(s.probe(t) && !s.probe(t));
        s.probed(ms(took), ROUND, t);
    }
    assert_eq!((s.width, s.trial.is_some()), (BASE, true));
    // What it says later no longer counts.
    s.probed(ROUND, ROUND, t);
    assert_eq!(s.width, BASE);
}

/// The film's queue is short when the server's own window has yet to grow. Measured at 14.5 Mbit/s.
#[test]
fn a_short_queue_shows_a_full_line_too() {
    for (took, usual, width) in [
        (72_224, 50_621, 1),
        (78_060, 53_593, 1),
        (76_360, 56_383, 1),
        (51_000, 50_000, BASE),
        (62_000, 50_000, BASE),
        // A computer that is busy for a moment is no queue.
        (14_900, 10_000, BASE),
        (15_100, 10_000, 1),
        (5_900, 4_000, BASE),
    ] {
        let (mut s, mut t) = start();
        s.rests = true;
        s.stock(0, AHEAD, t);
        feed(&mut s, &mut t, 11, CELL);
        assert!(s.probe(t));
        let us = Duration::from_micros;
        s.probed(us(took), us(usual), t);
        assert_eq!(s.width, width, "{took} of {usual}");
    }
}

#[test]
fn an_unanswered_question_holds_nothing_up() {
    for skip in [false, true] {
        let (mut s, mut t) = start();
        s.rests = true;
        s.stock(0, AHEAD, t);
        feed(&mut s, &mut t, 11, CELL);
        assert!(s.probe(t));
        if skip {
            // Somewhere else the answer means nothing.
            s.skipped(t);
            s.probed(ROUND, ROUND, t);
            assert_eq!(s.width, 1);
            feed(&mut s, &mut t, 11, CELL);
            assert!(s.probe(t));
        }
        feed(&mut s, &mut t, 9, CELL);
        assert_eq!(s.width, 1);
        feed(&mut s, &mut t, 1, CELL);
        assert_eq!(s.width, BASE);
    }
}

#[test]
fn a_ping_tells_whether_the_line_is_full() {
    for (took, width) in [(126, 1), (125, BASE)] {
        let (mut s, mut t) = start();
        (s.rests, s.pings) = (true, true);
        s.stock(0, AHEAD, t);
        feed(&mut s, &mut t, 10, CELL);
        assert!(!s.ask(t));
        feed(&mut s, &mut t, 1, CELL);
        assert!(s.ask(t));
        assert!(!s.echo(t, ms(took), ms(20)));
        assert_eq!((s.width, s.round), (width, ROUND));
    }
}

#[test]
fn a_full_stock_moves_without_sinking() {
    let (mut s, t) = start();
    for (held, sinks) in [
        (10, false),
        (20, false),
        (17, false),
        (20, false),
        (16, true),
        (19, true),
        (13, true),
        (16, true),
        (17, false),
        (15, false),
        (13, true),
    ] {
        s.stock(held << 20, AHEAD, t);
        assert_eq!(s.sinks(), sinks, "{held} MiB");
    }
    s.skipped(t);
    assert!(!s.sinks());
}

#[test]
fn falling_stock_starts_a_trial_before_it_is_gone() {
    // It falls by 50 kB in each round, so 5 MB last ten seconds. Two stretches have to show that.
    for (held, rounds) in [(5_710_000, 15), (5_000_000, 12)] {
        let (mut s, mut t) = start();
        for i in 1..=rounds {
            assert_eq!(s.width, 1);
            s.stock(held - i * 50_000, AHEAD, t);
            feed(&mut s, &mut t, 1, 100_000);
        }
        assert_eq!(s.width, BASE);
    }
}

#[test]
fn more_then_fewer() {
    let (mut s, mut t) = start();
    s.stock(0, AHEAD, t);
    feed(&mut s, &mut t, 21, CELL);
    // Two rounds to settle, then two stretches of four rounds are enough for a clear difference.
    // It still does not suffice, so even more follow at once.
    feed(&mut s, &mut t, 9, 2 * CELL);
    assert_eq!((s.width, s.links()), (BASE, BASE));
    feed(&mut s, &mut t, 1, 2 * CELL);
    assert_eq!((s.width, s.trial.is_some()), (LINKS, true));
    feed(&mut s, &mut t, 9, 4 * CELL);
    assert!(s.trial.is_some());
    feed(&mut s, &mut t, 1, 4 * CELL);
    assert_eq!((s.width, s.trial.is_some()), (LINKS, false));
    s.stock(AHEAD / 2, AHEAD, t);
    feed(&mut s, &mut t, 599, 4 * CELL);
    assert_eq!(s.width, LINKS);
    feed(&mut s, &mut t, 1, 4 * CELL);
    assert_eq!((s.width, s.links()), (BASE, LINKS));
    feed(&mut s, &mut t, 10, 4 * CELL);
    assert_eq!(s.links(), BASE);
    feed(&mut s, &mut t, 20, 4 * CELL);
    assert_eq!((s.width, s.links()), (1, BASE));
    s.urgent(t);
    s.skipped(t);
    assert_eq!(s.width, BASE);
    assert!(s.trial.is_none());
}

#[test]
fn no_more_than_needed() {
    // Three connections let the stock grow, or are only a little faster.
    for (bytes, rounds, held) in [(200_000, 10, 1), (130_000, 18, 0)] {
        let (mut s, mut t) = trying();
        feed(&mut s, &mut t, rounds - 1, bytes);
        assert!(s.trial.is_some());
        s.stock(held, AHEAD, t);
        feed(&mut s, &mut t, 1, bytes);
        assert_eq!(s.width, if held > 0 { BASE } else { LINKS });
    }
}

#[test]
fn a_full_line_is_remembered_for_one_comparison() {
    // Seen on a line with 20 Mbit/s: packets get lost after a skip, and one connection needs more
    // than a second to recover. Three are only as fast as it was before.
    let (mut s, mut t) = start();
    s.rests = true;
    s.stock(0, AHEAD, t);
    feed(&mut s, &mut t, 11, 117_000);
    assert!(s.probe(t));
    s.probed(2 * ROUND, ROUND, t);
    for known in [true, false] {
        s.more = t + 40 * ROUND;
        feed(&mut s, &mut t, 41, 80_000);
        assert!(s.probe(t));
        s.probed(ROUND, ROUND, t);
        assert_eq!(s.width, BASE);
        feed(&mut s, &mut t, 18, 115_000);
        assert_eq!(s.width, if known { BASE } else { LINKS });
        s.urgent(t);
        s.skipped(t);
        s.stock(0, AHEAD, t);
    }
}

#[test]
fn marginal_gain_and_backoff() {
    // As fast as ever, or slower than once at the start: then more connections may still help. The
    // start is forgotten after a while.
    for (first, pause, rounds, seconds) in [
        (100_000, 2, 21, &[4, 4, 8, 16, 32, 60, 60][..]),
        (120_000, 2, 11, &[2, 4, 8]),
        (120_000, 8, 11, &[8, 15]),
    ] {
        let (mut s, mut t) = start();
        s.pause = Duration::from_secs(pause);
        s.stock(0, AHEAD, t);
        feed(&mut s, &mut t, 4, first);
        feed(&mut s, &mut t, rounds - 5, 100_000);
        assert_eq!(s.width, 1);
        feed(&mut s, &mut t, 1, 100_000);
        for seconds in seconds {
            assert_eq!(s.width, BASE);
            // Going back costs time, so it has to wait until enough is in hand.
            feed(&mut s, &mut t, 25, 110_000);
            assert!(s.trial.is_some());
            s.plenty = true;
            feed(&mut s, &mut t, 1, 110_000);
            s.plenty = false;
            assert_eq!((s.width, s.links()), (1, BASE));
            feed(&mut s, &mut t, 10, 100_000);
            assert!(s.trial.is_none());
            feed(&mut s, &mut t, 10 * seconds - 1, 100_000);
            assert_eq!(s.width, 1);
            feed(&mut s, &mut t, 1, 100_000);
        }
        assert_eq!(s.width, BASE);
    }
}

/// More connections are being tried since now.
fn trying() -> (Speed, Instant) {
    let (mut s, mut t) = start();
    s.stock(0, AHEAD, t);
    feed(&mut s, &mut t, 21, 100_000);
    assert_eq!((s.width, s.trial.is_some()), (BASE, true));
    (s, t)
}

#[test]
fn rising_speed_needs_no_trial() {
    let (mut s, mut t) = start();
    s.stock(0, AHEAD, t);
    let mut n = 10_000;
    for _ in 0..10 {
        n = n * 8 / 5;
        feed(&mut s, &mut t, 4, n);
        assert_eq!(s.width, 1);
    }
    feed(&mut s, &mut t, 4, n);
    assert_eq!(s.width, BASE);
}

#[test]
fn slow_growth_does_not_put_off_a_trial() {
    // A server that has left its quick start sends 5 % more in each round trip. That can take ten
    // seconds to fill a line, and the reader waits for every byte.
    let (mut s, mut t) = start();
    s.stock(0, AHEAD, t);
    let mut n = 100_000.;
    for _ in 0..11 {
        assert_eq!(s.width, 1);
        n *= 1.05;
        feed(&mut s, &mut t, 1, n as u64);
    }
    assert_eq!(s.width, BASE);
}

#[test]
fn much_slower_trial_ends_early() {
    for (bytes, calm, width) in [
        (79_000, false, 1),
        (79_000, true, BASE),
        (81_000, false, BASE),
    ] {
        let (mut s, mut t) = trying();
        s.calm = calm;
        feed(&mut s, &mut t, 9, bytes);
        assert_eq!(s.width, BASE);
        feed(&mut s, &mut t, 1, bytes);
        assert_eq!((s.width, s.links()), (width, BASE));
    }
}

#[test]
fn skip_ends_a_trial_that_brings_nothing() {
    // After a calm time one stretch has to do, and it has not failed then.
    for (bytes, calm, rounds, width, ends, seconds) in [
        (100_000, false, 6, BASE, false, 0),
        (100_000, true, 6, 1, true, 2),
        (121_000, true, 6, BASE, true, 0),
        (110_000, false, 10, 1, true, 4),
        (121_000, false, 10, BASE, true, 0),
    ] {
        let (mut s, mut t) = trying();
        feed(&mut s, &mut t, rounds, bytes);
        s.stock(if calm { 4 << 20 } else { 1 << 20 }, AHEAD, t);
        // It goes on while nothing is urgent.
        feed(&mut s, &mut t, 1, bytes);
        s.stock(0, AHEAD, t);
        assert!(s.trial.is_some());
        s.urgent(t);
        s.skipped(t);
        assert_eq!((s.width, s.trial.is_none()), (width, ends));
        if width == 1 {
            assert_eq!(s.pause.as_secs(), seconds);
            s.pause = PAUSE;
            s.more = t;
            feed(&mut s, &mut t, 20, 100_000);
            assert_eq!(s.width, 1);
            feed(&mut s, &mut t, 1, 100_000);
            assert_eq!(s.width, BASE);
        }
    }
}

#[test]
fn patience_after_a_skip() {
    // Eight round trips at least, and more on a full line where a trial has failed before.
    for (round, failed, rounds) in [(100, false, 20), (400, false, 8), (100, true, 50)] {
        let mut t = Instant::now();
        let mut s = Speed::new(ms(round), Duration::ZERO, t);
        if failed {
            s.pause = 2 * PAUSE;
        }
        s.stock(1 << 20, AHEAD, t);
        feed(&mut s, &mut t, 12, 100_000);
        s.skipped(t);
        feed(&mut s, &mut t, rounds, 100_000);
        assert_eq!(s.width, 1);
        feed(&mut s, &mut t, 1, 100_000);
        assert_eq!(s.width, BASE);
    }
}

/// A connection that works. Its bytes were asked for long ago.
fn owed(bytes: u64) -> Owed {
    Owed {
        bytes,
        age: 5 * ROUND,
        ready: true,
        next: true,
        ..Default::default()
    }
}

#[test]
fn stuck_needs_room_elsewhere() {
    let (mut s, mut t) = start();
    let mut load = [Owed::default(); LINKS];
    load[0] = owed(9 * CELL);
    load[1] = owed(0);
    // Four times as fast as the one that is stuck.
    for _ in 0..5 {
        s.arrived(1, 4 * CELL, t);
        feed(&mut s, &mut t, 1, CELL);
    }
    assert_eq!(s.stuck(load, t), None);
    s.width = 4;
    assert_eq!(s.stuck(load, t), Some(0));
    load[1] = owed(s.room(1));
    assert_eq!(s.stuck(load, t), None);
    load[1] = owed(0);
    s.stock(4 << 20, AHEAD, t);
    assert_eq!(s.stuck(load, t), None);
    s.stock(0, AHEAD, t);
    load[0] = owed(13 * CELL);
    s.arrived(0, 2 * CELL, t);
    assert_eq!(s.stuck(load, t), None);
    s.tick(t + ROUND, [true; LINKS]);
    assert_eq!(s.stuck(load, t), None);
}

#[test]
fn new_connection_is_not_stuck() {
    let (mut s, mut t) = start();
    s.width = 4;
    feed(&mut s, &mut t, 5, 4 * CELL);
    let mut load = [Owed::default(); LINKS];
    load[0] = owed(0);
    // Connection 1 has been asked for 1 MiB and has brought nothing yet.
    for (age, found) in [(0, None), (4, None), (5, Some(1))] {
        load[1] = Owed {
            bytes: 16 * CELL,
            age: age * ROUND,
            heard: age * ROUND,
            next: true,
            ..Default::default()
        };
        assert_eq!(s.stuck(load, t), found);
    }
}

#[test]
fn silent_connection_is_stuck_whatever_it_owes() {
    let (mut s, mut t) = start();
    s.width = 4;
    feed(&mut s, &mut t, 5, 4 * CELL);
    let mut load = [Owed::default(); LINKS];
    load[0] = owed(1);
    load[1] = owed(0);
    // It was fast before, so it does not owe much.
    assert_eq!(s.stuck(load, t), None);
    load[0].heard = 5 * ROUND;
    assert_eq!(s.stuck(load, t), Some(0));
    // The others do not hear anything either.
    load[1].heard = 5 * ROUND;
    assert_eq!(s.stuck(load, t), None);
    load[1].heard = ms(0);
    // The server took long for this place before.
    load[0].tries = 2;
    assert_eq!(s.stuck(load, t), None);
    (load[0].age, load[0].heard) = (20 * ROUND, 20 * ROUND);
    assert_eq!(s.stuck(load, t), Some(0));
    // Nobody needs its bytes yet.
    load[0].next = false;
    assert_eq!(s.stuck(load, t), None);
}

#[test]
fn a_connection_that_never_says_anything_is_given_up() {
    // One connection in use, the others rest.
    let (s, t) = start();
    let mut load = [Owed::default(); LINKS];
    load[2] = Owed {
        heard: 5 * ROUND,
        ready: false,
        fresh: true,
        ..owed(CELL)
    };
    // Perhaps the whole line is dead.
    assert_eq!(s.stuck(load, t), None);
    load[0] = Owed {
        heard: 20 * ROUND,
        ..owed(0)
    };
    assert_eq!(s.stuck(load, t), Some(2));
    load[2].fresh = false;
    assert_eq!(s.stuck(load, t), None);
    load[2].fresh = true;
    load[2].heard = 4 * ROUND;
    assert_eq!(s.stuck(load, t), None);
}

#[test]
fn others_help_only_when_it_takes_long_and_little_is_in_hand() {
    let (mut s, mut t) = start();
    let long = 17 * CELL;
    // The other one is a little slower at first.
    for (other, all) in [(CELL, None), (2 * CELL, Some(6 * CELL))] {
        s.width = 1;
        for _ in 0..5 {
            s.arrived(1, other, t);
            feed(&mut s, &mut t, 1, 2 * CELL);
        }
        assert_eq!(s.enough(0, long, t), None);
        s.width = BASE;
        assert_eq!(s.enough(0, long, t), all);
    }
    assert_eq!(s.enough(0, 16 * CELL, t), None);
    s.stock(4 << 20, AHEAD, t);
    assert_eq!(s.enough(0, long, t), None);
    s.stock(0, AHEAD, t);
    // The other one has rested and is slow at first.
    feed(&mut s, &mut t, 11, 2 * CELL);
    assert_eq!(s.enough(0, long, t), None);
}

#[test]
fn piece_follows_each_connection() {
    let (mut s, t) = start();
    s.width = 4;
    s.arrived(0, 8 << 20, t);
    s.arrived(1, CELL, t);
    assert_eq!(s.piece(0), 1 << 20);
    assert_eq!(s.piece(1), 2 * CELL);
    s.arrived(1, CELL, t);
    assert_eq!(s.piece(1), 4 * CELL);
}

#[test]
fn simultaneous_late_answers_are_one_delay() {
    let (mut s, t) = start();
    s.answer(t, ROUND, ROUND, 0);
    let late = 3 * ROUND;
    for _ in 0..3 {
        s.answer(t + late, late, late, 0);
        assert_eq!(s.round, ROUND);
    }
    s.answer(t + 2 * late, late, late, 0);
    assert_eq!(s.round, late);
}

#[test]
fn a_ping_checks_late_answers() {
    // On one connection they are late together after a lost packet.
    let (mut s, mut t) = start();
    (s.rests, s.pings) = (true, true);
    let late = 3 * ROUND;
    for _ in 0..2 {
        s.answer(t, ROUND, ROUND, 0);
        assert!(!s.ask(t));
        t += late;
        s.answer(t, late, late, 0);
        assert!(s.ask(t));
        assert!(!s.echo(t, ROUND, late));
    }
    // The way is as short as before. The server may take longer now, but that has to show first.
    for _ in 0..8 {
        assert_eq!(s.round, ROUND);
        t += late;
        s.answer(t, late, late, 0);
        assert!(!s.ask(t));
    }
    assert_eq!(s.round, late);
}

fn drop_in_speed() -> (Speed, Instant) {
    let (mut s, mut t) = start();
    feed(&mut s, &mut t, 12, 5 * CELL);
    assert!(!s.ask(t));
    feed(&mut s, &mut t, 2, CELL);
    assert!(s.ask(t));
    (s, t)
}

#[test]
fn ping_confirms_or_reverses_a_longer_round() {
    for confirm in [true, false] {
        let (mut s, t) = drop_in_speed();
        let rate = s.rate();
        let sum = 17 * CELL;
        assert!(s.echo(t + 4 * ROUND, 4 * ROUND, ROUND));
        assert_eq!(s.round, 4 * ROUND);
        assert_eq!(s.rate(), rate);
        assert_eq!(s.line[0].mean(), 4 * sum / 5);
        let factor = if confirm { 4 } else { 1 };
        assert!(!s.echo(t + 8 * ROUND, factor * ROUND, factor * ROUND));
        assert_eq!(s.round, factor * ROUND);
        assert_eq!(s.rate(), rate);
        assert_eq!(s.line[0].mean(), u64::from(factor) * sum / 5);
        assert_eq!(s.trend.best(), u64::from(factor) * 5 * CELL);
    }
}

/// It is as long as the way alone, but an answer also takes the server's own time.
#[test]
fn a_ping_does_not_wait_for_the_server() {
    let t = Instant::now();
    let mut s = Speed::new(ms(20), ms(100), t);
    assert!(s.echo(t, ms(200), ms(150)));
    assert_eq!((s.round, s.think), (ms(300), ms(100)));
    // It was a lost packet.
    assert!(!s.echo(t, ms(20), ms(20)));
    assert_eq!((s.round, s.think), (ms(120), ms(100)));
}

#[test]
fn queued_or_unanswered_ping_waits_for_recovery() {
    for lost in [false, true] {
        let (mut s, mut t) = drop_in_speed();
        let rate = s.rate();
        if lost {
            s.unanswered();
        } else {
            assert!(!s.echo(t + 5 * ROUND, 5 * ROUND, ROUND));
        }
        assert_eq!((s.round, s.rate()), (ROUND, rate));
        assert!(!s.ask(t));
        feed(&mut s, &mut t, 5, CELL);
        assert!(!s.ask(t));
        feed(&mut s, &mut t, 3, 5 * CELL);
        assert!(!s.ask(t));
        feed(&mut s, &mut t, 1, 5 * CELL);
        assert!(!s.ask(t));
        feed(&mut s, &mut t, 2, CELL);
        assert!(s.ask(t));
    }
}

#[test]
fn pending_ping_holds_window_and_width() {
    let (mut s, mut t) = drop_in_speed();
    let window = s.window();
    s.stock(0, AHEAD, t);
    feed(&mut s, &mut t, 30, CELL);
    assert_eq!(s.all.peak(), CELL);
    assert_eq!(s.window(), window);
    assert_eq!(s.width, 1);
    s.unanswered();
    assert!(s.window() < window);
    feed(&mut s, &mut t, 1, CELL);
    assert_eq!(s.width, BASE);
}

#[test]
fn slower_line_is_not_a_longer_round() {
    let (mut s, mut t) = start();
    feed(&mut s, &mut t, 12, 5 * CELL);
    feed(&mut s, &mut t, 12, CELL);
    assert_eq!((s.trend.best(), s.all.peak()), (5 * CELL, CELL));
    for _ in 0..8 {
        t += 4 * ROUND;
        s.answer(t, 4 * ROUND, 3 * ROUND, 4 * CELL);
        assert_eq!(s.round, ROUND);
    }
}

#[test]
fn short_rounds_keep_enough_history() {
    let mut t = Instant::now();
    let mut s = Speed::new(Duration::from_millis(20), Duration::ZERO, t);
    s.width = 4;
    let mut load = [Owed::default(); LINKS];
    load[0] = owed(5 * CELL);
    load[1] = owed(0);
    s.arrived(1, 16 * CELL, t);
    feed(&mut s, &mut t, 15, CELL);
    feed(&mut s, &mut t, 9, 0);
    assert_eq!(s.stuck(load, t), None);
    feed(&mut s, &mut t, 6, 0);
    s.arrived(1, 16 * CELL, t);
    assert_eq!(s.stuck(load, t), Some(0));
}

#[test]
fn outage_backoff_and_progress() {
    let (mut s, t) = start();
    s.round = ms(10);
    s.calm = true;
    let mut load = [Owed::default(); LINKS];
    load[0] = owed(CELL);
    let mut questions = 0;
    let mut pending = None;
    for tick in 0..=1000 {
        let now = t + ms(tick * 10);
        load[0].age = now - t;
        load[0].heard = now - t;
        match s.outage(&load, Some(1), pending, false, now) {
            Some(Recovery::Ask(1)) => {
                assert!(pending.is_none());
                questions += 1;
                pending = Some(1);
            }
            Some(Recovery::Replace(1)) => {
                assert_eq!(pending.take(), Some(1));
                s.opened(1);
            }
            None => {}
            _ => panic!("gave up the original request"),
        }
    }
    assert!((4..=6).contains(&questions));
    s.arrived(1, 1, t + ms(10_000));
    assert_eq!(
        s.outage(&load, Some(2), None, false, t + ms(10_000)),
        Some(Recovery::Late(0))
    );
    for tick in 101..150 {
        let now = t + ms(tick * 100);
        s.arrived(0, 1, now);
        load[0].heard = Duration::ZERO;
        assert_eq!(s.outage(&load, Some(2), None, false, now), None);
    }
}

/// Another connection delivers all the time. This one is dead, or the server takes its time for that
/// part of the file. Then a new request starts from the beginning, so it gets twice as long.
#[test]
fn a_slow_part_gets_more_time_with_every_try() {
    for (tries, seconds) in [(0, 1), (1, 2), (2, 4)] {
        let (mut s, t) = start();
        s.round = ms(10);
        let mut load = [Owed::default(); LINKS];
        let late = (1..100).find(|n| {
            let age = ms(n * 100);
            s.arrived(1, 1, t + age);
            load[0] = Owed {
                age,
                heard: age,
                tries,
                ..owed(CELL)
            };
            s.outage(&load, Some(2), None, false, t + age) == Some(Recovery::Late(0))
        });
        assert_eq!(late, Some(seconds * 10));
    }
}

/// Nobody needs its old bytes after a skip, but it must not get the request for the new place.
#[test]
fn a_silent_connection_does_not_get_the_next_skip() {
    let (mut s, t) = start();
    s.round = ms(10);
    let mut load = [Owed::default(); LINKS];
    for (age, skip) in [(900, true), (1000, false), (1000, true)] {
        load[0] = Owed {
            age: ms(age),
            heard: ms(age),
            next: false,
            tries: 3,
            ..owed(CELL)
        };
        s.arrived(1, 1, t + ms(age));
        assert_eq!(
            s.outage(&load, Some(2), None, skip, t + ms(age)),
            (skip && age == 1000).then_some(Recovery::Late(0))
        );
    }
}

#[test]
fn outage_without_reserve() {
    let (mut s, t) = start();
    let mut load = [Owed::default(); LINKS];
    assert_eq!(s.outage(&load, Some(1), None, false, t + ms(5000)), None);
    for age in [1499, 1500] {
        load[0] = Owed {
            age: ms(age),
            heard: ms(age),
            ..owed(CELL)
        };
        assert_eq!(
            s.outage(&load, None, None, false, t + ms(age)),
            (age == 1500).then_some(Recovery::Replace(0))
        );
    }
}

const KIB: u64 = 1 << 10;
/// Whatever the line has room for.
const WIDE: u64 = 1 << 30;

#[test]
fn a_connection_carries_twice_as_much_each_time() {
    let (mut s, t) = start();
    let trips = |s: &Speed, n, t| s.trips(0, 0, n * KIB, WIDE, true, t);
    for (n, expected) in [(7, 0.5), (14, 1.), (42, 2.), (98, 3.)] {
        assert_eq!(trips(&s, n, t), expected, "{n} KiB on a new one");
    }
    // With its first bytes, all of the first round trip counts.
    s.arrived(0, 1, t);
    assert_eq!(trips(&s, 28, t), 1.);
    s.arrived(0, 100 * KIB - 1, t);
    assert_eq!(trips(&s, 114, t), 1.);
    assert_eq!(trips(&s, 3 * 114, t), 2.);
    // Another one has carried nothing.
    assert_eq!(s.trips(1, 0, 42 * KIB, WIDE, true, t), 2.);
}

#[test]
fn a_connection_that_rested_starts_again() {
    let (mut s, t) = start();
    s.arrived(0, 200 * KIB, t);
    let trips = |s: &Speed, t| s.trips(0, 0, 42 * KIB, WIDE, true, t);
    let rest = Duration::from_secs(1);
    assert!(trips(&s, t + rest) < 1.);
    let t = t + rest + ms(1);
    assert_eq!(trips(&s, t), 2.);
    // What it carried before the rest does not count any more.
    s.arrived(0, 14 * KIB, t);
    assert_eq!(s.trips(0, 0, 28 * KIB, WIDE, true, t), 1.);
    // On a long way it takes four round trips.
    s.round = ms(500);
    assert_eq!(s.trips(0, 0, 28 * KIB, WIDE, true, t + 4 * s.round), 1.);
    assert_eq!(s.trips(0, 0, 42 * KIB, WIDE, true, t + 5 * s.round), 2.);
}

#[test]
fn a_full_line_brings_no_more() {
    let (mut s, mut t) = start();
    feed(&mut s, &mut t, 2, CELL);
    assert!(s.trips(0, 0, 3 * CELL, CELL, true, t) < 3.);
    feed(&mut s, &mut t, 10, CELL);
    for (k, n, expected) in [(0, 3 * CELL, 3.), (1, 42 * KIB, 2.)] {
        assert_eq!(s.trips(k, 0, n, CELL, true, t), expected);
    }
}

#[test]
fn a_queue_counts_in_full_only_without_turns() {
    let (mut s, mut t) = start();
    feed(&mut s, &mut t, 12, CELL);
    let trips = |queue, turns| s.trips(0, queue, CELL, CELL, turns, t);
    for (cells, full, turns) in [(0, 1., 1.), (3, 4., 4.), (100, 101., 4.)] {
        assert_eq!(trips(cells * CELL, false), full);
        assert_eq!(trips(cells * CELL, true), turns);
    }
}

#[test]
fn a_stretch_is_three_round_trips_less_the_queue() {
    let (mut s, mut t) = start();
    // The speed still rises, so only what this connection has to bring counts.
    assert_eq!(s.stretch(0, 0, WIDE, t), CELL);
    assert_eq!(s.stretch(0, 11 * KIB, WIDE, t), 0);
    feed(&mut s, &mut t, 12, 2 * CELL);
    let most = 6 * CELL;
    assert_eq!(s.stretch(0, 0, 0, t), most);
    assert_eq!(s.stretch(0, CELL, CELL, t), most - CELL);
    let nearly = most - CELL / 2;
    for (queue, expected) in [(nearly, CELL), (nearly + 1, 0), (WIDE, 0)] {
        assert_eq!(s.stretch(0, queue, 0, t), expected);
    }
    let window = s.window();
    assert_eq!(s.stretch(0, 0, window - 1, t), most);
    assert_eq!(s.stretch(0, 0, window, t), 0);
    // One that has rested takes little.
    assert_eq!(s.stretch(1, 0, 0, t), CELL);
    feed(&mut s, &mut t, 12, 16 * CELL);
    assert_eq!(s.stretch(0, 0, 0, t), LARGE);
}

/// Three round trips bring less than half a cell, and a connection without work gets some.
#[test]
fn a_slow_line_still_gets_long_parts() {
    for bytes in [0, 5_000] {
        let (mut s, mut t) = start();
        feed(&mut s, &mut t, 12, bytes);
        assert_eq!(s.stretch(0, 0, 0, t), CELL, "{bytes}");
        assert_eq!(s.stretch(0, 1, 1, t), 0);
    }
}

/// 50 ms away, and it needs 0.3 s for each request. Eight round trips with that time in each would
/// be 2.8 s.
#[test]
fn a_dead_connection_shows_as_soon_with_a_slow_server() {
    for (think, begun, expected) in [
        (300, true, 1000),
        (300, false, 1000),
        (1500, true, 1000),
        (1500, false, 1900),
    ] {
        let t = Instant::now();
        let mut s = Speed::new(ms(50), ms(think), t);
        let asked = (1..100).map(|n| ms(100 * n)).find(|&age| {
            let mut load = [Owed::default(); LINKS];
            load[0] = Owed {
                age,
                heard: age,
                begun,
                ..owed(CELL)
            };
            s.outage(&load, Some(1), None, false, t + age).is_some()
        });
        assert_eq!(asked, Some(ms(expected)), "{think} {begun}");
    }
}

/// A skip took back the question whether the line works, and every connection is full and dead.
#[test]
fn a_question_that_was_taken_back_does_not_stop_the_recovery() {
    let t = Instant::now();
    let mut s = Speed::new(ms(50), Duration::ZERO, t);
    let load = |age| {
        let mut load = [Owed::default(); LINKS];
        load[0] = Owed {
            age,
            heard: age,
            ..owed(CELL)
        };
        load
    };
    let at = |age| t + ms(age);
    let asked = s.outage(&load(ms(1100)), Some(1), None, true, at(1100));
    assert_eq!(asked, Some(Recovery::Ask(1)));
    let replaced = (1100..10_000).step_by(100).find(|&age| {
        s.outage(&load(ms(age)), None, None, false, at(age))
            .is_some()
    });
    assert!(replaced.is_some_and(|age| age <= 3000), "{replaced:?}");
}

#[cfg(feature = "http3")]
#[test]
fn several_connections_say_what_one_brought() {
    let (mut s, mut t) = trying();
    feed(&mut s, &mut t, 20, 300_000);
    assert_eq!((s.width, s.rate(), s.proven()), (LINKS, 3e6, Some(1e6)));
    // One that got slower had lost packets. Together they show what the line can do.
    let (mut s, mut t) = start();
    s.stock(0, AHEAD, t);
    feed(&mut s, &mut t, 8, 300_000);
    feed(&mut s, &mut t, 12, 100_000);
    assert!(s.many());
    feed(&mut s, &mut t, 20, 300_000);
    assert_eq!(s.proven(), Some(3e6));
}
