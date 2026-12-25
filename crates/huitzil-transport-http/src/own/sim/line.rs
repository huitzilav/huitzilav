// SPDX-License-Identifier: MPL-2.0
//! Shared bottleneck link (server -> client) with drop-tail queue and random loss.
//! Client -> server carries only propagation delay.

use super::{Rng, Time};
use std::collections::VecDeque;

/// Parameters of a network line.
#[derive(Clone, Copy, Debug)]
pub(super) struct LineSpec {
    /// Bottleneck rate in bits per second (server -> client).
    pub(super) rate_bps: f64,
    /// One-way propagation delay in nanoseconds (half of RTT).
    pub(super) one_way_ns: Time,
    /// Maximum packets waiting in the bottleneck queue.
    pub(super) queue_pkts: usize,
    /// Independent per-packet random drop probability in [0, 1].
    pub(super) loss: f64,
}

/// Scheduled change to a line's characteristics.
#[derive(Clone, Copy, Debug)]
pub(super) struct LineChange {
    pub(super) at: Time,
    pub(super) spec: LineSpec,
}

/// Shared bottleneck queue used by all connections on the same line.
pub(super) struct Line {
    spec: LineSpec,
    changes: VecDeque<LineChange>,
    /// Time when the link finishes serializing all queued packets.
    free_at: Time,
    /// Departure times (end of serialization) for packets currently in the queue.
    queue: VecDeque<Time>,
    /// The last arrivals down and up. A line that gets shorter keeps the order.
    last: (Time, Time),
}

impl Line {
    pub(super) fn new(spec: LineSpec, mut changes: Vec<LineChange>) -> Self {
        changes.sort_by_key(|c| c.at);
        Self {
            spec,
            changes: changes.into(),
            free_at: 0,
            queue: VecDeque::new(),
            last: (0, 0),
        }
    }

    fn apply_changes(&mut self, now: Time) {
        while let Some(c) = self.changes.front() {
            if c.at <= now {
                self.spec = c.spec;
                self.changes.pop_front();
            } else {
                break;
            }
        }
    }

    pub(super) fn one_way_ns(&mut self, now: Time) -> Time {
        self.apply_changes(now);
        self.spec.one_way_ns
    }

    /// Client -> server arrival time (propagation delay only).
    pub(super) fn up_arrival(&mut self, now: Time) -> Time {
        self.apply_changes(now);
        self.last.1 = self.last.1.max(now + self.spec.one_way_ns);
        self.last.1
    }

    /// Enqueue a server -> client packet of `wire_bytes` at `now`.
    /// Returns `Some(arrival_time)` or `None` if dropped by queue overflow or random loss.
    pub(super) fn send_down(&mut self, now: Time, wire_bytes: u64, rng: &mut Rng) -> Option<Time> {
        self.apply_changes(now);
        while let Some(&depart) = self.queue.front() {
            if depart <= now {
                self.queue.pop_front();
            } else {
                break;
            }
        }
        if self.queue.len() >= self.spec.queue_pkts {
            return None;
        }
        let tx_ns = ((wire_bytes as f64 * 8.0 / self.spec.rate_bps) * 1e9).ceil() as Time;
        let depart = self.free_at.max(now) + tx_ns;
        self.free_at = depart;
        self.queue.push_back(depart);
        if rng.chance(self.spec.loss) {
            return None;
        }
        self.last.0 = self.last.0.max(depart + self.spec.one_way_ns);
        Some(self.last.0)
    }
}
