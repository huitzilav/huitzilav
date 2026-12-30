// SPDX-License-Identifier: MPL-2.0
//! The packets of a track in the order of their start: those that were read already, and those that wait for their time.
use crate::{Error, Format, SideData};
use std::{any::Any, collections::VecDeque};

// IMG-D01
pub const MAX_WAITING_BYTES: usize = 32 << 20;
pub const MAX_WAITING_PACKETS: usize = 1 << 16;
// IMG-D07
const MAX_PLAYED_BYTES: usize = 4 << 20;
const MAX_PLAYED_PACKETS: usize = 4096;
/// So many packets lie between two saved states of a format.
const SAVE_EVERY: usize = 256;

pub struct Waiting {
    pub start: i64,
    pub end: Option<i64>,
    pub data: Vec<u8>,
    pub side_data: Vec<SideData>,
    /// It doesn't come from `push`, so a reset has to leave it here.
    pub own: bool,
    /// The app knows already that something is wrong with it.
    pub reported: bool,
}
impl Waiting {
    pub fn new(start: i64, end: Option<i64>, data: Vec<u8>) -> Self {
        Self {
            start,
            end,
            data,
            side_data: vec![],
            own: false,
            reported: false,
        }
    }
    pub fn bytes(&self) -> usize {
        self.data.len() + self.side_data.iter().map(|s| s.data.len()).sum::<usize>()
    }
}

/// How many packets of `push` there are, and their size.
#[derive(Default)]
pub struct Tally {
    pub packets: usize,
    pub bytes: usize,
}
impl Tally {
    fn add(&mut self, w: &Waiting) {
        if !w.own {
            self.packets += 1;
            self.bytes += w.bytes();
        }
    }
    fn remove(&mut self, w: &Waiting) {
        if !w.own {
            self.packets -= 1;
            self.bytes -= w.bytes();
        }
    }
}

/// What reading the packets up to a time has led to.
pub struct CaughtUp {
    /// The time is before that of a packet that was read already.
    pub back: bool,
    /// Whether the last packet could be read.
    pub readable: bool,
    /// Its error, unless it was reported before.
    pub error: Option<Error>,
}

#[derive(Default)]
pub struct Timeline {
    packets: VecDeque<Waiting>,
    /// How many of them were read.
    next: usize,
    pub waiting: Tally,
    played: Tally,
    /// States of the format, each with the number of packets that it has read.
    saved: Vec<(usize, Box<dyn Any + Send>)>,
    /// The format has read packets that lie beyond `next`.
    ahead: bool,
}

impl Timeline {
    /// Packets that stay for good, also after a reset.
    pub fn own(mut packets: Vec<Waiting>) -> Self {
        packets.sort_by_key(|w| w.start);
        for w in &mut packets {
            w.own = true;
        }
        Self {
            packets: packets.into(),
            ..Self::default()
        }
    }

    pub fn insert(&mut self, w: Waiting) {
        let at = self.packets.partition_point(|x| x.start <= w.start);
        if at < self.next {
            self.go_to(at);
            self.ahead = true;
            self.saved.retain(|s| s.0 <= at);
        }
        self.waiting.add(&w);
        self.packets.insert(at, w);
    }

    pub fn next_start(&self) -> Option<i64> {
        self.packets.get(self.next).map(|w| w.start)
    }

    /// Forgets all packets that came through `push`.
    pub fn reset(&mut self) {
        self.packets.retain(|w| w.own);
        self.next = 0;
        self.waiting = Tally::default();
        self.played = Tally::default();
        self.saved.clear();
        self.ahead = false;
    }

    /// Whether an error of the last packet was reported before. From now on it was.
    pub fn report_last(&mut self) -> bool {
        self.next
            .checked_sub(1)
            .is_some_and(|i| std::mem::replace(&mut self.packets[i].reported, true))
    }

    fn go_to(&mut self, at: usize) {
        for w in self.packets.range(at..self.next.max(at)) {
            self.played.remove(w);
            self.waiting.add(w);
        }
        for w in self.packets.range(self.next.min(at)..at) {
            self.waiting.remove(w);
            self.played.add(w);
        }
        self.next = at;
    }

    /// Puts the format into the state from which the packets before `due` have to be read, and returns the first of them.
    fn prepare(&self, format: &mut dyn Format, due: usize, back: bool) -> usize {
        // IMG-D07: a packet that stands alone makes all before it needless.
        let from = if back { 0 } else { self.next };
        let alone = (from..due).rev().find(|&i| {
            let before = i.checked_sub(1).map(|i| &self.packets[i]);
            format.stands_alone(&self.packets[i], before)
        });
        if let Some(at) = alone {
            format.rewind();
            return at;
        }
        if back {
            if let Some((at, state)) = self.saved.iter().rfind(|s| s.0 <= due) {
                format.restore(state.as_ref());
                return *at;
            }
            format.rewind();
        }
        from
    }

    /// Lets the format read all that is due. None if there is nothing new.
    pub fn catch_up(&mut self, format: &mut dyn Format, time: i64) -> Option<CaughtUp> {
        let due = self.packets.partition_point(|w| w.start <= time);
        let back = self.ahead || due < self.next;
        if !back && due == self.next {
            return None;
        }
        let first = self.prepare(format, due, back);
        self.go_to(due);
        self.ahead = false;
        let last_start = due.checked_sub(1).map(|i| self.packets[i].start);
        let mut result = Ok(());
        // IMG-D02
        for i in first..due {
            let w = &self.packets[i];
            // A step back that doesn't cross the last packet can't reach these either.
            if format.end(w) <= last_start && format.end(w).is_some() {
                continue;
            }
            result = format.read(&w.data, &w.side_data, w.start, w.end);
            let read = i + 1;
            if read >= self.saved.last().map_or(0, |s| s.0) + SAVE_EVERY
                && let Some(state) = format.save()
            {
                self.saved.push((read, state));
            }
        }
        let readable = result.is_ok();
        let error = result.err().filter(|_| !self.report_last());
        self.drop_old(format);
        Some(CaughtUp {
            back,
            readable,
            error,
        })
    }

    /// IMG-D07: bounded memory for steps back. Drops a quarter at once, so that this is seldom needed.
    fn drop_old(&mut self, format: &dyn Format) {
        let (mut packets, mut bytes) = (self.played.packets, self.played.bytes);
        if packets <= MAX_PLAYED_PACKETS && bytes <= MAX_PLAYED_BYTES {
            return;
        }
        // What the picture before the present one needs stays, however large.
        let mut alone = (0..self.next).rev().filter(|&i| {
            let before = i.checked_sub(1).map(|i| &self.packets[i]);
            format.stands_alone(&self.packets[i], before)
        });
        let last = alone.next();
        let needed = alone
            .next()
            .or(last)
            .unwrap_or(self.next)
            .min(self.next.saturating_sub(2));
        let mut n = 0;
        while n + 2 < self.next
            && (n < needed || bytes > MAX_WAITING_BYTES)
            && (packets > MAX_PLAYED_PACKETS / 4 * 3 || bytes > MAX_PLAYED_BYTES / 4 * 3)
        {
            let w = &self.packets[n];
            if !w.own {
                packets -= 1;
                bytes -= w.bytes();
            }
            n += 1;
        }
        // Packets behind a saved state still lead to the right picture.
        n = self
            .saved
            .iter()
            .map(|s| s.0)
            .find(|&at| at >= n)
            .unwrap_or(n);
        let mut i = 0;
        let (mut dropped, played) = (0, &mut self.played);
        self.packets.retain(|w| {
            i += 1;
            let keep = i > n || w.own;
            if !keep {
                dropped += 1;
                played.remove(w);
            }
            keep
        });
        self.next -= dropped;
        self.saved.retain(|s| s.0 >= n);
        for s in &mut self.saved {
            s.0 -= dropped;
        }
    }
}
