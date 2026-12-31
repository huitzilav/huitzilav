// SPDX-License-Identifier: MPL-2.0
//! HTTP-D94.
use super::*;

/// A reader at 6 MiB with 4 MiB behind it and 8 MiB ahead. The next cell is on its way.
fn playing(now: Instant) -> (State, u64) {
    let mut s = ready(now);
    let (start, end) = (2 << 20, 14 << 20);
    s.cursor(6 << 20);
    s.reserve(start, end + CELL);
    for at in (start..end).step_by(CELL as usize) {
        s.store(at, &vec![(at / CELL) as u8; CELL as usize]);
    }
    s.stock(now);
    assert_eq!((held(&s), s.ahead), (8 << 20, 16 << 20));
    (s, end)
}
fn held(s: &State) -> u64 {
    s.runs.iter().find(|r| r.active).unwrap().held()
}
fn arrives(s: &mut State, at: u64) {
    s.store(at, &vec![7; CELL as usize]);
    let mut out = [0; 100];
    assert_eq!((s.copy(at, &mut out), out), (100, [7; 100]));
}

#[test]
fn a_refused_block_costs_what_was_read_already() {
    let (mut s, next) = playing(Instant::now());
    s.shortage.deny = 1;
    arrives(&mut s, next);
    s.stock(Instant::now());
    assert_eq!(held(&s), (8 << 20) + CELL);
    assert!(!s.has_cell((6 << 20) - 1));
    // Half of what was there.
    assert_eq!(s.ahead, (12 << 20) / 2 + CELL / 2);
}

#[test]
fn with_nothing_to_give_back_the_farthest_block_makes_room() {
    let (mut s, next) = playing(Instant::now());
    s.shortage.deny = 2;
    arrives(&mut s, next);
    assert!(!s.has_cell(next - CELL) && s.has_cell(next - 2 * CELL));
    // It is asked for again once the reader gets there.
    s.stock(Instant::now());
    assert_eq!(held(&s), (8 << 20) - CELL);
    assert_eq!(
        s.missing(6 << 20, 14 << 20, CELL),
        Some((next - CELL, next))
    );
}

#[test]
fn what_is_needed_next_stays() {
    let mut s = ready(Instant::now());
    let at = 8 << 20;
    s.cursor(at);
    s.reserve(at, at + 3 * CELL);
    for k in 0..3 {
        // Nothing can be given up yet, so the block has to come from the system.
        s.shortage.deny = 2;
        s.store(at + k * CELL, &vec![k as u8; CELL as usize]);
    }
    assert!((0..3).all(|k| s.resident(at + k * CELL, CELL)));
}

#[test]
fn the_buffer_grows_back() {
    let t = Instant::now();
    let (mut s, next) = playing(t);
    s.shortage.deny = 1;
    arrives(&mut s, next);
    let short = s.ahead;
    let later = |seconds| t + Duration::from_secs(seconds);
    s.stock(later(9));
    assert_eq!(s.ahead, short);
    s.stock(later(10));
    assert_eq!(s.ahead, 2 * short);
    s.stock(later(15));
    assert_eq!(s.ahead, 2 * short);
    s.stock(later(20));
    assert_eq!(s.ahead, 16 << 20);
    s.stock(later(60));
    assert_eq!(s.ahead, 16 << 20);
    // A new setting counts at once.
    s.shortage.deny = 1;
    s.reserve(next + CELL, next + 2 * CELL);
    arrives(&mut s, next + CELL);
    s.resize(32 << 20);
    s.stock(later(100));
    assert_eq!(s.ahead, 32 << 20);
}

#[test]
fn a_host_may_keep_less_of_what_was_read() {
    // Outside of the bounds the nearest one counts.
    for (wanted, history) in [(0, 1 << 20), (4 << 20, 4 << 20), (u32::MAX, 16 << 20)] {
        let mut s = ready(Instant::now());
        s.keep(wanted);
        for at in (0..64 << 20).step_by(CELL as usize) {
            s.cursor(at);
            s.reserve(at, at + CELL);
            s.store(at, &vec![1; CELL as usize]);
            s.trim();
            assert!(s.cells.len() as u64 * CELL <= s.ahead + history);
        }
        // Without anything ahead its share is free for what was read.
        let (end, kept) = (64 << 20, s.ahead + history - PINNED * CELL);
        assert!(s.resident(end - kept, kept));
        assert!(!s.has_cell(end - kept - CELL));
        // With everything ahead only the history stays.
        s.reserve(end, end + s.ahead);
        for at in (end..end + s.ahead).step_by(CELL as usize) {
            s.store(at, &vec![2; CELL as usize]);
        }
        s.cursor(end);
        s.trim();
        assert!(s.resident(end, s.ahead));
        assert!(s.cells.len() as u64 * CELL <= s.ahead + history);
        assert!(s.has_cell(end - CELL));
    }
}

/// The system has 20 MiB for a film that could have 64 MiB, for its whole length.
#[test]
fn a_shortage_that_stays() {
    let mut t = Instant::now();
    let mut s = ready(t);
    (s.size, s.ahead) = (4 << 30, 64 << 20);
    let (mut refused, mut least) = (0, u64::MAX);
    for at in (0..1 << 30).step_by(CELL as usize) {
        let i = s.cursor(at);
        t += Duration::from_millis(5);
        s.stock(t);
        s.trim();
        // Twice as fast as the reader.
        for _ in 0..2 {
            let from = s.runs[i].front * CELL;
            if from >= at + s.ahead {
                break;
            }
            let there = s.cells.values().filter(|c| c.data.capacity() > 0).count();
            s.shortage.deny = u32::from(there >= 320);
            refused += s.shortage.deny;
            s.reserve(from, from + CELL);
            s.store(from, &vec![1; CELL as usize]);
            s.advance();
        }
        if at >= 32 << 20 {
            least = least.min(s.runs[i].held());
        }
        s.consumed(i, at + CELL, CELL);
    }
    // 82 seconds: once at first, and again when it has tried to grow back.
    assert!(refused <= 8, "{refused}");
    assert!(least >= 6 << 20, "{least}");
}

#[test]
fn evicted_blocks_are_reused_and_dropped_on_shortage() {
    let (mut s, next) = playing(Instant::now());
    let cap = s.cells.len() - 4;
    s.make_room(cap);
    assert_eq!(s.spare.len(), 4);

    // Reusing a pooled block does not ask the allocator for new memory.
    s.shortage.deny = 1;
    let ptr = s.spare.last().unwrap().as_ptr();
    let reused = s.block(CELL as usize);
    assert_eq!(reused.as_ptr(), ptr);
    assert_eq!(reused.capacity(), CELL as usize);
    assert!(reused.is_empty());
    assert_eq!(s.shortage.deny, 1);
    assert_eq!(s.spare.len(), 3);

    // Shortage eviction drops pooled blocks instead of holding onto them.
    s.make_room(0);
    assert!(s.spare.is_empty());
    let _ = next;
}
