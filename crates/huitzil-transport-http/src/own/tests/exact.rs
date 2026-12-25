// SPDX-License-Identifier: MPL-2.0
//! HTTP-D71. A request for a new place starts at the wanted byte, so its first cell can have a gap.
use super::*;
use huitzil_core::{HintPriority, TransportHint::*};

const INSIDE: u64 = 40_000;
const PLACE: u64 = 512 * CELL + INSIDE;

fn film(at: u64, n: u64) -> Vec<u8> {
    (at..at + n).map(|n| (n ^ (n >> 9)) as u8).collect()
}
fn bring(s: &mut State, a: &Asked, from: u64, to: u64) {
    s.deliver(a, from, &film(from, to - from));
}
/// A reader that has been sent to `PLACE`, and the request for it.
fn skipped(t: Instant) -> (State, Asked) {
    let mut s = ready(t);
    s.hint(Landing {
        offset: PLACE,
        len: 4 * CELL,
    });
    let a = s.next(t).unwrap().request();
    s.queue(0, a);
    (s, a)
}
fn wait_at(s: &mut State, at: u64, len: u64) {
    s.cursor(at);
    s.demand = Some((at, len));
}
fn copied(s: &mut State, at: u64) -> usize {
    let mut out = vec![0; 3 * CELL as usize];
    let n = s.copy(at, &mut out);
    assert_eq!(out[..n], film(at, n as u64), "from {at}");
    n
}

#[test]
fn only_a_new_place_starts_inside_a_cell() {
    let t = Instant::now();
    for landing in [true, false] {
        for (at, start) in [(PLACE, PLACE), (3 * CELL + 5, 3 * CELL)] {
            let mut s = ready(t);
            if landing {
                s.hint(Landing {
                    offset: at,
                    len: 100,
                });
            } else {
                wait_at(&mut s, at, 100);
            }
            let first = s.next(t).unwrap();
            assert_eq!((first.start, first.end % CELL), (start, 0));
            s.queue(first.line, first.request());
            assert!(s.urgent().is_none() && s.target.is_none());
            s.demand = None;
            // Reading ahead goes on with whole cells.
            let next = s.next(t).unwrap();
            assert_eq!(next.start, first.end);
        }
    }
}

#[cfg(feature = "http2")]
#[test]
fn a_new_place_starts_inside_a_cell_on_http2() {
    use multiplex::{Load, Planner};
    let t = Instant::now();
    let mut load = [Load::default(); speed::LINKS];
    load[0].limit = 16;
    for landing in [true, false] {
        let mut s = ready(t);
        if landing {
            s.hint(Landing {
                offset: PLACE,
                len: 100,
            });
        } else {
            wait_at(&mut s, PLACE, 100);
        }
        let mut p = Planner::new(t);
        let a = p.next(&mut s, &load, [0; speed::LINKS], t).unwrap();
        assert_eq!((a.start, a.end % CELL), (PLACE, 0));
        s.reserve(a.start, a.end);
        assert!(s.urgent().is_none());
        wait_at(&mut s, PLACE - 1, 100);
        let b = p.next(&mut s, &load, [0; speed::LINKS], t).unwrap();
        assert_eq!((b.start, b.end), (PLACE - INSIDE, PLACE - INSIDE + CELL));
    }
}

/// The two requests bring the cell in turns, and either of them can be lost.
#[test]
fn a_read_in_the_gap_brings_the_whole_cell() {
    let t = Instant::now();
    let cell = PLACE - INSIDE;
    for begun in [false, true] {
        for lost in [None, Some(0), Some(1)] {
            let (mut s, old) = skipped(t);
            if begun {
                bring(&mut s, &old, PLACE, PLACE + 1000);
                assert_eq!(copied(&mut s, PLACE), 1000);
            }
            wait_at(&mut s, PLACE - 10, 100);
            assert_eq!(copied(&mut s, PLACE - 10), 0);
            let ask = s.next(t).unwrap();
            assert_eq!((ask.start, ask.end), (cell, cell + CELL));
            let new = ask.request();
            s.queue(1, new);
            assert!(s.urgent().is_none());

            // Nothing can go before the first byte.
            bring(&mut s, &old, PLACE + 1000, PLACE + 2000);
            assert_eq!(copied(&mut s, PLACE - 10), 0);
            bring(&mut s, &new, cell, PLACE + 1500);
            bring(&mut s, &old, PLACE + 2000, PLACE + 3000);
            assert_eq!(copied(&mut s, PLACE - 10), 1510);
            bring(&mut s, &new, PLACE + 1500, PLACE + 2500);
            bring(&mut s, &old, PLACE + 2000, PLACE + 3000);
            assert_eq!(copied(&mut s, PLACE - 10), 3010);
            if let Some(k) = lost {
                s.lost(k);
            }
            if lost == Some(1) {
                // It takes the cell with it, so somebody asks again.
                assert_eq!(s.urgent(), Some(PLACE - 10));
                continue;
            }
            assert!(s.urgent().is_none());
            bring(&mut s, &new, PLACE + 2500, cell + CELL);
            assert_eq!(copied(&mut s, PLACE - 10) as u64, CELL - INSIDE + 10);
            assert!(!s.cells[&(cell / CELL)].flying);
        }
    }
}

/// The landing was announced a little too far on, and the read goes on past it.
#[test]
fn a_read_before_the_landing_goes_on_past_it() {
    let t = Instant::now();
    let (mut s, old) = skipped(t);
    bring(&mut s, &old, PLACE, old.end);
    let at = PLACE - 3 * CELL;
    wait_at(&mut s, at, 100);
    let mut asked = vec![];
    while let Some(ask) = s.next(t) {
        // Everything comes at once.
        s.reserve(ask.start, ask.end);
        bring(&mut s, &ask.request(), ask.start, ask.end);
        s.demand = None;
        asked.push((ask.start, ask.end));
    }
    // The cell with the gap comes along, or the reader would have to wait again there.
    assert_eq!(asked[0].0, at);
    assert!(asked.windows(2).all(|w| w[0].1 <= w[1].0), "{asked:?}");
    let gap = PLACE - INSIDE;
    let whole = |a: &(u64, u64)| a.0 <= gap && a.1 >= gap + CELL;
    assert!(asked.iter().any(whole), "{asked:?}");
    let (mut pos, end) = (at, old.end);
    while pos < end {
        let n = copied(&mut s, pos);
        assert!(n > 0, "nothing at {pos}");
        pos += n as u64;
    }
}

#[test]
fn a_gap_is_not_there() {
    let t = Instant::now();
    let (mut s, a) = skipped(t);
    bring(&mut s, &a, PLACE, a.end);
    assert!(s.resident(PLACE, a.end - PLACE));
    assert!(!s.resident(PLACE - 1, 2));
    assert!(!s.resident(PLACE - 1, 1));
    // A page of the index that reaches into the cell needs what is before its data.
    s.hint(WillRead {
        offset: PLACE - 500,
        len: 1000,
        priority: HintPriority::Now,
    });
    assert_eq!(s.announced.next(), Some((PLACE - 500, PLACE, true)));
    // A landing there is a new place.
    s.hint(Landing {
        offset: PLACE - 1000,
        len: 100,
    });
    assert_eq!(s.target, Some((PLACE - 1000, 100)));
}

#[test]
fn a_cell_with_a_gap_counts_with_what_it_has() {
    let (_listener, p, _c) = opened(CELL);
    let mut s = p.lock();
    s.cursor(PLACE);
    let a = Asked::new(PLACE, PLACE - INSIDE + CELL);
    s.reserve(a.start, a.end);
    bring(&mut s, &a, a.start, a.start + 1000);
    assert_eq!(
        s.cells[&(PLACE / CELL)].data.capacity() as u64,
        CELL - INSIDE
    );
    let counts = |s: &mut State, at| {
        s.cursor(at);
        s.advance();
        p.count(s);
        let stats = &p.file.stats;
        (
            stats.cached_bytes.load(Relaxed),
            stats.buffered_bytes.load(Relaxed),
        )
    };
    assert_eq!(counts(&mut s, PLACE), (0, 1000));
    assert_eq!(counts(&mut s, PLACE + 300), (300, 700));
}
