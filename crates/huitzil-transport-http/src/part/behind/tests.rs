// SPDX-License-Identifier: MPL-2.0
use super::*;

const SIZE: u64 = 10_000_000;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A part in front, and a clock.
struct Part {
    front: Front,
    now: Instant,
    came: u64,
    /// How long the server takes to answer.
    needed: Duration,
    busy: Option<bool>,
}
impl Part {
    fn new(needed: u64) -> Self {
        let now = Instant::now();
        Self {
            front: Front::new(now, 0, SIZE, 400_000),
            now,
            came: 0,
            needed: ms(needed),
            busy: None,
        }
    }
    /// So many more bytes after 10 ms.
    fn brings(&mut self, bytes: u64) -> Option<Duration> {
        self.now += ms(10);
        self.came += bytes;
        self.front.left(self.now, self.came, self.needed, self.busy)
    }
}

/// How much is missing when the next one is asked for.
fn missing(mut part: Part, rate: u64) -> u64 {
    while part.brings(rate).is_none_or(|left| !left.is_zero()) {}
    SIZE - part.came
}

#[test]
fn an_answer_begins_when_the_one_in_front_is_over() {
    // At 5 MB/s, in steps of 10 ms: twice the time for an answer and 100 ms more.
    for (needed, expected) in [(0, 500_000), (50, 1_000_000), (300, 3_500_000)] {
        let missing = missing(Part::new(needed), 50_000);
        assert!(missing.abs_diff(expected) <= 50_000, "{needed}: {missing}");
    }
}

#[test]
fn only_the_last_speed_counts() {
    let mut part = Part::new(50);
    for _ in 0..200 {
        // At this speed the rest would take much longer.
        assert!(!part.brings(5_000).unwrap().is_zero());
    }
    let missing = missing(part, 50_000);
    assert!(missing.abs_diff(1_000_000) <= 100_000, "{missing}");
}

#[test]
fn a_few_bytes_at_the_beginning_say_nothing() {
    let mut part = Part::new(1_000);
    // That would be all of it in no time.
    assert_eq!(part.brings(SIZE / 2), Some(LOOK.0));
}

/// Two answers together may be faster if the server holds each of them back.
#[test]
fn nothing_waits_for_one_that_is_too_slow_for_the_film() {
    for (rate, looks) in [(3_500, Some(100)), (3_700, None)] {
        let mut part = Part::new(50);
        let first = (1..1_000).find(|_| part.brings(rate).is_none());
        assert_eq!(first, looks, "{rate}");
    }
    // Two at once would only share a line that brings no more than that.
    let mut part = Part::new(50);
    part.busy = Some(true);
    assert!((0..1_000).all(|_| part.brings(3_500).is_some()));
    // And cost nothing on a free one.
    for (rate, waits) in [(5_900, false), (6_100, true)] {
        let mut part = Part::new(50);
        part.busy = Some(false);
        let all = (0..1_000).all(|_| part.brings(rate).is_some());
        assert_eq!(all, waits, "{rate}");
    }
    // A short pause doesn't count.
    let mut part = Part::new(50);
    for n in 0..300 {
        let rate = if n % 100 < 40 { 0 } else { 10_000 };
        assert!(part.brings(rate).is_some(), "{n}");
    }
}

#[test]
fn nothing_waits_for_one_that_stands_still() {
    let mut part = Part::new(100);
    for _ in 0..50 {
        assert!(!part.brings(10_000).unwrap().is_zero());
    }
    let pauses = (1..).find(|_| part.brings(0).is_none());
    // Half a second and twice the time for an answer.
    assert_eq!(pauses, Some(70));
}

#[test]
fn nothing_waits_for_one_that_is_here() {
    let mut part = Part::new(0);
    assert_eq!(part.brings(SIZE), Some(Duration::ZERO));
}
