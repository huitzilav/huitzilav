// SPDX-License-Identifier: MPL-2.0
//! Discrete-event network simulator for the HTTP/1.1 and HTTP/2 request planners.
//!
//! Drives the real planner (`plan::State`, `speed::Speed`, `multiplex::Planner`) against a
//! simulated TCP, shared-bottleneck, plain-server, CDN, and HTTP/2 model in virtual time.
//! Used both for fast regression tests (`tests.rs`) and for exploring rule changes without
//! running multi-minute live network benchmarks.
//!
//! Print the full comparison table in release mode:
//! ```text
//! cargo test --release -p huitzil-transport-http --all-features sim_table -- --ignored --nocapture
//! ```
//!
//! Environment variables for `sim_table`:
//! - `CASES`: comma-separated case names (e.g. `CASES=A,G,F1`); default runs all cases.
//! - `RUNS`: seeds per case (`1..=RUNS`), default `20`.
//! - `H`: protocol filter (`1` for HTTP/1.1, `2` for HTTP/2); default runs both.
//! - `SEED`: run a single specific seed instead of `1..=RUNS`.
//! - `EACH`: when set, print one summary line per seed (standstill, connections, 4 MiB skip times).
//! - `TRACE`: set to `1` to log reader skips, planner decisions, and connection events.
//!
//! Checked against real-line runs (clean 100 Mbit/s 50 ms, far 200 ms, 0.1 % loss, slow 20 Mbit/s,
//! slow server / CDN, and 30 Mbit/s film playback): simulated skip and standstill numbers track
//! real-line measurements within roughly 20 % (or 30 ms) on clean lines and within ~35 % on lossy
//! lines. It is a coarse model (simplified TCP congestion control, no mid-stream connection drops
//! or truncated 206 answers), so verify meaningful rule changes on real lines rather than trusting
//! the simulator alone.
//!
//! What matters behind a CDN (`origin.rs`, seen with Caddy): it keeps few connections to the server,
//! shares them among its clients and uses the one that worked last. If a client closes a connection
//! during an answer, the one behind it closes as well, and a new one starts slowly.

use std::time::{Duration, Instant};

mod cases;
mod client;
mod h1;
#[cfg(feature = "http2")]
mod h2;
mod line;
mod origin;
mod reader;
mod server;
mod tcp;
mod tests;

/// Simulated time in nanoseconds since the start of a run.
pub(super) type Time = u64;

pub(super) const MS: Time = 1_000_000;
pub(super) const SEC: Time = 1_000_000_000;

pub(super) fn to_instant(base: Instant, t: Time) -> Instant {
    base + Duration::from_nanos(t)
}

/// Deterministic SplitMix64 generator so every seed reproduces the exact same run.
#[derive(Clone, Copy)]
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }

    pub(super) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(super) fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }

    pub(super) fn chance(&mut self, p: f64) -> bool {
        p > 0.0 && self.next_f64() < p
    }
}
