// SPDX-License-Identifier: MPL-2.0
//! Simulated skip and film readers that drive `State::cursor`, `State::copy`, and `State::consumed`.

use super::{Rng, Time};
use crate::own::plan::{CELL, State};

const READ_STEP: u64 = 16 << 10;
const SKIP_PERCENTS: [u64; 8] = [40, 50, 20, 80, 35, 65, 10, 90];
/// How far apart quick skips are, and how much of each place is read.
const QUICK_STEP: u64 = 40_000_000;
const QUICK_READ: u64 = 64 << 10;

/// Outcome of one skip (first byte, 256 KiB, 1 MiB, 4 MiB in milliseconds).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SkipTimes {
    pub(super) first_ms: f64,
    pub(super) k256_ms: f64,
    pub(super) m1_ms: f64,
    pub(super) m4_ms: f64,
}

/// Summary metrics for a simulation run.
#[derive(Clone, Debug, Default)]
pub(super) struct RunStats {
    pub(super) skips: Vec<SkipTimes>,
    pub(super) standstill_ms: f64,
    pub(super) bytes_received: u64,
    pub(super) max_conns: usize,
    pub(super) total_conns: usize,
}

/// Workload driven against the planner.
#[derive(Clone, Debug)]
pub(super) enum Workload {
    Skips {
        file_size: u64,
        ahead: u64,
        between_rate_bps: f64,
        between_dur_ns: Time,
        /// Skips in quick succession before each one that counts.
        quick: u64,
    },
    Film {
        file_size: u64,
        ahead: u64,
        film_rate_bps: f64,
        duration_ns: Time,
        queue_ns: Time,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipPhase {
    FirstMiB,
    Last64K,
    Quick,
    Burst,
    Between,
    Done,
}

/// Reader state machine for either the Skip or Film workload.
pub(super) struct Reader(ReaderKind);

enum ReaderKind {
    Skips {
        file_size: u64,
        between_rate_bps: f64,
        between_dur_ns: Time,
        quick: u64,
        phase: SkipPhase,
        offset: u64,
        phase_read: u64,
        skip_idx: usize,
        /// Where the skip ends, and how many places on the way are left.
        goal: u64,
        stops: u64,
        skip_start: Time,
        cur: SkipTimes,
        phase_end: Time,
        next_read_at: Time,
        rng: Rng,
    },
    Film {
        file_size: u64,
        film_rate_bps: f64,
        duration_ns: Time,
        queue_cap_bytes: f64,
        offset: u64,
        started: bool,
        play_start: Time,
        last_update: Time,
        queue_bytes: f64,
        standstill_ns: Time,
        done: bool,
    },
}

/// Reads on, up to `goal` bytes in this phase. False if nothing is there yet.
fn read(state: &mut State, offset: &mut u64, done: &mut u64, goal: u64) -> bool {
    let mut scratch = [0u8; READ_STEP as usize];
    let want = READ_STEP.min(goal - *done) as usize;
    let cursor = state.cursor(*offset);
    let n = state.copy(*offset, &mut scratch[..want]) as u64;
    if n == 0 {
        state.demand = Some((*offset, want as u64));
        return false;
    }
    *offset += n;
    *done += n;
    state.consumed(cursor, *offset, n);
    state.demand = None;
    true
}

/// Skips land anywhere, not just where a request would start.
fn place(file_size: u64, percent: u64, rng: &mut Rng) -> u64 {
    file_size * percent / 100 + rng.next_u64() % CELL
}

impl Reader {
    /// The pauses between skips vary with `seed`, or all runs on a clean line would be the same.
    pub(super) fn new(w: &Workload, seed: u64) -> Self {
        Self(match *w {
            Workload::Skips {
                file_size,
                between_rate_bps,
                between_dur_ns,
                quick,
                ..
            } => ReaderKind::Skips {
                file_size,
                between_rate_bps,
                between_dur_ns,
                quick,
                phase: SkipPhase::FirstMiB,
                offset: 0,
                phase_read: 0,
                skip_idx: 0,
                goal: 0,
                stops: 0,
                skip_start: 0,
                cur: SkipTimes::default(),
                phase_end: 0,
                next_read_at: 0,
                rng: Rng::new(seed),
            },
            Workload::Film {
                file_size,
                film_rate_bps,
                duration_ns,
                queue_ns,
                ..
            } => ReaderKind::Film {
                file_size,
                film_rate_bps,
                duration_ns,
                queue_cap_bytes: (film_rate_bps / 8.0) * (queue_ns as f64 / 1e9),
                offset: 0,
                started: false,
                play_start: 0,
                last_update: 0,
                queue_bytes: 0.0,
                standstill_ns: 0,
                done: false,
            },
        })
    }

    pub(super) fn is_done(&self) -> bool {
        match &self.0 {
            ReaderKind::Skips { phase, .. } => *phase == SkipPhase::Done,
            ReaderKind::Film { done, .. } => *done,
        }
    }

    /// Advance the reader as far as buffered data allows. Returns an optional future wakeup time.
    pub(super) fn step(
        &mut self,
        now: Time,
        state: &mut State,
        stats: &mut RunStats,
        trace: bool,
    ) -> Option<Time> {
        let mut scratch = [0u8; READ_STEP as usize];
        match &mut self.0 {
            ReaderKind::Skips {
                file_size,
                between_rate_bps,
                between_dur_ns,
                quick,
                phase,
                offset,
                phase_read,
                skip_idx,
                goal: place_at,
                stops,
                skip_start,
                cur,
                phase_end,
                next_read_at,
                rng,
            } => loop {
                match *phase {
                    SkipPhase::Done => return None,
                    SkipPhase::FirstMiB => {
                        let goal = (1 << 20).min(*file_size);
                        if *phase_read >= goal {
                            *phase = SkipPhase::Last64K;
                            *offset = file_size.saturating_sub(64 << 10);
                            *phase_read = 0;
                            continue;
                        }
                        if !read(state, offset, phase_read, goal) {
                            return None;
                        }
                    }
                    SkipPhase::Last64K => {
                        let goal = (64 << 10).min(*file_size);
                        if *phase_read >= goal {
                            *skip_idx = 0;
                            *place_at = place(*file_size, SKIP_PERCENTS[0], rng);
                            *stops = *quick;
                            *phase = SkipPhase::Quick;
                            *phase_read = QUICK_READ;
                            continue;
                        }
                        if !read(state, offset, phase_read, goal) {
                            return None;
                        }
                    }
                    SkipPhase::Quick => {
                        if *phase_read >= QUICK_READ {
                            *offset = *place_at - *stops * QUICK_STEP;
                            *phase_read = 0;
                            if *stops > 0 {
                                *stops -= 1;
                                continue;
                            }
                            *phase = SkipPhase::Burst;
                            *skip_start = now;
                            *cur = SkipTimes::default();
                            if trace {
                                eprintln!(
                                    "{:8.1} ms  SKIP #{} -> {}% (off {} MiB)",
                                    now as f64 / 1e6,
                                    *skip_idx + 1,
                                    SKIP_PERCENTS[*skip_idx],
                                    *offset >> 20
                                );
                            }
                            continue;
                        }
                        if !read(state, offset, phase_read, QUICK_READ) {
                            return None;
                        }
                    }
                    SkipPhase::Burst => {
                        let goal = (4 << 20).min(file_size.saturating_sub(*offset));
                        if *phase_read >= goal {
                            cur.m4_ms = (now - *skip_start) as f64 / 1e6;
                            stats.skips.push(*cur);
                            if trace {
                                eprintln!(
                                    "{:8.1} ms  SKIP #{} done: {:.0}/{:.0}/{:.0}/{:.0} ms",
                                    now as f64 / 1e6,
                                    *skip_idx + 1,
                                    cur.first_ms,
                                    cur.k256_ms,
                                    cur.m1_ms,
                                    cur.m4_ms
                                );
                            }
                            if *skip_idx + 1 >= SKIP_PERCENTS.len() {
                                *phase = SkipPhase::Done;
                                state.demand = None;
                                return None;
                            }
                            *phase = SkipPhase::Between;
                            let part = 0.75 + 0.5 * rng.next_f64();
                            *phase_end = now + (*between_dur_ns as f64 * part) as Time;
                            *next_read_at = now;
                            continue;
                        }
                        let before = *phase_read;
                        if !read(state, offset, phase_read, goal) {
                            return None;
                        }
                        let dt = (now - *skip_start) as f64 / 1e6;
                        if before == 0 {
                            cur.first_ms = dt;
                        }
                        if before < (256 << 10) && *phase_read >= (256 << 10) {
                            cur.k256_ms = dt;
                        }
                        if before < (1 << 20) && *phase_read >= (1 << 20) {
                            cur.m1_ms = dt;
                        }
                    }
                    SkipPhase::Between => {
                        if now >= *phase_end {
                            *skip_idx += 1;
                            *place_at = place(*file_size, SKIP_PERCENTS[*skip_idx], rng);
                            *stops = *quick;
                            *phase = SkipPhase::Quick;
                            *phase_read = QUICK_READ;
                            continue;
                        }
                        if now < *next_read_at {
                            return Some((*next_read_at).min(*phase_end));
                        }
                        if *offset >= *file_size {
                            return Some(*phase_end);
                        }
                        let want = READ_STEP.min(*file_size - *offset) as usize;
                        let cursor = state.cursor(*offset);
                        let n = state.copy(*offset, &mut scratch[..want]);
                        if n == 0 {
                            state.demand = Some((*offset, want as u64));
                            return Some(*phase_end);
                        }
                        *offset += n as u64;
                        state.consumed(cursor, *offset, n as u64);
                        state.demand = None;
                        let step_ns = ((n as f64 * 8.0 / *between_rate_bps) * 1e9).round() as Time;
                        *next_read_at = (*next_read_at).max(now) + step_ns.max(1);
                    }
                }
            },
            ReaderKind::Film {
                file_size,
                film_rate_bps,
                duration_ns,
                queue_cap_bytes,
                offset,
                started,
                play_start,
                last_update,
                queue_bytes,
                standstill_ns,
                done,
            } => {
                if *done {
                    return None;
                }
                let rate_bytes_per_ns = (*film_rate_bps / 8.0) / 1e9;
                if *started {
                    let dt = now.saturating_sub(*last_update);
                    if dt > 0 {
                        let need = dt as f64 * rate_bytes_per_ns;
                        if *queue_bytes >= need {
                            *queue_bytes -= need;
                        } else {
                            let played_ns = (*queue_bytes / rate_bytes_per_ns) as Time;
                            *standstill_ns += dt.saturating_sub(played_ns);
                            *queue_bytes = 0.0;
                        }
                        *last_update = now;
                    }
                    if now.saturating_sub(*play_start) >= *duration_ns {
                        *done = true;
                        stats.standstill_ms = *standstill_ns as f64 / 1e6;
                        state.demand = None;
                        return None;
                    }
                }

                // Refill the player's 500 ms queue from the transport buffer.
                while *queue_bytes < *queue_cap_bytes && *offset < *file_size {
                    let want = READ_STEP.min(*file_size - *offset) as usize;
                    let cursor = state.cursor(*offset);
                    let n = state.copy(*offset, &mut scratch[..want]);
                    if n == 0 {
                        state.demand = Some((*offset, want as u64));
                        break;
                    }
                    *offset += n as u64;
                    *queue_bytes += n as f64;
                    state.consumed(cursor, *offset, n as u64);
                    state.demand = None;
                }

                if !*started {
                    if *queue_bytes >= *queue_cap_bytes || *offset >= *file_size {
                        *started = true;
                        *play_start = now;
                        *last_update = now;
                    } else {
                        return None;
                    }
                }

                let end_at = *play_start + *duration_ns;
                if *queue_bytes >= *queue_cap_bytes {
                    // Wake up once 16 KiB has drained so we can read the next chunk.
                    let drain_ns = (READ_STEP as f64 / rate_bytes_per_ns).ceil() as Time;
                    Some((now + drain_ns.max(1)).min(end_at))
                } else {
                    Some(end_at)
                }
            }
        }
    }
}
