// SPDX-License-Identifier: MPL-2.0
use super::receive::input;
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
fn ready(now: Instant) -> State {
    let mut s = State::new(
        128 << 20,
        16 << 20,
        Profile::default(),
        Duration::from_millis(10),
        now,
    );
    for l in &mut s.lines {
        l.online = true;
    }
    s
}
fn ask(s: &mut State, t: Instant) -> usize {
    let Ask {
        line: i,
        start,
        end,
        ..
    } = s.next(t).unwrap();
    s.queue(
        i,
        Asked {
            start,
            end,
            origin: start,
            sent: t,
            alone: s.lines[i].asked.is_empty(),
            spare: false,
            suffix: false,
            early: false,
            extra: false,
            index: None,
            generation: 0,
            before: 0,
        },
    );
    i
}
#[test]
fn quick_window() {
    let t = Instant::now();
    let mut s = ready(t);
    let i = ask(&mut s, t);
    assert_eq!(ask(&mut s, t), i);
    assert!(s.next(t).is_none());
    s.arrived(i, 512 << 10, t + s.speed.round);
    assert!(s.next(t + s.speed.round).is_some());
}
#[test]
fn one_that_rests_is_asked_whether_the_line_is_full() {
    for full in [true, false] {
        let start = Instant::now();
        let mut t = start;
        let mut s = ready(t);
        let round = s.speed.round;
        let k = ask(&mut s, t);
        // The reader waits for every byte.
        let (mut other, mut got) = (None, 0);
        while other.is_none() {
            t += round;
            assert!(t < start + Duration::from_secs(2));
            let a = *s.lines[k].asked.front().unwrap();
            if got == 0 {
                s.answered(k, &a, t);
            }
            s.lines[k].flying -= CELL;
            s.arrived(k, CELL, t);
            got += CELL;
            if got == a.end - a.start {
                s.lines[k].asked.pop_front();
                got = 0;
            }
            s.runs[0].pos += CELL;
            while let Some(a) = s.next(t) {
                let mut asked = Asked::new(a.start, a.end);
                (asked.spare, asked.sent) = (a.probe, t);
                s.queue(a.line, asked);
                if a.probe {
                    assert_ne!(a.line, k);
                    // The byte before the one it waits for.
                    assert_eq!((a.start + 1, a.end), (s.runs[0].pos, s.runs[0].pos));
                    other = Some((a.line, asked));
                } else {
                    assert_eq!(a.line, k);
                }
            }
        }
        let (line, asked) = other.unwrap();
        let took = if full { 2 * round } else { round };
        s.answered(line, &asked, asked.sent + took);
        assert_eq!(s.speed.width, if full { 1 } else { BASE });
    }
}
#[test]
fn a_slow_first_answer_is_checked_again() {
    // The first answer takes 50 ms instead of 10. The one that warms a connection was asked for
    // 10 ms later and takes so long, then perhaps one more, and then the server counts as slow.
    let ms = Duration::from_millis;
    for (warm, again, slow) in [
        (10, None, false),
        (40, Some(10), false),
        (40, Some(48), true),
        (50, None, true),
    ] {
        let start = Instant::now();
        let mut s = ready(start);
        let k = ask(&mut s, start);
        ask(&mut s, start);
        let spare = Asked {
            early: true,
            sent: start + ms(10),
            ..Asked::spare()
        };
        let other = (k + 1) % BASE;
        s.queue(other, spare);
        let a = *s.lines[k].asked.front().unwrap();
        s.answered(k, &a, start + ms(50));
        s.arrived(k, CELL, start + ms(50));
        let t = spare.sent + ms(warm);
        s.answered(other, &spare, t);
        s.lines[other].asked.clear();
        s.lines[other].begun = false;
        let mut probes = Vec::new();
        while let Some(a) = s.next(t) {
            let mut asked = Asked::new(a.start, a.end);
            (asked.spare, asked.sent) = (a.probe, t);
            s.queue(a.line, asked);
            if a.probe {
                probes.push((a.line, asked));
            }
        }
        assert_eq!(probes.len(), usize::from(again.is_some()));
        if let Some(took) = again {
            let (line, asked) = probes[0];
            assert_ne!(line, k);
            assert_eq!((asked.start % CELL, asked.end - asked.start), (0, 1));
            assert!(s.slow());
            s.answered(line, &asked, t + ms(took));
        }
        assert_eq!(s.slow(), slow);
    }
}
/// A server that takes 100 ms for each request, and brings so much on one connection each time.
fn slow(t: &mut Instant, bytes: u64) -> State {
    let mut s = ready(*t);
    let round = Duration::from_millis(110);
    s.speed.answer(*t, round, round, 0);
    for _ in 0..12 {
        *t += round;
        s.speed.tick(*t, [true; speed::LINKS]);
        s.arrived(0, bytes, *t);
    }
    s
}
#[test]
fn turns_and_growth() {
    let mut t = Instant::now();
    let mut s = slow(&mut t, 32 << 10);
    let i = ask(&mut s, t);
    // The next turn begins when only one round trip remains.
    assert!(s.next(t).is_none());
    s.runs[0].consumed = CELL;
    (s.lines[i].begun, s.lines[i].flying) = (true, 128 << 10);
    let j = ask(&mut s, t);
    assert_ne!(i, j);
    assert!(s.next(t).is_none());
}
#[test]
fn long_requests_last_a_second_at_most() {
    // What is read without a skip asks for more and more, up to what comes in a second.
    for (bytes, len) in [
        (64 << 10, 2 << 20),
        (512 << 10, 4_766_254),
        (2 << 20, 16 << 20),
    ] {
        let mut t = Instant::now();
        let mut s = slow(&mut t, bytes);
        s.runs[0].consumed = 8 << 20;
        let a = s.next(t).unwrap();
        assert_eq!(a.end - a.start, u64::next_multiple_of(len, CELL));
    }
}
/// Everything up to here can be read without waiting.
fn in_hand(s: &mut State, bytes: u64) {
    s.reserve(0, bytes);
    for cell in s.cells.values_mut() {
        cell.flying = false;
    }
}
#[test]
fn connections_take_turns_while_there_is_time() {
    // 26 MB/s while something comes: no more than 150 ms of it, and at least two for the rest.
    for (held, lengths) in [(5, [3_932_160, 3_801_088]), (14, [1 << 20, 1 << 20])] {
        let mut t = Instant::now();
        let mut s = slow(&mut t, 256 << 10);
        s.runs[0].consumed = 8 << 20;
        in_hand(&mut s, held << 20);
        let i = ask(&mut s, t);
        let first = s.lines[i].flying;
        (s.lines[i].begun, s.lines[i].flying) = (true, 700_000);
        assert!(s.next(t).is_none());
        // The next one gets there shortly before the last byte leaves.
        s.lines[i].flying = 600_000;
        let j = ask(&mut s, t);
        assert_ne!(i, j);
        assert_eq!([first, s.lines[j].flying], lengths);
        assert!(s.next(t).is_none());
    }
}
#[test]
fn a_short_answer_is_followed_before_it_begins() {
    // With enough in hand the next request gets there 15 ms before the first answer ends there,
    // after 100 ms and what sending takes. Else the next answer gets here right after the first.
    for (held, wait) in [(14 << 20, 85), (0, 0)] {
        let mut t = Instant::now();
        // A MiB takes 10 ms.
        let mut s = slow(&mut t, 1 << 20);
        s.runs[0].consumed = 8 << 20;
        in_hand(&mut s, held);
        let i = ask(&mut s, t);
        let sends = (s.lines[i].flying as f64 / (1 << 20) as f64) * 10.0;
        let mut due = t;
        while s.next(due).is_none() {
            due = s.wake.unwrap();
        }
        assert!(((due - t).as_secs_f64() * 1e3 - sends - f64::from(wait)).abs() < 0.1);
        assert!(s.next(due - Duration::from_millis(1)).is_none());
        assert_ne!(ask(&mut s, due), i);
        assert!(s.next(due).is_none());
        assert_eq!(s.wake, None);
    }
}
#[test]
fn a_stock_that_sinks_ends_the_rest() {
    let mut t = Instant::now();
    let mut s = slow(&mut t, 256 << 10);
    s.runs[0].consumed = 8 << 20;
    in_hand(&mut s, 12 << 20);
    let i = ask(&mut s, t);
    (s.lines[i].begun, s.lines[i].flying) = (true, 1 << 20);
    assert!(s.next(t).is_none());
    s.runs[0].pos += 3 << 20;
    assert!(s.next(t).is_none());
    s.runs[0].pos += 1;
    assert_ne!(ask(&mut s, t), i);
}
#[test]
fn a_skip_on_a_slow_server_asks_for_much_at_once() {
    // Except when the place before was left at once. Then it is what comes in 110 ms.
    for (bytes, ahead, read, len) in [
        (32 << 10, 16 << 20, None, 4 << 20),
        (32 << 10, 16 << 20, Some(1 << 20), 4 << 20),
        (32 << 10, 16 << 20, Some((1 << 20) - 1), 1 << 20),
        (200 << 10, 16 << 20, Some(CELL), 2_252_800),
        (2 << 20, 16 << 20, Some(CELL), 4 << 20),
        (2 << 20, 2 << 20, None, 2 << 20),
    ] {
        let mut t = Instant::now();
        let mut s = slow(&mut t, bytes);
        s.ahead = ahead;
        if let Some(n) = read {
            let i = s.cursor(32 << 20);
            s.demand = Some((32 << 20, CELL));
            assert_eq!(ask(&mut s, t), 0);
            s.consumed(i, (32 << 20) + n, n);
        }
        s.cursor(64 << 20);
        s.demand = Some((64 << 20, CELL));
        let a = s.next(t).unwrap();
        let end = (64 << 20) + u64::next_multiple_of(len, CELL);
        assert_eq!((a.start, a.end), (64 << 20, end));
    }
}
#[test]
fn queued_answers_do_not_hide_the_server_time() {
    let mut t = Instant::now();
    let mut s = slow(&mut t, 512 << 10);
    let think = Duration::from_millis(100);
    assert_eq!(s.think(), think);
    // The second one was ready before the first had arrived.
    s.lines[0].ended = Some(t);
    let mut a = Asked::new(0, CELL);
    a.sent = t - Duration::from_millis(200);
    s.answered(0, &a, t);
    assert_eq!(s.thinks.back(), Some(&Duration::ZERO));
    assert_eq!(s.think(), think);
    // A faster answer to a request of its own shows that the server is faster now.
    let quick = Duration::from_millis(30);
    s.speed.answer(t, quick, quick, 0);
    assert_eq!(s.think(), Duration::from_millis(20));
}
#[test]
fn skip_gives_up_what_would_take_seconds() {
    // 5 MB in a burst, 0.5 MB/s in the end.
    for (left, kept) in [(2 << 20, true), (3 << 20, false)] {
        let mut t = Instant::now();
        let mut s = slow(&mut t, 50_000);
        let mut a = Asked::new(0, left);
        a.sent = t;
        s.queue(1, a);
        s.cursor(32 << 20);
        s.demand = Some((32 << 20, 1));
        assert_ne!(ask(&mut s, t), 1);
        assert_eq!(s.lines[1].online, kept);
    }
}
#[test]
fn a_skip_keeps_a_connection_that_is_getting_faster() {
    // As much is under way as is allowed while the speed doubles. A new connection would take
    // longer than the rest of the old answer, however far away the server is.
    for ms in [20, 200, 600] {
        let round = Duration::from_millis(ms);
        let mut t = Instant::now();
        let mut s = State::new(128 << 20, 16 << 20, Profile::default(), round, t);
        for l in &mut s.lines {
            l.online = true;
        }
        for n in [32 << 10, 64 << 10, 128 << 10, 304 << 10] {
            t += round;
            s.arrived(0, n, t);
            s.arrived(1, n / 4, t);
        }
        let window = s.speed.window();
        assert!(window > 3 * (304 << 10));
        s.queue(0, Asked::new(0, window + window / 8));
        s.lines[0].begun = true;
        s.cursor(32 << 20);
        s.demand = Some((32 << 20, 1));
        assert_ne!(ask(&mut s, t), 0);
        assert!(s.lines[0].online, "{ms} ms");
    }
}
#[test]
fn jump_and_alternation() {
    let t = Instant::now();
    let mut s = ready(t);
    for (i, end) in [(0, CELL), (1, 2 << 20)] {
        s.queue(
            i,
            Asked {
                start: 0,
                origin: 0,
                end,
                sent: t,
                alone: true,
                spare: i == 0,
                suffix: false,
                early: false,
                extra: false,
                index: None,
                generation: 0,
                before: 0,
            },
        );
    }
    s.lines[2].received = 1 << 20;
    let t = t + Duration::from_millis(500);
    s.arrived(2, 1 << 20, t);
    s.cursor(32 << 20);
    s.demand = Some((32 << 20, 1));
    assert_eq!(ask(&mut s, t), 2);
    assert!(s.lines[0].online);
    assert!(!s.lines[1].online);
    s.cursor(0);
    assert_eq!(s.runs.iter().filter(|r| r.active).count(), 2);
}
#[test]
fn refill() {
    let t = Instant::now();
    let mut s = ready(t);
    s.ahead = 2 * CELL;
    s.reserve(0, s.ahead);
    assert!(s.next(t).is_none());
    s.cursor(CELL);
    assert_eq!(s.next(t).unwrap().start, 2 * CELL);
}
/// Reads as a player does, with every answer there at once. Returns how often it had to wait.
fn play(s: &mut State, places: impl IntoIterator<Item = u64>) -> usize {
    let t = Instant::now();
    let mut out = vec![0; CELL as usize];
    let mut waits = 0;
    for at in places {
        let i = s.cursor(at);
        let mut n = s.copy(at, &mut out);
        if n == 0 {
            waits += 1;
            s.demand = Some((at, CELL));
        }
        while let Some(a) = s.next(t) {
            s.queue(a.line, Asked::new(a.start, a.end));
            s.store(a.start, &vec![0; (a.end - a.start) as usize]);
            s.lines[a.line].asked.clear();
            s.lines[a.line].flying = 0;
        }
        if n == 0 {
            n = s.copy(at, &mut out);
        }
        s.demand = None;
        s.consumed(i, at + n as u64, n as u64);
    }
    waits
}
#[test]
fn playing_over_an_old_place_keeps_reading_ahead() {
    let cells = |r: std::ops::Range<u64>| r.map(|k| k * CELL);
    let mut s = ready(Instant::now());
    // The start of a film and its index at the end, then the film.
    play(&mut s, cells(0..16));
    play(&mut s, cells(2047..2048));
    assert!(play(&mut s, cells(0..1536)) <= 1);
}
#[test]
fn a_place_no_longer_read_keeps_nothing() {
    let cells = |r: std::ops::Range<u64>| r.map(|k| k * CELL);
    let mut s = ready(Instant::now());
    // Sound and picture apart, then only one of them.
    play(&mut s, cells(0..64).flat_map(|at| [at, at + 48 * CELL]));
    assert_eq!(s.runs.iter().filter(|r| r.active).count(), 2);
    assert!(play(&mut s, cells(112..1536)) <= 1);
    assert_eq!(s.runs.iter().filter(|r| r.active).count(), 1);
}
#[test]
fn much_is_under_way_only_at_the_beginning() {
    let t = Instant::now();
    let mut s = ready(t);
    assert_eq!(s.speed.window(), 2 * CELL);
    s.speed.beginning = 10 * CELL;
    assert_eq!(s.speed.window(), 10 * CELL);
    // A slow line has shown what it can do.
    let mut now = t;
    for _ in 0..4 {
        s.speed.arrived(0, 20 << 10, now);
        now += s.speed.round;
        s.speed.tick(now, [true; speed::LINKS]);
    }
    assert!(!s.speed.all.growing());
    assert_eq!(s.speed.window(), 2 * CELL);
    // So has a fast one that has brought as much.
    let mut s = ready(t);
    s.speed.beginning = 10 * CELL;
    s.speed.arrived(0, 10 * CELL, t);
    assert!(s.speed.window() > 10 * CELL);
}

/// The film at the start of the file is not asked for until the demuxer could say where it goes on.
#[test]
fn an_opened_file_waits_for_the_first_announcement() {
    use huitzil_core::{HintPriority, TransportHint::WillRead};
    let t = Instant::now();
    let ms = Duration::from_millis;
    let open = || {
        let mut s = State::new(1 << 30, 16 << 20, Profile::default(), ms(100), t);
        s.reserve(0, CELL);
        s.lines.iter_mut().for_each(|l| l.online = true);
        s.opened(t);
        s
    };
    let mut s = open();
    assert_eq!(s.next(t), None);
    assert_eq!(s.wake, Some(t + ms(25)));
    // It said nothing, so the film goes on here.
    let a = s.next(t + ms(25)).unwrap();
    assert_eq!((a.start, a.index), (CELL, None));
    // The index comes first, and the film waits for it.
    let mut s = open();
    let (offset, len) = (900 << 20, 16 << 10);
    let priority = HintPriority::Now;
    s.hint(WillRead {
        offset,
        len,
        priority,
    });
    let a = s.next(t).unwrap();
    assert_eq!((a.start, a.end), (offset, offset + len));
    s.queue(a.line, a.request());
    assert_eq!(s.next(t + ms(60)), None);
    // A read that waits does not.
    let mut s = open();
    s.cursor(3 * CELL);
    s.demand = Some((3 * CELL, 1));
    assert_eq!(s.next(t).unwrap().start, 3 * CELL);
}

#[test]
fn the_beginning_follows_a_known_speed() {
    let known = |rate, slow| Profile {
        rate,
        slow,
        guided: true,
        ..Default::default()
    };
    assert_eq!(Profile::default().opening(), (640 << 10, 256 << 10));
    for (rate, beginning, end) in [(1e6, 2, 1), (5e6, 8, 4), (1e9, 16, 4)] {
        let slow = known(rate, true);
        assert_eq!(slow.opening(), (beginning * CELL, end * CELL));
        // One that answers at once is asked for the rest when it is known where that is.
        let prompt = known(rate, false);
        assert_eq!(prompt.opening(), (CELL, CELL));
        assert_eq!(prompt.beginning(), beginning * CELL);
        // What is left from the last film still brings much at a time.
        let kept = Profile {
            kept: true,
            ..prompt
        };
        assert_eq!(kept.opening(), slow.opening());
        // The index at the start says where a resumed MP4 goes on, and it can be large.
        let middle = Profile {
            middle: true,
            ..prompt
        };
        assert_eq!(middle.opening(), slow.opening());
        let alone = Profile {
            guided: false,
            ..prompt
        };
        assert_eq!(alone.opening(), slow.opening());
        // Nobody needs the start of a film that goes on elsewhere, except for its header.
        for p in [slow, kept, alone] {
            let resumed = Profile { at_end: true, ..p };
            assert_eq!(resumed.opening(), (CELL, end * CELL));
        }
    }
}

/// Answers on three connections with zeros and passes on their number and the ranges that were
/// asked for.
fn zeros(
    listener: TcpListener,
    size: u64,
) -> (mpsc::Receiver<(usize, String)>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let peers: Vec<_> = (0..3)
            .map(|i| {
                let mut peer = BufReader::new(listener.accept().unwrap().0);
                let (tx, mut line) = (tx.clone(), String::new());
                std::thread::spawn(move || {
                    while peer.read_line(&mut line).unwrap_or(0) > 0 {
                        if let Some(v) = line.to_lowercase().strip_prefix("range: bytes=") {
                            let (a, b) = v.trim().split_once('-').unwrap();
                            drop(tx.send((i, format!("{a}-{b}"))));
                            let b: u64 = b.parse().unwrap();
                            let (a, b) = a.parse().map_or((size - b, size), |a: u64| (a, b + 1));
                            let mut wire = header(a, b, size).into_bytes();
                            wire.resize(wire.len() + (b - a) as usize, 0);
                            if peer.get_mut().write_all(&wire).is_err() {
                                return;
                            }
                        }
                        line.clear();
                    }
                })
            })
            .collect();
        peers.into_iter().for_each(|p| p.join().unwrap());
    });
    (rx, server)
}

/// Some hosts have their own demuxer and announce nothing. Only the size of the first requests can
/// bring their index early.
#[test]
fn the_next_opening_knows_whether_there_are_announcements() {
    for guided in [false, true] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut cfg = HttpConfig::new(format!("http://{}/", listener.local_addr().unwrap()));
        (cfg.own_connections, cfg.warm_open_connection) = (true, true);
        let key = file(&listener, "http").key();
        let (_ranges, server) = zeros(listener, 128 << 20);
        let client = HttpClient::new(&Default::default()).unwrap();
        let r = crate::SharedReader::new(&client, cfg);
        r.open().unwrap();
        if guided {
            r.hint(huitzil_core::TransportHint::Sequential);
        }
        // All three connections are open when the last byte is there.
        assert_eq!(r.read_at((128 << 20) - 1, &mut [0]), Ok(1));
        r.close();
        assert_eq!(client.history.get(&key).guided, guided);
        drop((r, client));
        server.join().unwrap();
    }
}

/// What the first connections ask a server for that was used before.
#[test]
fn a_prompt_server_is_asked_for_little_at_first() {
    use PlaysFrom::{Middle, MiddleIndexAtEnd, Start};
    for (slow, from, start, end) in [
        (false, Start, 65_535, 65_536),
        (false, MiddleIndexAtEnd, 65_535, 65_536),
        (false, Middle, 1_048_575, 262_144),
        (true, Start, 1_048_575, 262_144),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut cfg = HttpConfig::new(format!("http://{}/", listener.local_addr().unwrap()));
        (cfg.own_connections, cfg.plays_from) = (true, from);
        let client = HttpClient::new(&Default::default()).unwrap();
        client.history.known(file(&listener, "http").key(), slow);
        let (rx, server) = zeros(listener, 128 << 20);
        let r = crate::SharedReader::new(&client, cfg);
        r.open().unwrap();
        // Both have been asked for when the last byte is there.
        let last = (128 << 20) - 1;
        assert_eq!(r.read_at(0, &mut [0]), Ok(1));
        assert_eq!(r.read_at(last, &mut [0]), Ok(1));
        let ranges: Vec<_> = rx.try_iter().map(|(_, range)| range).collect();
        for wanted in [format!("0-{start}"), format!("-{end}")] {
            assert!(ranges.contains(&wanted), "{slow} {from:?} {ranges:?}");
        }
        r.close();
        drop((r, client));
        server.join().unwrap();
    }
}

/// HTTP-D100. A connection that brought much still does so when the next film opens.
#[test]
fn the_fastest_kept_connection_brings_what_is_needed_first() {
    use PlaysFrom::{Middle, MiddleIndexAtEnd};
    for (from, kept) in [Middle, MiddleIndexAtEnd]
        .into_iter()
        .flat_map(|f| [(f, 1), (f, 2)])
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut cfg = HttpConfig::new(format!("http://{}/", listener.local_addr().unwrap()));
        (cfg.own_connections, cfg.plays_from) = (true, from);
        let client = HttpClient::new(&Default::default()).unwrap();
        for received in [1 << 20, 100].into_iter().take(kept) {
            let mut c = Arc::into_inner(dial(&listener)).unwrap();
            c.received = received;
            client
                .idle
                .insert(file(&listener, "http").key(), c, received);
        }
        let (rx, server) = zeros(listener, 128 << 20);
        let r = crate::SharedReader::new(&client, cfg);
        r.open().unwrap();
        // Both have been asked for when the last byte is there.
        for at in [0, (128 << 20) - 1] {
            assert_eq!(r.read_at(at, &mut [0]), Ok(1));
        }
        let ranges: Vec<_> = rx.try_iter().collect();
        let on = |range: &str| ranges.iter().find(|r| r.1 == range).unwrap().0;
        if from == MiddleIndexAtEnd {
            assert_eq!(on("-262144"), 0, "{kept} {ranges:?}");
            assert_ne!(on("0-65535"), 0, "{kept} {ranges:?}");
        } else {
            assert_eq!(on("0-655359"), 0, "{kept} {ranges:?}");
            assert_ne!(on("-262144"), 0, "{kept} {ranges:?}");
        }
        r.close();
        drop((r, client));
        server.join().unwrap();
    }
}

#[test]
fn history_is_bounded_and_per_origin() {
    let history = History::default();
    let key = |port| (true, String::from("example.invalid"), port);
    let p = Profile {
        solo: true,
        rate: 1e6,
        think: Duration::from_millis(10),
        ..Default::default()
    };
    history.put(key(1), p);
    assert!(history.get(&key(1)).solo);
    assert!(!history.get(&(false, key(1).1, 1)).solo);
    assert_eq!(history.get(&key(1)).beginning(), 2 * CELL);
    for port in 2..=65 {
        history.put(key(port), p);
    }
    assert!(!history.get(&key(1)).solo);
}

#[test]
fn shrink_drains_active_bytes_and_reclaims_history() {
    let t = Instant::now();
    let mut s = ready(t);
    s.ahead = 32 << 20;
    s.reserve(0, 32 << 20);
    for cell in s.cells.values_mut() {
        cell.flying = false;
    }
    s.runs[0].front = 512;
    s.ahead = 1;
    s.trim();
    assert_eq!(s.cells.len(), 512);
    s.cursor(20 << 20);
    s.trim();
    assert!(s.cells.contains_key(&511));
    assert!(s.cells.len() <= 256);
    assert!((0..PINNED).all(|i| s.cells.contains_key(&i)));
}
#[test]
fn drain_after_shrink_blocks_new_speculation() {
    let t = Instant::now();
    let mut s = ready(t);
    s.ahead = 32 << 20;
    s.reserve(0, 32 << 20);
    s.runs[0].front = 512;
    s.ahead = 1;
    s.cursor(50 << 20);
    assert!(s.next(t).is_none());
    s.demand = Some((50 << 20, 1));
    assert!(s.next(t).is_some());
}

#[test]
fn a_resting_cursor_forgets_what_was_dropped() {
    let t = Instant::now();
    let mut s = ready(t);
    s.reserve(0, 32 * CELL);
    for cell in s.cells.values_mut() {
        cell.flying = false;
    }
    s.stock(t);
    assert_eq!((s.runs[0].ready, s.runs[0].held()), (32, 32 * CELL));
    // Another connection was lost, the reader is elsewhere, and then room is needed.
    Asked::new(100 * CELL, 101 * CELL).release(&mut s);
    s.runs[0].active = false;
    s.cursor(64 << 20);
    s.make_room(16);
    s.cursor(0);
    s.stock(t);
    assert_eq!(s.runs[0].held(), PINNED * CELL);
}

#[test]
fn in_hand_is_only_what_can_be_read_without_waiting() {
    let t = Instant::now();
    let mut s = ready(t);
    s.reserve(0, 8 * CELL);
    let arrived = |s: &mut State, cells: std::ops::Range<u64>| {
        for k in cells {
            s.cells.get_mut(&k).unwrap().flying = false;
        }
        s.stock(t);
        (s.runs[0].held() / CELL, s.runs[0].have() / CELL)
    };
    // A later piece came first.
    assert_eq!(arrived(&mut s, 4..8), (0, 8));
    assert_eq!(arrived(&mut s, 0..2), (2, 8));
    assert_eq!(arrived(&mut s, 2..4), (8, 8));
    s.cursor(3 * CELL + 1);
    s.stock(t);
    assert_eq!(s.runs[0].held(), 5 * CELL - 1);
}

/// Three connections in use, and each brings one cell per round trip.
fn several(t: &mut Instant) -> State {
    let mut s = ready(*t);
    // Long after a skip, so all of the buffer should be filled.
    s.runs[0].consumed = 16 << 20;
    s.speed.width = 3;
    for _ in 0..6 {
        *t += s.speed.round;
        for k in 0..3 {
            s.speed.arrived(k, CELL, *t);
            s.lines[k].received += CELL;
            s.lines[k].last = Some(*t);
        }
        s.speed.tick(*t, [true; speed::LINKS]);
    }
    s
}
#[test]
fn others_work_while_an_old_answer_fills_the_window() {
    let mut t = Instant::now();
    let mut s = several(&mut t);
    s.queue(0, Asked::new(0, 8 << 20));
    assert!(s.flying() > s.speed.window());
    s.speed.width = 1;
    assert!(s.next(t).is_none());
    s.speed.width = 3;
    for _ in 0..4 {
        assert_ne!(ask(&mut s, t), 0);
    }
    assert!(s.lines[1..].iter().all(|l| l.flying > 0));
}
#[test]
fn others_get_the_rest_of_a_long_answer() {
    // It has brought a cell and a half, and one cell per round trip follows.
    let arrived = CELL + CELL / 2;
    for (cells, cut) in [(9, false), (10, true)] {
        let mut t = Instant::now();
        let mut s = several(&mut t);
        s.queue(0, Asked::new(0, cells * CELL));
        s.lines[0].begun = true;
        s.store(0, &vec![0; arrived as usize]);
        s.lines[0].flying -= arrived;
        let a = s.next(t).unwrap();
        let end = if cut { 5 * CELL } else { cells * CELL };
        let l = &s.lines[0];
        assert_eq!((l.cut, l.online), (cut, !cut));
        assert_eq!((l.asked[0].end, l.flying), (end, end - arrived));
        assert_eq!(a.start, end);
        assert_ne!(a.line, 0);
    }
}

/// That can happen in the moment between the last byte of an answer and the word of its thread.
/// What was asked for behind it still arrives, so nothing else may be read from that connection.
#[test]
fn a_connection_with_answers_for_others_is_not_kept() {
    for more in [2, 40] {
        let mut t = Instant::now();
        let mut s = several(&mut t);
        s.queue(0, Asked::new(0, CELL));
        s.queue(0, Asked::new(CELL, more * CELL));
        s.lines[0].begun = true;
        s.store(0, &[0; CELL as usize]);
        s.lines[0].flying -= CELL;
        s.next(t);
        assert_eq!(s.lines[0].cut, more == 40);
        assert_eq!(s.completed(0, t), more == 2);
    }
}

#[test]
fn quick_refill_stays_inside_window() {
    let t = Instant::now();
    let mut s = ready(t);
    s.runs[0].consumed = 4 << 20;
    s.reserve(0, 2 << 20);
    let Ask {
        start: a, end: b, ..
    } = s.next(t).unwrap();
    assert!(b - a <= s.speed.window() / 2);
}

#[test]
fn jump_preserves_another_active_cursor() {
    let t = Instant::now();
    let mut s = ready(t);
    s.cursor(32 << 20);
    s.cursor(0);
    s.queue(
        0,
        Asked {
            start: 0,
            origin: 0,
            end: 2 << 20,
            sent: t,
            alone: true,
            spare: false,
            suffix: false,
            early: false,
            extra: false,
            index: None,
            generation: 0,
            before: 0,
        },
    );
    s.cursor(32 << 20);
    s.demand = Some((32 << 20, 1));
    assert_ne!(ask(&mut s, t), 0);
    assert!(s.lines[0].online);
}

#[test]
fn jump_prefers_the_line_in_use_over_one_long_idle() {
    let t = Instant::now();
    let now = t + Duration::from_millis(3010);
    let mut s = ready(now);
    s.speed.connect = Duration::from_millis(130);
    s.speed.round = s.speed.connect;
    // Line 0 fetched the end of the file on opening, line 1 is streaming.
    for (i, last) in [(0, t), (1, t + Duration::from_secs(3))] {
        s.lines[i].received = 1 << 20;
        s.speed.arrived(i, 1 << 20, last);
        s.lines[i].last = Some(last);
    }
    s.queue(
        1,
        Asked {
            start: 0,
            origin: 0,
            end: 1 << 20,
            sent: now,
            alone: true,
            spare: false,
            suffix: false,
            early: false,
            extra: false,
            index: None,
            generation: 0,
            before: 0,
        },
    );
    s.cursor(32 << 20);
    s.demand = Some((32 << 20, 1));
    // The second request for a jump goes elsewhere on purpose.
    assert!(s.next(now).unwrap().extra);
    assert_eq!(s.next(now).unwrap().line, 1);
}

#[test]
fn followers_wait_for_a_request_not_yet_sent() {
    let t = Instant::now();
    let mut s = ready(t);
    let i = ask(&mut s, t);
    s.lines[i].starting = true;
    s.lines[i].online = false;
    assert!(s.next(t).is_none());
    s.lines[i].starting = false;
    s.lines[i].online = true;
    assert_eq!(s.next(t).unwrap().line, i);
}

#[test]
fn a_skip_asks_for_a_quarter_of_the_window() {
    let t = Instant::now();
    // In whole cells, up or down.
    for (speed, cells) in [(30, 1), (100, 1), (120, 2), (150, 2), (2048, 16)] {
        let mut s = ready(t);
        s.speed.arrived(0, speed << 10, t);
        s.cursor(32 << 20);
        s.demand = Some((32 << 20, 64 << 20));
        let a = s.next(t).unwrap();
        assert_eq!((a.start, a.end - a.start), (32 << 20, cells * CELL));
    }
}

#[test]
fn a_nearly_full_window_is_topped_up_with_a_fair_piece() {
    let t = Instant::now();
    // What comes in a round trip and what is in hand, in KiB. A quarter of the window, or of the
    // stock, in whole cells, but no more than half of the window.
    for (speed, hand, cells) in [
        (30, 0, 1),
        (100, 0, 2),
        (150, 0, 3),
        (2048, 0, 16),
        (30, 1024, 1),
        (100, 1024, 2),
        (150, 1024, 4),
    ] {
        let mut s = ready(t);
        s.speed.arrived(0, speed << 10, t);
        in_hand(&mut s, hand << 10);
        s.runs[0].consumed = hand << 10;
        let window = s.speed.window();
        let piece = cells * CELL;
        s.lines[0].flying = window - piece / 2;
        let Ask {
            start: a, end: b, ..
        } = s.next(t).unwrap();
        assert_eq!((a, b - a), (hand << 10, piece.min(FIRST)));
        // No more than half of it may stick out. The reader would like to have it, though.
        s.lines[0].flying += 1;
        assert!(s.next(t).is_none() && !s.speed.idle);
    }
}

#[test]
fn a_jump_behind_much_old_data_is_asked_twice() {
    let t = Instant::now();
    let now = t + Duration::from_millis(3000);
    let mut s = ready(now);
    s.speed.arrived(2, 2 << 20, now);
    for l in &mut s.lines {
        l.received = 4 << 20;
        l.last = Some(t);
    }
    // One and a half round trips of old data, still sooner than a rested connection.
    let old = Asked::new(0, 3 << 20);
    s.queue(2, old);
    // The other two have rested, so the busy one is still the best guess.
    s.lines[2].last = Some(now);
    let at = (32 << 20) + 40_000;
    s.cursor(at);
    s.demand = Some((at, 100));
    let extra = s.next(now).unwrap();
    assert!(extra.extra && extra.line != 2);
    assert_eq!((extra.start, extra.end), (at, at + CELL));
    let mut a = Asked::new(extra.start, extra.end);
    a.extra = true;
    s.queue(extra.line, a);
    let main = s.next(now).unwrap();
    assert_eq!((main.line, main.start, main.extra), (2, at, false));
    s.queue(2, Asked::new(main.start, main.end));
    // Whichever comes first is served, from the wanted byte on.
    let mut out = [0; 100];
    assert_eq!(s.copy(at, &mut out), 0);
    s.store_extra(at, &[7; 60]);
    s.store_extra(at + 60, &[8; 60]);
    assert_eq!(s.copy(at + 10, &mut out), 100);
    assert_eq!((out[49], out[50]), (7, 8));
    // Losing that connection leaves the cells of the first request alone.
    s.lost(extra.line);
    assert!(s.urgent().is_none());
    // Data of an earlier jump is not added to a later one.
    s.extra = Some((5, vec![]));
    s.store_extra(at + 120, &[9; 60]);
    assert_eq!(s.extra, Some((5, vec![])));
}

#[test]
fn split_head_leaves_the_next_bytes() {
    use std::io::Read;
    let head = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103\r\nX: y\r\n\r\nHTTP/1.1 206 OK\r\nContent-Length: 3\r\nContent-Range: bytes 1-3/7\r\nConnection: keep-alive, Close\r\n\r\n";
    let rest = b"abcHTTP/1.1 204\r\n\r\n";
    let stream = [head.as_slice(), rest].concat();
    for i in 0..=stream.len() {
        let mut r = stream[..i].chain(&stream[i..]);
        let h = Head::read(&mut r).ok().unwrap();
        assert_eq!(
            (h.code, h.range(), h.length),
            (206, Some((1, 4, 7)), Some(3))
        );
        assert!(h.close && !h.chunked);
        let mut left = Vec::new();
        r.read_to_end(&mut left).unwrap();
        assert_eq!(left, rest);
    }
    let mut r = b"HTTP/1.0 101\r\nContent-Length: 0\r\n\r\nnext".as_slice();
    let h = Head::read(&mut r).ok().unwrap();
    assert!(h.close && h.code == 101);
    assert_eq!(r, b"next");
}

#[test]
fn head_limits() {
    let start = "HTTP/1.1 103\r\n\r\nHTTP/1.1 200\r\nX:";
    let padding = (64 << 10) - start.len() - 4;
    let make = |n| format!("{start}{}\r\n\r\n", "a".repeat(n));
    assert!(Head::read(&mut make(padding).as_bytes()).is_ok());
    assert!(matches!(
        Head::read(&mut make(padding + 1).as_bytes()),
        Err(Failure::Malformed)
    ));
    let fields = |n| format!("HTTP/1.1 200\r\n{}\r\n", "X: a\r\n".repeat(n));
    assert!(Head::read(&mut fields(128).as_bytes()).is_ok());
    assert!(matches!(
        Head::read(&mut fields(129).as_bytes()),
        Err(Failure::Malformed)
    ));
    assert!(matches!(
        Head::read(&mut b"HTTP/1.1 200\r\n\r".as_slice()),
        Err(Failure::Lost)
    ));
    assert!(matches!(
        Failure::from(std::io::Error::from(std::io::ErrorKind::TimedOut)),
        Failure::Timeout
    ));
}

#[test]
fn malformed_heads() {
    for input in [
        "HTTP/2.0 200",
        "HTTP/1.2 200",
        "HTTP/1.1 20",
        "HTTP/1.1 2000",
        "HTTP/1.1 200\r\nX : a",
        "HTTP/1.1 200\r\nX: a\r\n b",
        "HTTP/1.1 200\r\nContent-Length: +1",
        "HTTP/1.1 200\r\nContent-Length:",
        "HTTP/1.1 200\r\nContent-Length: 18446744073709551616",
        "HTTP/1.1 200\r\nTransfer-Encoding: gzip",
        "HTTP/1.1 200\r\nTransfer-Encoding: chunked\r\nContent-Length: 2",
    ] {
        assert!(
            matches!(
                Head::read(&mut format!("{input}\r\n\r\n").as_bytes()),
                Err(Failure::Malformed)
            ),
            "{input}"
        );
    }
    for name in [
        "Content-Length",
        "Content-Range",
        "Transfer-Encoding",
        "ETag",
        "Last-Modified",
    ] {
        let value = if name == "Transfer-Encoding" {
            "chunked"
        } else {
            "1"
        };
        let input = format!(
            "HTTP/1.1 206\r\n{name}: {value}\r\n{}: {value}\r\n\r\n",
            name.to_ascii_lowercase()
        );
        assert!(
            matches!(Head::read(&mut input.as_bytes()), Err(Failure::Malformed)),
            "{name}"
        );
    }
}

#[test]
fn a_full_cell_takes_no_more_memory_than_its_data() {
    let mut s = ready(Instant::now());
    let mut worst = 0;
    // TLS hands out up to 16 KiB at a time, with short pieces at the ends of records.
    for (cell, step) in [4096, 9000, 16 << 10, 16_000, 40_000, 50_000]
        .into_iter()
        .enumerate()
    {
        let start = cell as u64 * CELL;
        s.reserve(start, start + CELL);
        for at in (0..CELL).step_by(step) {
            let n = (step as u64).min(CELL - at);
            s.store(start + at, &vec![1; n as usize]);
        }
        let data = &s.cells[&(cell as u64)].data;
        assert_eq!(data.len() as u64, CELL);
        worst = worst.max(data.capacity());
    }
    assert_eq!(worst as u64, CELL);
}

#[test]
fn interim_close_retires_socket() {
    let mut wire = b"HTTP/1.1 103 Early Hints\r\nConnection: close\r\n\r\nHTTP/1.1 206 OK\r\nContent-Length: 1\r\n\r\n".as_slice();
    assert!(Head::read(&mut wire).ok().unwrap().close);
}

/// A file whose first `bytes` were asked for on connection 0 of a local server that never answers.
fn opened(bytes: u64) -> (TcpListener, Arc<Pipe>, Arc<Conn>) {
    opened_then(bytes, "http")
}
/// Connects to a local server.
fn dial(listener: &TcpListener) -> Arc<Conn> {
    file(listener, "http").fresh().ok().unwrap()
}
fn file(listener: &TcpListener, scheme: &str) -> File {
    let cfg = HttpConfig::new(format!("{scheme}://{}/", listener.local_addr().unwrap()));
    File {
        target: Target::new(cfg.url.parse().unwrap()).unwrap(),
        client: HttpClient::new(&Default::default()).unwrap(),
        cancel: Arc::new(CancelInner::new()),
        stats: Default::default(),
        cfg,
    }
}
/// What the server says about the time counts more than an answer of ours that ends.
#[test]
fn only_a_refusal_without_a_time_can_end_early() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let file = file(&listener, "http");
    let second = Some(Duration::from_secs(1));
    for (code, after, expected) in [
        (503, None, true),
        (429, None, true),
        (503, second, false),
        (429, second, false),
        (500, None, false),
    ] {
        let (mut window, mut login) = Default::default();
        let f = Failure::Status(code, after);
        let pause = file.pause(f, &Asked::new(0, 1), false, &mut window, &mut login);
        let pause = pause.ok().unwrap();
        assert_eq!(pause.crowded, expected, "{code} {after:?}");
        assert!(after.is_none_or(|t| pause.delay == t));
    }
}
/// The same, but every later connection is for an address with this scheme.
fn opened_then(bytes: u64, scheme: &str) -> (TcpListener, Arc<Pipe>, Arc<Conn>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let file = Arc::new(file(&listener, scheme));
    let c = dial(&listener);
    let mut s = ready(Instant::now());
    s.queue(0, Asked::new(0, bytes));
    let p = Arc::new(Pipe {
        file,
        validator: Default::default(),
        state: Mutex::new(s),
        came: Condvar::new(),
        work: Condvar::new(),
        #[cfg(feature = "http2")]
        dispatcher: Default::default(),
        #[cfg(feature = "http2")]
        kept: Default::default(),
        sockets: Default::default(),
        parked: Default::default(),
    });
    *p.socket(0) = Some(c.clone());
    (listener, p, c)
}
fn header(start: u64, end: u64, size: u64) -> String {
    format!(
        "HTTP/1.1 206 OK\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{size}\r\n\r\n",
        end - start,
        end - 1
    )
}

#[test]
fn drain_limits_and_receiver_exit() {
    for (remaining, earliest) in [(DRAIN_BYTES + 1, Duration::ZERO), (DRAIN_BYTES, DRAIN_TIME)] {
        let (listener, p, c) = opened(remaining + 1);
        let (mut peer, _) = listener.accept().unwrap();
        let wire = header(0, remaining + 1, p.lock().size);
        let h = Head::read(&mut wire.as_bytes()).ok().unwrap();
        // Keep the socket alive so only shutdown can wake the peer.
        let reader = Reader::new(Input::new(c.clone()));
        let worker = p.clone();
        let t = std::thread::spawn(move || worker.receive(0, Some(reader), Some(h)));
        peer.write_all(&[7]).unwrap();
        assert_eq!(p.read(0, &mut [0]), Ok(1));
        let dispatcher = p.clone();
        let d = std::thread::spawn(move || dispatcher.dispatch());
        let start = Instant::now();
        p.close();
        assert!(p.lock().cells.is_empty());
        let limit = earliest + Duration::from_millis(800);
        peer.set_read_timeout(Some(limit)).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert!(start.elapsed() >= earliest);
        t.join().unwrap();
        d.join().unwrap();
        assert!(start.elapsed() < limit);
        assert!(p.file.take().is_none());
    }
}

/// A slow first answer has just begun when the file opens. Its connection is not silent.
#[test]
fn a_slow_first_answer_keeps_its_connection() {
    let t = Instant::now();
    for told in [false, true] {
        let mut s = ready(t);
        let ask = Asked::new(0, FIRST);
        s.queue(0, ask);
        // Another one has answered meanwhile.
        s.lines[1].received = 1;
        let now = ask.sent + Duration::from_millis(400);
        if told {
            s.answered(0, &ask, now);
        }
        s.next(now);
        assert_eq!(s.lines[0].serial, u64::from(!told));
    }
}

/// The planner can give a connection up before the thread that reads from it has started. What
/// was asked on it must not answer a later request.
#[test]
fn a_connection_given_up_before_its_thread_began_is_not_read() {
    let (listener, p, c) = opened(CELL);
    let _first = listener.accept().unwrap();
    let size = p.lock().size;
    let h = Head::read(&mut header(0, CELL, size).as_bytes())
        .ok()
        .unwrap();
    p.lock().lost(0);
    let worker = p.clone();
    let t = std::thread::spawn(move || worker.receive(0, Some(input(c)), Some(h)));
    let mut s = p.lock();
    while !s.lines[0].online {
        s = p.work.wait(s).unwrap();
    }
    s.queue(0, Asked::new(CELL, 2 * CELL));
    p.notify_all();
    drop(s);
    let server = std::thread::spawn(move || {
        let (peer, _) = listener.accept().unwrap();
        let mut request = String::new();
        let mut r = BufReader::new(&peer);
        while !request.ends_with("\r\n\r\n") {
            r.read_line(&mut request).unwrap();
        }
        assert!(request.contains("Range: bytes=65536-131071\r\n"));
        (&peer)
            .write_all(header(CELL, 2 * CELL, size).as_bytes())
            .unwrap();
        (&peer).write_all(&[7; CELL as usize]).unwrap();
        peer
    });
    assert_eq!(p.read(CELL, &mut [0]), Ok(1));
    let _peer = server.join().unwrap();
    p.close();
    t.join().unwrap();
}

/// The planner can also shorten the first answer before its thread has started. The header still
/// names all of it.
#[test]
fn a_first_answer_shortened_before_its_thread_began_is_read() {
    let (listener, p, c) = opened(4 * CELL);
    let (mut peer, _) = listener.accept().unwrap();
    let size = p.lock().size;
    let h = Head::read(&mut header(0, 4 * CELL, size).as_bytes())
        .ok()
        .unwrap();
    p.lock().shorten(0, CELL);
    let worker = p.clone();
    let t = std::thread::spawn(move || worker.receive(0, Some(input(c)), Some(h)));
    peer.write_all(&[7; CELL as usize]).unwrap();
    let mut byte = [0];
    assert_eq!(p.read(CELL - 1, &mut byte), Ok(1));
    assert_eq!(byte, [7]);
    p.close();
    t.join().unwrap();
}

/// The planner can give up a connection that rests, too. Its thread opens another one.
#[test]
fn a_resting_connection_given_up_is_replaced() {
    let (listener, p, c) = opened(CELL);
    let _first = listener.accept().unwrap();
    // Before the thread begins, or it sends that request.
    p.lock().lines[0].asked.clear();
    let worker = p.clone();
    let t = std::thread::spawn(move || worker.receive(0, Some(input(c)), None));
    let start = Instant::now();
    while p.parked()[0].is_none() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    p.lock().lost(0);
    p.notify_all();
    listener.set_nonblocking(true).unwrap();
    while listener.accept().is_err() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    }
    p.close();
    t.join().unwrap();
}

#[test]
fn idle_priority_and_ties() {
    let store = crate::idle::Store::new(&crate::HttpClientConfig {
        max_idle_connections: 3,
        max_idle_connections_per_host: 2,
        ..Default::default()
    });
    for (host, id, bytes) in [(1, 1, 10), (1, 2, 10), (1, 3, 100), (2, 4, 5), (3, 5, 20)] {
        store.insert(host, id, bytes);
    }
    let next = |host| store.checkout(&host, None, |_| true);
    assert_eq!(
        (next(1), next(1), next(2), next(3)),
        (Some(3), Some(2), None, Some(5))
    );
}

#[test]
fn the_end_of_the_file_never_fills_a_cell_of_another_request() {
    let t = Instant::now();
    let mut s = State::new(
        (5 << 20) + 1,
        16 << 20,
        Profile::default(),
        Duration::from_millis(10),
        t,
    );
    let size = s.size;
    let at = 76 * CELL;
    let mut end = Asked::end(4 * CELL);
    (end.start, end.end) = (at + 1, size);
    s.queue(1, end);
    let whole = Asked::new(at, at + CELL);
    s.queue(0, whole);
    s.cursor(at + CELL - 1);
    s.demand = Some((at + CELL - 1, 1));
    // The first byte of the cell, then the end of the file from its second byte on, then the rest.
    s.deliver(&whole, at, &[1]);
    s.deliver(&end, at + 1, &[1; 1000]);
    s.deliver(&whole, at + 1, &[1; CELL as usize - 1]);
    s.lines[0].asked.clear();
    s.lost(1);
    assert_eq!(s.copy(at + CELL - 1, &mut [0]), 1);
}

#[test]
fn outage_questions_leave_the_original_in_place() {
    let t = Instant::now();
    let mut s = ready(t);
    let film = ask(&mut s, t);
    ask(&mut s, t);
    let mut count = 0;
    let mut pending: Option<usize> = None;
    for tick in 0..=1000 {
        let now = t + Duration::from_millis(tick * 10);
        let next = s.next(now);
        if tick == 100 {
            assert!(next.as_ref().is_some_and(|a| a.extra));
        }
        if let Some(k) = pending
            && s.lines[k].asked.is_empty()
        {
            s.lines[k].online = true;
            s.speed.opened(k);
            pending = None;
            assert!(s.next(now).is_some_and(|a| a.extra));
            break;
        }
        if let Some(a) = next {
            assert!(tick >= 100 && a.extra && pending.is_none());
            assert_eq!((a.start, a.end), (0, CELL));
            let mut q = Asked::new(a.start, a.end);
            (q.extra, q.sent) = (true, now);
            s.queue(a.line, q);
            pending = Some(a.line);
            count += 1;
        }
        assert_eq!(s.lines[film].serial, 0);
    }
    assert_eq!(count, 1);
    assert!(pending.is_none());
}

/// Whatever cut off a silent connection has cut off those that rested meanwhile as well. So the
/// request goes to the one that has just answered, even if that is still busy.
#[test]
fn after_an_outage_only_new_connections_are_trusted() {
    /// The question that comes at last while nothing arrives.
    fn question(s: &mut State, now: &mut Instant) -> usize {
        for _ in 0..200 {
            *now += Duration::from_millis(10);
            if let Some(a) = s.next(*now) {
                let mut q = Asked::new(a.start, a.end);
                (q.extra, q.sent) = (a.extra, *now);
                s.queue(a.line, q);
                if a.extra {
                    return a.line;
                }
            }
        }
        panic!("no question");
    }
    let t = Instant::now();
    let mut s = ready(t);
    for l in &mut s.lines {
        (l.received, l.last) = (1, Some(t));
    }
    let mut now = t + Duration::from_secs(60);
    s.demand = Some((64 << 20, 1));
    let film = ask(&mut s, now);
    let k = question(&mut s, &mut now);
    assert_ne!(k, film);
    // No answer, so its thread opens another connection. That is asked again and answers.
    while !s.lines[k].asked.is_empty() {
        now += Duration::from_millis(10);
        assert!(s.next(now).is_none());
    }
    s.lines[k].online = true;
    s.speed.opened(k);
    assert_eq!(question(&mut s, &mut now), k);
    now += Duration::from_millis(10);
    (s.lines[k].received, s.lines[k].last) = (1000, Some(now));
    s.arrived(k, 1000, now);
    s.store_extra(64 << 20, &[0; CELL as usize]);
    assert!(s.next(now).is_none_or(|a| a.line == k));
    assert!(s.lines[film].asked.is_empty());
    let next = s.next(now).unwrap();
    assert_eq!((next.line, next.start), (k, 64 << 20));
}

/// The first part of the file comes `wait` after it was asked for, and never on a connection that is
/// `dead`. The others deliver other parts meanwhile. Returns when it came and how often it was asked.
fn first_part(wait: Duration, dead: impl Fn(usize, u64) -> bool) -> (Duration, usize) {
    let mut t = Instant::now();
    let mut s = several(&mut t);
    s.demand = Some((0, CELL));
    let start = t;
    let mut requests = 0;
    loop {
        for k in 0..s.lines.len() {
            // A new connection takes one step.
            if !std::mem::replace(&mut s.lines[k].online, true) {
                s.speed.opened(k);
            }
            let Some(&a) = s.lines[k].asked.front() else {
                continue;
            };
            if a.start < CELL {
                if t < a.sent + wait || dead(k, s.lines[k].serial) {
                    continue;
                }
                return (t - start, requests);
            }
            let at = s.lines[k].next();
            let n = CELL.min(a.end - at);
            if !a.spare && !a.extra {
                s.store(at, &vec![0; n as usize]);
            }
            let l = &mut s.lines[k];
            l.flying -= n;
            l.received += n;
            (l.begun, l.last) = (true, Some(t));
            if at + n == a.end {
                l.asked.pop_front();
                (l.begun, l.ended) = (false, Some(t));
            }
            s.arrived(k, n, t);
        }
        while let Some(a) = s.next(t) {
            requests += usize::from(a.start < CELL);
            let mut asked = Asked::new(a.start, a.end);
            (asked.extra, asked.spare, asked.sent) = (a.extra, a.probe, t);
            s.queue(a.line, asked);
        }
        t += Duration::from_millis(100);
        assert!(t - start < Duration::from_secs(20), "{requests} requests");
    }
}

/// The server takes three seconds for one part of the file. Every new request starts from the
/// beginning, so the first one has to stay in place.
#[test]
fn a_slow_part_of_the_file_comes_with_its_first_answer() {
    let (took, requests) = first_part(Duration::from_secs(3), |_, _| false);
    assert!(took <= Duration::from_millis(3100), "{took:?}");
    assert_eq!(requests, 2);
}

/// The same from outside, but the connection is dead.
#[test]
fn another_connection_brings_what_a_dead_one_owes() {
    let first = std::cell::Cell::new(None);
    let (took, requests) = first_part(Duration::from_millis(100), |k, serial| {
        let one = first.get().unwrap_or((k, serial));
        first.set(Some(one));
        one == (k, serial)
    });
    assert!(took <= Duration::from_millis(600), "{took:?}");
    assert_eq!(requests, 2);
}

/// Two connections have been silent for a second while the third one delivers. A skip goes there,
/// although it has much more to do.
#[test]
fn a_skip_goes_to_a_connection_that_answers() {
    let mut t = Instant::now();
    let mut s = several(&mut t);
    for (k, cells) in [0..1, 1..2, 2..20].into_iter().enumerate() {
        let mut a = Asked::new(cells.start * CELL, cells.end * CELL);
        a.sent = t;
        s.queue(k, a);
    }
    t += Duration::from_secs(1);
    s.lines[2].last = Some(t);
    s.arrived(2, 1, t);
    s.cursor(64 << 20);
    s.demand = Some((64 << 20, 1));
    let next = s.next(t).unwrap();
    assert_eq!((next.line, next.start), (2, 64 << 20));
    assert!(s.lines[..2].iter().all(|l| !l.online));
}

mod announcements;
mod exact;
mod joined;
mod long_parts;
mod memory;

#[test]
fn the_planner_looks_less_often_with_plenty_in_hand() {
    let t = Instant::now();
    let mut s = ready(t);
    let i = s.cursor(0);
    (s.last, s.told) = (t, 0);
    let after = |s: &mut State, held: u64, read: u64, wait: u64| {
        s.runs[i].ready = held / CELL;
        s.read = read;
        s.worth_a_look(t + Duration::from_millis(wait))
    };
    // 16 MiB are loaded ahead here, so 4 MiB are plenty.
    assert!(after(&mut s, (4 << 20) - CELL, CELL, 0));
    assert!(!after(&mut s, 4 << 20, CELL, 0));
    // It has moved on by a good piece, or nothing was asked for lately.
    assert!(!after(&mut s, 4 << 20, (512 << 10) - 1, 199));
    assert!(after(&mut s, 4 << 20, 512 << 10, 0));
    assert!(after(&mut s, 4 << 20, CELL, 200));
}

/// The film before may have been closed with plenty in hand.
#[test]
fn a_kept_connection_does_not_gather_before_the_next_answer() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let c = dial(&listener);
    c.needed.set(crate::gather::Need::Later);
    drop(input(c.clone()));
    assert_eq!(c.needed.get(), crate::gather::Need::Now);
}

/// Over HTTP/2 the planner holds back what has come until a read waits, so each one has to tell it.
/// Over HTTP/1.1 it has nothing to do while each read waits a little for what is on its way.
#[test]
fn the_planner_hears_of_reads_that_wait() {
    for streams in [false, true] {
        if streams && !cfg!(feature = "http2") {
            continue;
        }
        let (_listener, p, _c) = opened(4 * CELL);
        #[cfg(feature = "http2")]
        if streams {
            p.dispatcher.set(std::thread::current()).unwrap();
        }
        // The planner sleeps, and a read waits: for the first time, again, after a small step back
        // and for something that nobody has asked for.
        for (at, told) in [
            (0, true),
            (1, streams),
            (2, streams),
            (1, true),
            (2, streams),
            (4 * CELL, true),
        ] {
            if at == 1 {
                p.lock().cells.get_mut(&0).unwrap().data.truncate(1);
            }
            let reader = p.clone();
            let limit = Duration::from_millis(if told { 5000 } else { 50 });
            let start = Instant::now();
            let mut s = p.lock();
            let read = std::thread::spawn(move || reader.read(at, &mut [0]));
            if streams {
                drop(s);
                std::thread::park_timeout(limit);
                s = p.lock();
            } else {
                s = p.work.wait_timeout(s, limit).unwrap().0;
            }
            assert_eq!(start.elapsed() < limit, told, "{at}");
            while p.parked.reads.load(Relaxed) == 0 {
                drop(s);
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(1));
                s = p.lock();
            }
            if at == 4 * CELL {
                s.reserve(at, at + CELL);
            }
            s.store(at, &[0]);
            p.came.notify_all();
            drop(s);
            assert_eq!(read.join().unwrap(), Ok(1));
            // The end of the read may have told it as well.
            std::thread::park_timeout(Duration::ZERO);
        }
    }
}

/// Only the read that waits for these bytes has to wake up for them.
#[test]
fn a_read_wakes_for_its_own_bytes() {
    let (_listener, p, _c) = opened(4 * CELL);
    assert_eq!(p.awaited(&p.lock(), 0, CELL), None);
    let waits = |n| {
        let start = Instant::now();
        loop {
            let s = p.lock();
            if p.parked.reads.load(Relaxed) == n {
                return s;
            }
            drop(s);
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let read = |at| {
        let p = p.clone();
        std::thread::spawn(move || p.read(at, &mut [0]))
    };
    let first = read(CELL + 5);
    let s = waits(1);
    assert_eq!(p.awaited(&s, CELL, 5), Some(false));
    assert_eq!(p.awaited(&s, CELL, 6), Some(true));
    assert_eq!(p.awaited(&s, CELL + 6, CELL), Some(false));
    drop(s);
    // With two of them only the last place is known.
    let second = read(3 * CELL);
    assert_eq!(p.awaited(&waits(2), 0, 1), Some(true));
    p.close();
    for t in [first, second] {
        assert_eq!(t.join().unwrap(), Err(HttpErrorKind::Aborted));
    }
    assert_eq!(p.awaited(&p.lock(), 0, CELL), None);
}
