// SPDX-License-Identifier: MPL-2.0
//! Long parts of the index go out in pieces that fit the connections.
use super::announcements::page;
use super::*;
use huitzil_core::TransportHint::*;

const PART: u64 = 40 << 20;
const MIB: u64 = 1 << 20;

/// Connection 0 has brought so much in each of the last round trips, and the line is full.
fn full(t: &mut Instant, bytes: u64) -> State {
    let mut s = ready(*t);
    for _ in 0..12 {
        *t += s.speed.round;
        s.count(0, bytes, *t);
        s.speed.tick(*t, [true; speed::LINKS]);
    }
    s.lines[0].received = 12 * bytes;
    s.lines[0].last = Some(*t);
    assert!(!s.speed.all.growing());
    s
}
/// Asks for everything that may go out now.
fn ask_all(s: &mut State, t: Instant) -> Vec<(usize, u64, u64)> {
    let mut asked = vec![];
    while let Some(a) = s.next(t).filter(|a| a.index.is_some()) {
        s.queue(a.line, a.request());
        asked.push((a.line, a.start, a.end));
    }
    asked
}
/// Everything that was asked for arrives.
fn answer_all(s: &mut State, t: Instant) {
    for k in 0..s.lines.len() {
        while let Some(a) = s.lines[k].asked.front().copied() {
            s.deliver(&a, a.start, &vec![1; (a.end - a.start) as usize]);
            s.lines[k].flying -= a.end - a.start;
            assert!(s.completed(k, t));
        }
    }
}

#[test]
fn a_long_part_goes_out_in_pieces_until_it_is_complete() {
    for bytes in [5_000, 30_000, 2 * CELL, 8 * CELL] {
        let mut t = Instant::now();
        let mut s = full(&mut t, bytes);
        let len = 3 * MIB + 17;
        s.hint(page(PART, len));
        let mut at = PART;
        while at < PART + len {
            let window = s.speed.window();
            let asked = ask_all(&mut s, t);
            assert!(
                !asked.is_empty(),
                "{bytes}: nothing comes, so there is room"
            );
            let most = asked.iter().map(|a| a.2 - a.1).max().unwrap();
            assert!(s.flying() < window + most, "{bytes}: {asked:?}");
            for (_, start, end) in asked {
                assert_eq!(start, at);
                assert!(end - start >= CELL || end == PART + len);
                assert!(end - start <= CELL.max(3 * bytes));
                at = end;
            }
            answer_all(&mut s, t);
        }
        assert!(s.resident(PART, len));
        s.announced.check();
    }
}

#[test]
fn a_part_of_64_kib_goes_out_whole_and_at_once() {
    for (len, held) in [(CELL, false), (CELL + 1, true)] {
        let mut t = Instant::now();
        let mut s = full(&mut t, 2 * CELL);
        s.queue(0, Asked::new(0, 8 * MIB));
        s.hint(page(PART, len));
        let asked = s.next(t).map(|a| (a.start, a.end));
        assert_eq!(asked, (!held).then_some((PART, PART + len)));
    }
}

#[test]
fn small_parts_first_and_what_a_read_waits_for_before_them() {
    let mut t = Instant::now();
    let mut s = full(&mut t, 2 * CELL);
    let small = PART + 8 * MIB;
    s.hint(page(PART, MIB));
    s.hint(page(small, 100));
    assert_eq!(s.next(t).unwrap().start, small);
    s.announced.waiting = Some(PART + 3 * CELL);
    assert_eq!(s.next(t).unwrap().start, PART);
}

#[test]
fn a_waiting_read_or_a_skip_ignores_the_window() {
    for skip in [false, true] {
        let mut t = Instant::now();
        let mut s = full(&mut t, 2 * CELL);
        s.queue(0, Asked::new(0, 8 * MIB));
        s.queue(1, Asked::new(8 * MIB, 16 * MIB));
        if skip {
            s.hint(SeekTarget { offset: 0, len: 0 });
        }
        s.hint(page(PART, MIB));
        let wanted = PART + 11 * CELL + 5;
        if !skip {
            assert_eq!(s.next(t), None);
            s.announced.waiting = Some(wanted);
        }
        let asked = ask_all(&mut s, t);
        let (_, start, end) = *asked.last().unwrap();
        if skip {
            assert_eq!(end, PART + MIB);
        } else {
            // The rest behind what the read waits for has to wait again.
            assert!((start..end).contains(&wanted), "{asked:?}");
            assert!(end < PART + MIB);
        }
    }
}

#[test]
fn a_slow_server_gets_one_request() {
    let mut t = Instant::now();
    let mut s = slow(&mut t, 32 << 10);
    s.hint(page(PART, MIB));
    let a = s.next(t).unwrap();
    assert_eq!((a.start, a.end), (PART, PART + MIB));
}

#[test]
fn several_connections_share_a_long_part() {
    let mut t = Instant::now();
    let mut s = several(&mut t);
    s.hint(page(PART, MIB));
    let asked = ask_all(&mut s, t);
    assert_eq!(asked.last().unwrap().2, PART + MIB);
    assert!((0..3).all(|k| asked.iter().any(|a| a.0 == k)), "{asked:?}");
    let piece = s.speed.piece(0).max(CELL);
    assert!(asked.iter().all(|a| a.2 - a.1 <= piece), "{asked:?}");
}

#[test]
fn a_landing_goes_before_long_parts() {
    for (len, first) in [(CELL, PART), (CELL + 1, 8 * MIB)] {
        let mut t = Instant::now();
        let mut s = full(&mut t, 2 * CELL);
        s.hint(page(PART, len));
        s.hint(Landing {
            offset: 8 * MIB,
            len: 200,
        });
        assert_eq!(s.next(t).unwrap().start, first);
    }
}

/// The start of a film comes, and connection 2 was opened with a question.
#[test]
fn a_page_joins_a_question_if_the_server_keeps_connections() {
    for kept in [true, false] {
        let t = Instant::now();
        let mut s = ready(t);
        s.queue(0, Asked::new(0, 10 * CELL));
        s.lines[0].online = kept;
        s.queue(1, Asked::end(4 * CELL));
        s.queue(2, Asked::spare());
        (s.lines[1].online, s.lines[2].online) = (false, false);
        s.lines[2].asks = true;
        s.hint(page(PART, 16384));
        assert_eq!(s.next(t).map(|a| a.line), kept.then_some(2));
        // Lost or answered, it is not one that asks any more.
        if kept {
            s.lines[2].flying = 0;
            assert!(s.completed(2, t));
            assert!(s.lines[2].online);
        } else {
            s.lost(2);
        }
        assert!(!s.lines[2].asks);
    }
}

/// Its answer is far from the new place, but the reader needs it as much as before.
#[test]
fn a_skip_keeps_a_connection_that_brings_the_index() {
    // It may also come as a part of the film, if that was asked for before.
    for (index, film) in [(None, false), (Some(Index::Page), false), (None, true)] {
        let mut t = Instant::now();
        let mut s = full(&mut t, 5_000);
        let mut a = Asked::new(PART, PART + 2 * MIB);
        a.sent = t;
        a.index = index;
        if film {
            s.queue(1, a);
            s.reserve(PART, PART + 2 * MIB);
            s.hint(page(PART, 2 * MIB));
        } else {
            s.hint(page(PART, 2 * MIB));
            s.queue(1, a);
        }
        s.cursor(8 * MIB);
        s.demand = Some((8 * MIB, 1));
        assert_ne!(s.next(t).unwrap().line, 1);
        assert_eq!(s.lines[1].online, index.is_some() || film);
    }
}
