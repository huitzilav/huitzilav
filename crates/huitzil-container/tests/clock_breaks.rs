// SPDX-License-Identifier: MPL-2.0
//! TS-D50: clocks that start again in the middle of a stream, one for each program.
#![forbid(unsafe_code)]
#![cfg(feature = "mpegts")]
use huitzil_container::any::OpenOptions;
use huitzil_container::mpegts::{SeekOutcome, Timeline, TsDemuxer};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits};

struct Film(Vec<u8>);
impl ByteSource for Film {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let rest = self.0.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        true
    }
}

const SECOND: u64 = 90_000;
/// The sound of the first and of the second program, which carry the clocks as well.
const SOUND: [u16; 2] = [0x101, 0x201];
/// More sound in the first program, on its clock.
const MORE_SOUND: u16 = 0x102;

#[derive(Default)]
struct Stream {
    bytes: Vec<u8>,
    counters: std::collections::HashMap<u16, u8>,
}

impl Stream {
    /// Programs with one sound track each, the first one with two.
    fn new(programs: u16) -> Self {
        let mut s = Self::default();
        let mut pat = vec![0, 0, 0, 0, 1, 0xc1, 0, 0];
        for i in 1..=programs {
            pat.extend([0, i as u8, 0xe0 | i as u8, 0]);
        }
        s.section(0, pat);
        for i in 0..programs {
            let clock = SOUND[usize::from(i)].to_be_bytes();
            let clock = [0xe0 | clock[0], clock[1]];
            let mut pmt = vec![2, 0, 0, 0, i as u8 + 1, 0xc1, 0, 0];
            pmt.extend(clock);
            pmt.extend([0xf0, 0]);
            pmt.extend([0x0f, clock[0], clock[1], 0xf0, 0]);
            if i == 0 {
                pmt.extend([0x0f, 0xe1, 0x02, 0xf0, 0]);
            }
            s.section((i + 1) << 8, pmt);
        }
        s
    }

    fn packet(&mut self, pid: u16, start: bool, flag: bool, payload: &[u8]) {
        let counter = self.counters.entry(pid).or_default();
        let fill = 183 - payload.len();
        let head = u8::from(start) << 6 | (pid >> 8) as u8;
        self.bytes
            .extend([0x47, head, pid as u8, 0x30 | *counter, fill as u8]);
        *counter = (*counter + 1) & 15;
        self.bytes.push(u8::from(flag) << 7);
        self.bytes.resize(self.bytes.len() + fill - 1, 0xff);
        self.bytes.extend(payload);
    }

    fn section(&mut self, pid: u16, mut body: Vec<u8>) {
        let length = body.len() - 3 + 4;
        body[1] = 0xb0;
        body[2] = length as u8;
        let mut crc = u32::MAX;
        for &b in &body {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                crc = crc << 1 ^ if crc >> 31 == 1 { 0x04c1_1db7 } else { 0 };
            }
        }
        body.extend(crc.to_be_bytes());
        body.insert(0, 0);
        self.packet(pid, true, false, &body);
    }

    /// One frame of sound in a PES of its own. `flag` announces a break of the clock in front of it.
    fn sound(&mut self, pid: u16, pts: u64, flag: bool) {
        let mut pes = vec![0, 0, 1, 0xc0, 0, 15, 0x80, 0x80, 5];
        pes.extend([
            0x21 | (pts >> 29) as u8 & 0x0e,
            (pts >> 22) as u8,
            (pts >> 14) as u8 | 1,
            (pts >> 7) as u8,
            (pts << 1) as u8 | 1,
        ]);
        pes.extend([0xff, 0xf1, 0x50, 0x80, 0, 0xe0, 0xfc]);
        self.packet(pid, true, flag, &pes);
    }

    /// Sound every tenth of a second. The first packet has the flag if `flag` is set.
    fn play(&mut self, pid: u16, times: std::ops::Range<u64>, flag: bool) {
        for (i, pts) in times.step_by(9_000).enumerate() {
            self.sound(pid, pts, flag && i == 0);
        }
    }

    fn pad(&mut self, packets: usize) {
        for _ in 0..packets {
            let start = self.bytes.len();
            self.bytes.extend([0x47, 0x1f, 0xff, 0x10]);
            self.bytes.resize(start + 188, 0xff);
        }
    }

    fn open(&self, fold: bool) -> TsDemuxer<Film, HeapAllocator> {
        let film = Film(self.bytes.clone());
        let mut d = TsDemuxer::open(film, HeapAllocator, Limits::default()).unwrap();
        if fold {
            d.set_fold_clock_restarts(true);
        }
        d
    }

    /// The same with folding from the first packet on.
    fn open_folded(&self) -> TsDemuxer<Film, HeapAllocator> {
        let mut options = OpenOptions::default();
        options.fold_clock_restarts = true;
        let film = Film(self.bytes.clone());
        TsDemuxer::open_with(film, HeapAllocator, Limits::default(), &options).unwrap()
    }

    /// Times of a track, with the place of each packet.
    fn times(&self, fold: bool, pid: u16) -> Vec<(u64, i64)> {
        let mut d = self.open(fold);
        rest(&mut d, pid)
    }
}

fn rest(d: &mut TsDemuxer<Film, HeapAllocator>, pid: u16) -> Vec<(u64, i64)> {
    std::iter::from_fn(|| d.read_packet().unwrap())
        .filter(|p| p.track_id == u32::from(pid))
        .map(|p| (p.pos, p.pts.unwrap()))
        .collect()
}

/// Every packet a tenth of a second after the one before, except for one step.
fn assert_even(times: &[(u64, i64)], wanted: usize) {
    assert_eq!(times.len(), wanted);
    let odd: Vec<_> = times
        .windows(2)
        .map(|w| (w[0].1, w[1].1 - w[0].1))
        .filter(|w| w.1 != 9_000)
        .collect();
    assert!(
        odd.is_empty() || matches!(odd[..], [(_, 1..=9_000)]),
        "{odd:?}"
    );
}

#[test]
fn a_new_clock_keeps_its_offset_when_it_comes_to_the_old_times() {
    let mut s = Stream::new(1);
    s.play(SOUND[0], 90 * SECOND..100 * SECOND + 45_000, false);
    s.play(SOUND[0], 0..130 * SECOND, true);
    assert_even(&s.times(true, SOUND[0]), 105 + 1300);
}

#[test]
fn a_short_jump_back_gives_one_offset() {
    let mut s = Stream::new(1);
    s.play(SOUND[0], 90 * SECOND..100 * SECOND, false);
    s.play(SOUND[0], 95 * SECOND + 45_000..110 * SECOND, true);
    assert_even(&s.times(true, SOUND[0]), 100 + 145);
}

/// Sound of the old clock that comes shortly behind the break keeps its place. A long jump counts
/// without an announcement too.
#[test]
fn stragglers_of_the_old_clock_keep_their_times() {
    for flag in [true, false] {
        let mut s = Stream::new(1);
        for i in 0..100 {
            s.sound(SOUND[0], 90 * SECOND + i * 9_000, false);
            if i >= 5 {
                s.sound(MORE_SOUND, 90 * SECOND + (i - 5) * 9_000, false);
            }
        }
        for i in 0..100 {
            s.sound(SOUND[0], i * 9_000, flag && i == 0);
            let late = 90 * SECOND + (i + 95) * 9_000;
            s.sound(
                MORE_SOUND,
                if i < 5 { late } else { (i - 5) * 9_000 },
                false,
            );
        }
        assert_even(&s.times(true, SOUND[0]), 200);
        assert_even(&s.times(true, MORE_SOUND), 195);
    }
}

#[test]
fn programs_have_clocks_of_their_own() {
    let mut s = Stream::new(2);
    for i in 0..200 {
        s.sound(SOUND[0], 10 * SECOND + i * 9_000, i == 100);
        s.sound(SOUND[1], 1000 * SECOND + i * 9_000, false);
    }
    for pid in SOUND {
        assert_eq!(s.times(true, pid), s.times(false, pid));
        assert_even(&s.times(true, pid), 200);
    }
    // A break in one of them leaves the other alone.
    for i in 0..200 {
        s.sound(SOUND[0], 500 * SECOND + i * 9_000, i == 0);
        s.sound(SOUND[1], 1020 * SECOND + i * 9_000, false);
    }
    assert_even(&s.times(true, SOUND[0]), 400);
    assert_eq!(s.times(true, SOUND[1]), s.times(false, SOUND[1]));
}

/// Only the PID with the clock of the program can announce a break, and not for long.
#[test]
fn a_flag_counts_for_two_seconds_on_the_clock_pid() {
    let gap = |flagged: u16, after: u64| {
        let mut s = Stream::new(1);
        s.play(SOUND[0], 10 * SECOND..20 * SECOND, false);
        s.sound(flagged, 20 * SECOND, true);
        let start = if flagged == SOUND[0] { 9_000 } else { 0 };
        s.play(SOUND[0], 20 * SECOND + start..(20 + after) * SECOND, false);
        s.play(SOUND[0], 50 * SECOND..60 * SECOND, false);
        let times = s.times(true, SOUND[0]);
        times.windows(2).map(|w| w[1].1 - w[0].1).max().unwrap()
    };
    assert_eq!(gap(SOUND[0], 1), 9_000);
    assert_eq!(gap(SOUND[0], 3), 27 * SECOND as i64 + 9_000);
    assert_eq!(gap(MORE_SOUND, 1), 29 * SECOND as i64 + 9_000);
}

/// A single damaged time moves only its own packet.
#[test]
fn one_wrong_time_changes_nothing_else() {
    let mut s = Stream::new(1);
    s.play(SOUND[0], 100 * SECOND..110 * SECOND, false);
    s.sound(SOUND[0], 5000 * SECOND, false);
    s.play(SOUND[0], 110 * SECOND + 9_000..150 * SECOND, false);
    let (mut folded, mut plain) = (s.times(true, SOUND[0]), s.times(false, SOUND[0]));
    let (moved, _) = (folded.remove(100), plain.remove(100));
    assert_eq!(folded, plain);
    assert!((110 * SECOND as i64 - moved.1).abs() <= 9_000);
}

/// The opening reads ahead, and a new connection opens again.
#[test]
fn a_break_right_at_the_start() {
    let mut s = Stream::new(1);
    s.play(SOUND[0], 90 * SECOND..90 * SECOND + 45_000, false);
    s.play(SOUND[0], 0..20 * SECOND, true);
    let mut d = s.open_folded();
    assert_even(&rest(&mut d, SOUND[0]), 205);
    d.resume(Film(s.bytes.clone()), Timeline::Continues)
        .unwrap();
    assert_even(&rest(&mut d, SOUND[0]), 205);
}

/// Folding is off unless somebody asks for it, so a seek agrees with reading through.
#[test]
fn times_of_the_file_with_and_without_a_seek() {
    let mut s = Stream::new(1);
    s.play(SOUND[0], 10 * SECOND..20 * SECOND + 45_000, false);
    s.pad(5000);
    s.play(SOUND[0], 100 * SECOND..110 * SECOND, true);
    let all = s.times(false, SOUND[0]);
    assert_eq!(all[104].1, 20 * SECOND as i64 + 36_000);
    assert_eq!(all[105].1, 100 * SECOND as i64);
    let mut d = s.open(false);
    let landed = d.seek(5_000_000_000).unwrap();
    let after = rest(&mut d, SOUND[0]);
    assert!(!after.is_empty() && after.len() < 100);
    assert_eq!(after, all[all.len() - after.len()..]);
    let landed_us = after[0].1 * 100 / 9;
    assert_eq!(landed, SeekOutcome::Done { landed_us });
}
