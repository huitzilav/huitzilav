// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{HintPriority::*, TransportHint, TransportHint::*};

pub(super) fn page(offset: u64, len: u64) -> TransportHint {
    WillRead {
        offset,
        len,
        priority: Now,
    }
}

#[test]
fn ten_pages_before_refill() {
    let t = Instant::now();
    let mut s = ready(t);
    for n in 0..10 {
        s.hint(page((32 + n) * CELL + 37, 16384));
    }
    for n in 0..10 {
        let a = s.next(t).unwrap();
        assert_eq!((a.start, a.end - a.start), ((32 + n) * CELL + 37, 16384));
        assert_eq!(a.index, Some(Index::Page));
        s.queue(a.line, a.request());
    }
    assert!(s.lines.iter().all(|l| !l.asked.is_empty()));
    assert!(s.cells.is_empty());
    let a = s.lines[0].asked[0];
    s.deliver(&a, a.start, &[9; 16384]);
    let mut out = [0; 8];
    assert_eq!(s.announced.copy(a.end - 3, &mut out), Some(3));
    assert_eq!(&out[..3], &[9; 3]);
    assert_eq!((s.runs.len(), s.runs[0].pos, s.read), (1, 0, 0));
}

/// The first long answer has just begun, so a page behind it would come after several round trips.
#[test]
fn a_page_waits_for_a_connection_that_is_free_soon() {
    let t = Instant::now();
    for (cells, waits) in [(1, true), (5, false)] {
        let opened = || {
            let mut s = ready(t);
            s.queue(0, Asked::new(0, 10 * CELL));
            (s.lines[0].received, s.lines[0].flying) = (cells * CELL, (10 - cells) * CELL);
            s.queue(1, Asked::end(256 << 10));
            s.queue(2, Asked::spare());
            (s.lines[1].online, s.lines[2].online) = (false, false);
            s.hint(page(100 << 20, 16384));
            s
        };
        let mut s = opened();
        if !waits {
            assert_eq!(s.next(t).unwrap().line, 0);
            continue;
        }
        assert_eq!(s.next(t), None);
        let limit = s.wake.unwrap();
        assert!(limit < t + 2 * s.speed.round);
        // It may never answer.
        assert_eq!(s.next(limit).unwrap().line, 0);
        s.lines[2].flying = 0;
        assert!(s.completed(2, t));
        assert_eq!(s.next(t).unwrap().line, 2);
    }
}

#[test]
fn landing_like_a_read() {
    let t = Instant::now();
    let mut s = ready(t);
    let mut read = ready(t);
    let offset = (20 << 20) + 15;
    s.hint(page(2 << 20, 100));
    read.hint(page(2 << 20, 100));
    s.hint(Landing { offset, len: 200 });
    s.hint(page(offset, 200));
    // The film there is of no use before the page.
    for s in [&mut s, &mut read] {
        let a = s.next(t).unwrap();
        assert_eq!(a.start, 2 << 20);
        s.queue(a.line, a.request());
    }
    read.cursor(offset);
    read.demand = Some((offset, 200));
    let a = s.next(t).unwrap();
    assert_eq!(Some(&a), read.next(t).as_ref());
    s.queue(a.line, a.request());
    assert!(s.target.is_none());
}

#[test]
fn film_data_waits_while_the_index_is_read() {
    let t = Instant::now();
    let mut s = ready(t);
    s.hint(page(20 << 20, 100));
    let a = s.next(t).unwrap();
    s.queue(a.line, a.request());
    assert_eq!(s.next(t), None);
    s.deliver(&a.request(), a.start, &[1; 100]);
    // The next page may follow at once.
    assert_eq!(s.next(t), None);
    let later = s.wake.unwrap();
    assert!(s.next(later).unwrap().index.is_none());
}

/// It is known where the reader goes on before all of the index is there.
#[test]
fn the_film_follows_a_landing_while_the_index_is_read() {
    let t = Instant::now();
    let mut s = ready(t);
    s.hint(page(20 << 20, 100));
    let a = s.next(t).unwrap();
    s.queue(a.line, a.request());
    let at = 40 << 20;
    s.hint(Landing {
        offset: at,
        len: 200,
    });
    let mut end = at;
    for _ in 0..2 {
        // Another cursor stands where the index is read through film cells.
        s.runs.iter_mut().for_each(|r| r.active = true);
        let a = s.next(t).unwrap();
        assert_eq!((a.start, a.index), (end, None));
        end = a.end;
        s.queue(a.line, a.request());
    }
}

/// An app that sets up its decoder reads nothing for a while.
#[test]
fn a_landing_brings_all_of_its_length() {
    let t = Instant::now();
    for (hint, wanted) in [(200, FIRST), (3 << 20, 3 << 20), (3 << 40, 8 << 20)] {
        let mut s = ready(t);
        s.ahead = 8 << 20;
        let at = 40 << 20;
        s.hint(Landing {
            offset: at,
            len: hint,
        });
        // Every answer is there at once.
        while let Some(a) = s.next(t) {
            s.queue(a.line, a.request());
            s.store(a.start, &vec![0; (a.end - a.start) as usize]);
            s.lines[a.line].asked.clear();
            s.lines[a.line].flying = 0;
        }
        let end = s.missing(at, u64::MAX, u64::MAX).unwrap().0;
        assert_eq!(end - at, wanted, "{hint}");
    }
}

#[test]
fn keep_only_with_stock() {
    let t = Instant::now();
    let mut s = ready(t);
    s.hint(Keep {
        offset: 20 << 20,
        len: 3 << 20,
    });
    s.reserve(0, 4 << 20);
    s.store(0, &vec![0; (4 << 20) - 1]);
    s.stock(t);
    assert!(s.background(0, t).is_none());
    s.store((4 << 20) - 1, &[1]);
    s.stock(t);
    let a = s.background(0, t).unwrap();
    assert_eq!(a.start, 20 << 20);
    assert!((CELL..=1 << 20).contains(&(a.end - a.start)));
    let req = a.request();
    s.queue(0, req);
    assert!(s.background(1, t).is_none());
    s.deliver(&req, a.start, &vec![1; (a.end - a.start) as usize]);
    s.consumed(0, 1, 1);
    assert!(s.background(1, t).is_none());
}

#[test]
fn gaps_coverage_loss_and_seek() {
    let t = Instant::now();
    let mut s = ready(t);
    let base = 32 * CELL;
    s.reserve(base + CELL, base + 2 * CELL);
    s.hint(page(base + 10, 12));
    s.hint(page(base + 200, 12));
    s.hint(page(base + CELL - 7, CELL + 10));
    let a = s.next(t).unwrap();
    assert_eq!((a.start, a.end), (base + 10, base + 212));
    s.queue(a.line, a.request());
    s.deliver(&a.request(), a.start, &[4; 14]);
    s.lost(a.line);
    let b = s.next(t).unwrap();
    assert_eq!((b.start, b.end), (base + 200, base + 212));
    s.queue(b.line, b.request());
    assert_eq!(s.next(t).unwrap().start, base + CELL - 7);
    s.hint(SeekTarget { offset: 0, len: 0 });
    assert_eq!(s.announced.copy(base + 200, &mut [0]), Some(0));
    assert_eq!(s.announced.copy(base + CELL - 7, &mut [0]), None);
    assert!(s.resident(base + 10, 12));
    assert!(!s.resident(base + 10, 13));
}

#[test]
fn a_look_takes_what_is_there_and_changes_nothing() {
    let t = Instant::now();
    let mut s = ready(t);
    let base = 32 * CELL;
    s.reserve(base, base + CELL);
    s.store(base, &[1; CELL as usize]);
    s.hint(page(base + CELL, 100));
    let a = s.next(t).unwrap();
    s.queue(a.line, a.request());
    s.deliver(&a.request(), a.start, &[2; 60]);
    let before = (s.announced.busy(t), s.clock, s.next(t).map(|a| a.start));
    let mut out = [0; 200];
    // From the film into an announced page, up to where that one has come.
    assert_eq!(s.peek(base + CELL - 50, &mut out), 110);
    assert_eq!((&out[..50], &out[50..110]), (&[1; 50][..], &[2; 60][..]));
    assert_eq!(out[110..], [0; 90]);
    assert!(s.resident(base + CELL - 50, 110) && !s.resident(base + CELL - 50, 111));
    for nothing in [base - 1, base + CELL + 60, s.size, u64::MAX] {
        assert_eq!(s.peek(nothing, &mut out), 0, "{nothing}");
    }
    assert_eq!(s.peek(base, &mut []), 0);
    assert_eq!(
        before,
        (s.announced.busy(t), s.clock, s.next(t).map(|a| a.start))
    );
}

#[test]
fn limits_and_eviction() {
    let t = Instant::now();
    let mut s = ready(t);
    for n in 1..=4 {
        let start = n << 20;
        s.hint(page(start, 1 << 20));
        while let Some(a) = s.next(t).filter(|a| a.index.is_some()) {
            let a = a.request();
            s.announced.sent(&a);
            s.deliver(&a, a.start, &vec![0; (a.end - a.start) as usize]);
        }
        assert!(s.resident(start, 1 << 20));
    }
    let (mut at, mut out) = (1 << 20, vec![0; 1 << 20]);
    while at < 2 << 20 {
        at += s.announced.copy(at, &mut out).unwrap() as u64;
    }
    s.hint(page(6 << 20, 16384));
    assert!(s.resident(1 << 20, 1));
    assert!(!s.resident(2 << 20, 1));
    s.hint(Keep {
        offset: 12 << 20,
        len: u64::MAX,
    });
    s.announced.check();
    assert_eq!(s.announced.kept[0].end, 44 << 20);
}

#[test]
fn soon_waits_behind_now() {
    let t = Instant::now();
    let mut s = ready(t);
    for offset in [1 << 20, 20 << 20, 21 << 20] {
        s.hint(WillRead {
            offset,
            len: 100,
            priority: Soon,
        });
    }
    s.hint(page(22 << 20, 100));
    for offset in [22 << 20, 20 << 20] {
        let a = s.next(t).unwrap();
        assert_eq!(a.start, offset);
        s.queue(a.line, a.request());
    }
    assert!(s.next(t).is_none_or(|a| a.index.is_none()));
}

/// A demuxer that reads in blocks is already past the start of the cluster it announces.
#[test]
fn the_film_being_read_is_no_page() {
    let t = Instant::now();
    let at = (20 << 20) + 5;
    for len in [300 << 10, 3 << 20, 40 << 20] {
        let mut s = ready(t);
        s.cursor(at + 8192);
        s.hint(WillRead {
            offset: at,
            len,
            priority: Soon,
        });
        assert!(s.next(t).unwrap().index.is_none(), "{len}");
        // What is behind the cursor and over is not the film being read.
        s.hint(WillRead {
            offset: at - 100,
            len: 100,
            priority: Soon,
        });
        let a = s.next(t).unwrap();
        assert_eq!((a.start, a.end), (at - 100, at), "{len}");
    }
}

#[test]
fn a_waiting_read_hurries_its_page() {
    let t = Instant::now();
    let mut s = ready(t);
    for offset in [20 << 20, 21 << 20, 22 << 20] {
        s.hint(WillRead {
            offset,
            len: 100,
            priority: Soon,
        });
    }
    let a = s.next(t).unwrap();
    s.queue(a.line, a.request());
    assert_eq!(s.announced.copy(22 << 20, &mut [0]), Some(0));
    assert_eq!(s.next(t).unwrap().start, 22 << 20);
}

#[test]
fn a_failed_page_gets_one_more_try() {
    let t = Instant::now();
    let mut s = ready(t);
    s.hint(page(20 << 20, 100));
    for left in [Some(0), None] {
        let a = s.next(t).unwrap();
        assert_eq!(a.index, Some(Index::Page));
        s.announced.sent(&a.request());
        s.announced.release(&a.request(), true, t);
        assert_eq!(s.announced.copy(20 << 20, &mut [0]), left);
    }
}

#[test]
fn page_reads_leave_the_cursor_alone() {
    let (_listener, p, _c) = opened(CELL);
    let at = 17 * CELL;
    let mut s = p.lock();
    s.hint(page(at, 20));
    let a = s.next(Instant::now()).unwrap();
    s.queue(a.line, a.request());
    s.deliver(&a.request(), at, &[5; 20]);
    drop(s);
    assert_eq!(p.read(at + 17, &mut [0; 5]), Ok(3));
    let s = p.lock();
    assert_eq!((s.runs.len(), s.runs[0].pos, s.read), (1, 0, 0));
    assert!(s.demand.is_none());
}

#[test]
fn kept_prefix_survives_seek_and_retries() {
    let mut t = Instant::now();
    let mut s = ready(t);
    s.ahead = 2 * CELL;
    s.reserve(0, CELL);
    s.store(0, &vec![0; CELL as usize]);
    s.stock(t);
    let offset = 4 * CELL;
    s.hint(Keep {
        offset,
        len: 2 * CELL,
    });
    for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
        let a = s.background(1, t).unwrap().request();
        s.announced.sent(&a);
        s.announced.release(&a, true, t);
        t += Duration::from_secs(seconds);
        assert!(s.background(1, t - Duration::from_millis(1)).is_none());
    }
    let a = s.background(1, t).unwrap().request();
    s.announced.sent(&a);
    s.deliver(&a, offset, &[3; 200]);
    s.hint(SeekTarget { offset: 0, len: 0 });
    assert!(s.resident(offset, 200));
    assert!(!s.resident(offset, 201));
    s.hint(page(offset + 100, 100));
    assert!(s.announced.next().is_none());
}

#[test]
fn a_page_does_not_wait_for_a_background_request() {
    let t = Instant::now();
    for announced in [true, false] {
        let mut s = ready(t);
        s.reserve(0, 4 << 20);
        s.store(0, &vec![0; 4 << 20]);
        s.stock(t);
        let offset = 20 << 20;
        s.hint(Keep {
            offset,
            len: 1 << 20,
        });
        let a = s.background(0, t).unwrap();
        s.queue(a.line, a.request());
        s.deliver(&a.request(), offset, &[1; 100]);
        // The rest can take seconds on a connection that is not warm yet.
        let at = offset + 1000;
        if announced {
            s.hint(page(at, 50));
        } else {
            s.announced.prepare_read(at, 50);
        }
        let b = s.next(t).unwrap();
        assert_eq!(b.index, Some(Index::Page));
        assert_eq!((b.start, b.end), (at, at + 50));
        assert_ne!(b.line, a.line);
        s.queue(b.line, b.request());
        s.deliver(&b.request(), at, &[2; 50]);
        assert_eq!(s.announced.copy(at, &mut [0; 60]), Some(50));
        s.deliver(&a.request(), offset + 100, &[1; 2000]);
        assert_eq!(s.announced.copy(at, &mut [0; 60]), Some(60));
        s.announced.check();
    }
}

#[test]
fn a_page_and_the_background_can_ask_for_the_same() {
    let t = Instant::now();
    let mut s = ready(t);
    s.reserve(0, 4 << 20);
    s.store(0, &vec![0; 4 << 20]);
    s.stock(t);
    let offset = 20 << 20;
    s.hint(Keep { offset, len: CELL });
    let a = s.background(0, t).unwrap();
    s.queue(a.line, a.request());
    s.hint(page(offset, CELL));
    let b = s.next(t).unwrap();
    assert_eq!((b.start, b.end), (a.start, a.end));
    s.queue(b.line, b.request());
    s.deliver(&b.request(), offset, &[2; 100]);
    // The page goes on when the other request is lost.
    s.lost(a.line);
    assert!(s.announced.next().is_none());
    s.deliver(&b.request(), offset + 100, &[2; 100]);
    assert_eq!(s.announced.copy(offset, &mut [0; 300]), Some(200));
    s.announced.check();
}

#[test]
fn only_announcements_are_idle() {
    let t = Instant::now();
    let mut s = ready(t);
    s.hint(page(20 << 20, 1 << 20));
    let a = s.next(t).unwrap();
    s.queue(a.line, a.request());
    s.lines[a.line].begun = true;
    s.next(t);
    assert!(s.speed.idle);
}

/// Most reads bring a few hundred bytes of sound.
#[cfg(feature = "http2")]
#[test]
fn reads_inside_a_cell_wake_nobody() {
    let (_listener, p, _c) = opened(CELL);
    p.dispatcher.set(std::thread::current()).unwrap();
    let mut s = p.lock();
    s.reserve(0, 3 * CELL);
    s.store(0, &vec![0; 3 * CELL as usize]);
    drop(s);
    let woken = || {
        // A wake-up from the read is already there. Windows can end a wait a little early.
        let (t, wait) = (Instant::now(), Duration::from_millis(100));
        std::thread::park_timeout(wait);
        t.elapsed() < wait / 2
    };
    let mut at = CELL + 10;
    for (n, wakes) in [(5, true), (300, false), (CELL, true), (300, false)] {
        assert_eq!(p.read(at, &mut vec![0; n as usize]), Ok(n as usize));
        assert_eq!(woken(), wakes, "{n} bytes at {at}");
        at += n;
    }
    // Back at an earlier place.
    p.read(CELL + 20, &mut [0; 5]).unwrap();
    assert!(woken());
}

#[test]
fn reading_a_cold_kept_range_needs_no_film_stock() {
    let (_listener, p, _c) = opened(CELL);
    let offset = 64 * CELL;
    p.hint(Keep {
        offset,
        len: 3 * CELL,
    });
    let reader = p.clone();
    let task = std::thread::spawn(move || reader.read(offset + 5, &mut [0; 123]));
    let s = p.lock();
    let (mut s, timeout) = p
        .work
        .wait_timeout_while(s, Duration::from_secs(2), |s| {
            s.demand.is_none() && s.announced.waiting.is_none()
        })
        .unwrap();
    assert!(!timeout.timed_out());
    let ask = s.next(Instant::now()).unwrap();
    let req = ask.request();
    s.queue(ask.line, req);
    s.deliver(&req, ask.start, &vec![1; (ask.end - ask.start) as usize]);
    p.notify_both();
    drop(s);
    assert_eq!(task.join().unwrap(), Ok(123));
    assert_eq!(ask.index, Some(Index::Page));
    assert_eq!(p.lock().runs[0].pos, 0);
}

/// HTTP-D99. The first MiB of an index of 3 MiB is coming, and its first part has said where the next ones are.
fn short_index(per_round_trip: u64, t: Instant) -> State {
    let mut s = ready(t);
    s.queue(0, Asked::new(0, 1 << 20));
    s.reserve(0, 1 << 20);
    s.speed.arrived(0, per_round_trip, t);
    s.hint(Keep {
        offset: CELL,
        len: (3 << 20) - CELL,
    });
    s
}

#[test]
fn the_rest_of_a_short_index_comes_beside_its_parts() {
    let t = Instant::now();
    let mut s = short_index(1 << 20, t);
    s.hint(page(2 << 20, 16384));
    let mut asked = vec![];
    while let Some(a) = s.next(t) {
        asked.push((a.start, a.end, a.index));
        s.queue(a.line, a.request());
        s.announced.check();
    }
    // The part first, because nothing else says where the reader goes on. What is coming already is left out.
    let part = (2 << 20, (2 << 20) + 16384, Some(Index::Page));
    let rest = |n: u64| (n << 20, (n + 1) << 20, Some(Index::Keep));
    assert_eq!(asked, [part, rest(1), rest(2)]);
}

#[test]
fn the_rest_of_an_index_waits_for_the_film() {
    let t = Instant::now();
    let answers = |s: &mut State| s.next(t).map(|a| a.index);
    // More than comes while the reader goes from part to part.
    let mut s = short_index(CELL, t);
    s.hint(page(2 << 20, 16384));
    let a = s.next(t).unwrap();
    s.queue(a.line, a.request());
    assert_eq!(answers(&mut s), None);
    // Nobody is going through the index.
    let mut s = short_index(1 << 20, t);
    assert_ne!(answers(&mut s), Some(Some(Index::Keep)));
    // It has nothing to do with what the reader is at.
    let mut s = ready(t);
    s.speed.arrived(0, 1 << 20, t);
    s.hint(Keep {
        offset: 40 << 20,
        len: CELL,
    });
    s.hint(page(2 << 20, 16384));
    let a = s.next(t).unwrap();
    s.queue(a.line, a.request());
    assert_eq!(answers(&mut s), None);
}

#[test]
fn a_failed_rest_of_an_index_is_not_asked_for_at_once_again() {
    let t = Instant::now();
    let mut s = short_index(1 << 20, t);
    s.hint(page(2 << 20, 16384));
    let part = s.next(t).unwrap();
    s.queue(part.line, part.request());
    let rest = s.next(t).unwrap();
    assert_eq!(rest.index, Some(Index::Keep));
    s.announced.sent(&rest.request());
    s.announced.release(&rest.request(), true, t);
    assert_eq!(s.rest_of_index(t), None);
    assert!(s.rest_of_index(t + Duration::from_secs(1)).is_some());
}
