// SPDX-License-Identifier: MPL-2.0
//! Benchmark cases, percentile aggregation, and the `sim_table` ignored test runner.

use super::client::{RunStats, Workload, run_sim};
use super::line::{LineChange, LineSpec};
use super::server::{CdnConfig, NetConfig};
use super::{MS, SEC};
use std::sync::Mutex;
use std::time::Instant;

const FILE_SIZE: u64 = 6 << 30;
const AHEAD_STD: u64 = 32 << 20;
const AHEAD_LARGE: u64 = 64 << 20;

#[derive(Clone, Debug)]
pub(super) struct Case {
    pub(super) name: &'static str,
    pub(super) net: NetConfig,
    pub(super) workload: Workload,
}

impl Case {
    /// The line or the server changes between the second and the third skip.
    fn changes(&self) -> bool {
        !self.net.line_changes.is_empty() || self.net.later.is_some()
    }
}

fn line(rtt_ms: u64, rate_mbps: f64, queue_pkts: usize, loss: f64) -> LineSpec {
    LineSpec {
        rate_bps: rate_mbps * 1e6,
        one_way_ns: (rtt_ms * MS) / 2,
        queue_pkts,
        loss,
    }
}

fn skip_case(
    name: &'static str,
    net: NetConfig,
    between_mbps: f64,
    between_ms: u64,
    ahead: u64,
) -> Case {
    Case {
        name,
        net,
        workload: Workload::Skips {
            file_size: FILE_SIZE,
            ahead,
            between_rate_bps: between_mbps * 1e6,
            between_dur_ns: between_ms * MS,
            quick: 0,
        },
    }
}

/// The same line, but each skip is the fourth in quick succession.
fn quick(name: &'static str, mut case: Case) -> Case {
    case.name = name;
    if let Workload::Skips { quick, .. } = &mut case.workload {
        *quick = 3;
    }
    case
}

fn film_case(
    name: &'static str,
    rtt_ms: u64,
    rate_mbps: f64,
    loss: f64,
    think_ms: u64,
    film_mbps: f64,
) -> Case {
    Case {
        name,
        net: NetConfig {
            line: line(rtt_ms, rate_mbps, 1000, loss),
            line_changes: Vec::new(),
            slow_start_after_idle: false,
            think_ns: think_ms * MS,
            later: None,
            open_ns: 0,
            cold: None,
            forgets: None,
            cdn: None,
        },
        workload: Workload::Film {
            file_size: FILE_SIZE,
            ahead: AHEAD_LARGE,
            film_rate_bps: film_mbps * 1e6,
            duration_ns: 25 * SEC,
            queue_ns: 500 * MS,
        },
    }
}

fn film_with(name: &'static str, net: NetConfig, film_mbps: f64) -> Case {
    Case {
        name,
        net,
        workload: Workload::Film {
            file_size: FILE_SIZE,
            ahead: AHEAD_LARGE,
            film_rate_bps: film_mbps * 1e6,
            duration_ns: 25 * SEC,
            queue_ns: 500 * MS,
        },
    }
}

pub(super) fn all_cases() -> Vec<Case> {
    let a = line(50, 100.0, 600, 0.0);
    let c = line(130, 300.0, 3300, 0.0);
    let edge = line(60, 500.0, 3000, 0.0);
    let plain = |l, ssai| NetConfig {
        line: l,
        line_changes: Vec::new(),
        slow_start_after_idle: ssai,
        think_ns: 0,
        later: None,
        open_ns: 0,
        cold: None,
        forgets: None,
        cdn: None,
    };
    let cdn = |origin| NetConfig {
        line: edge,
        line_changes: Vec::new(),
        slow_start_after_idle: true,
        think_ns: 0,
        later: None,
        open_ns: 0,
        cold: None,
        forgets: None,
        cdn: Some(CdnConfig {
            origin,
            origin_changes: Vec::new(),
            origin_slow_start_after_idle: true,
        }),
    };

    let far = |edge, origin| NetConfig {
        line: edge,
        line_changes: Vec::new(),
        slow_start_after_idle: true,
        think_ns: 0,
        later: None,
        open_ns: 0,
        cold: None,
        forgets: None,
        cdn: Some(CdnConfig {
            origin,
            origin_changes: Vec::new(),
            origin_slow_start_after_idle: true,
        }),
    };
    let think = |l, ms: u64| NetConfig {
        line: l,
        line_changes: Vec::new(),
        slow_start_after_idle: false,
        think_ns: ms * MS,
        later: None,
        open_ns: 0,
        cold: None,
        forgets: None,
        cdn: None,
    };
    let late = |net, ms: u64| NetConfig {
        open_ns: ms * MS,
        ..net
    };

    // The first request for a part takes one to three seconds.
    let cold = |net| NetConfig {
        cold: Some((SEC, 3 * SEC)),
        ..net
    };
    let forgets = |net| NetConfig {
        forgets: Some(10 * SEC),
        ..net
    };

    let near = line(20, 100.0, 1700, 0.0);
    let further = line(60, 100.0, 1700, 0.0);
    let away = line(200, 100.0, 1700, 0.0);
    // From one line to another, with a server that needs `ms` for each request.
    let turns = |name, from, to, ms| {
        let at = 8 * SEC;
        let mut net = think(from, ms);
        net.line_changes = vec![LineChange { at, spec: to }];
        skip_case(name, net, 40.0, 5000, AHEAD_STD)
    };
    // The server needs `later` milliseconds from some moment on.
    let slows = |name, l, ms, later: u64| {
        let mut net = think(l, ms);
        net.later = Some((8 * SEC, later * MS));
        skip_case(name, net, 40.0, 5000, AHEAD_STD)
    };

    let mut cases = vec![
        turns("Y1", near, away, 0),
        turns("Y2", near, line(100, 100.0, 1700, 0.0), 0),
        turns("Y3", further, away, 0),
        turns("Y4", away, near, 0),
        turns("Y5", a, line(50, 50.0, 600, 0.0), 0),
        turns("Y6", near, away, 100),
        turns("Y7", near, away, 30),
        slows("Z1", further, 0, 75),
        slows("Z2", further, 0, 200),
        slows("Z3", near, 0, 100),
        slows("Z4", further, 100, 300),
        skip_case("A", plain(a, false), 8.0, 600, AHEAD_STD),
        skip_case("B", plain(a, true), 8.0, 4000, AHEAD_STD),
        skip_case("C", plain(c, false), 8.0, 600, AHEAD_STD),
        skip_case("D", plain(c, true), 8.0, 4000, AHEAD_STD),
        skip_case(
            "E",
            plain(line(10, 100.0, 300, 0.0), false),
            8.0,
            600,
            AHEAD_STD,
        ),
        skip_case(
            "F",
            plain(line(50, 100.0, 600, 0.0002), false),
            8.0,
            600,
            AHEAD_STD,
        ),
        skip_case(
            "G",
            plain(line(50, 100.0, 600, 0.002), false),
            8.0,
            600,
            AHEAD_STD,
        ),
        skip_case(
            "H",
            plain(line(50, 100.0, 600, 0.01), false),
            8.0,
            600,
            AHEAD_STD,
        ),
        skip_case(
            "I",
            plain(line(50, 20.0, 200, 0.0), false),
            8.0,
            600,
            AHEAD_STD,
        ),
        skip_case(
            "I2",
            late(plain(line(50, 20.0, 200, 0.0), false), 40),
            8.0,
            600,
            AHEAD_STD,
        ),
        skip_case(
            "I3",
            late(plain(line(50, 20.0, 200, 0.0), false), 200),
            8.0,
            600,
            AHEAD_STD,
        ),
        skip_case("J", plain(c, true), 8.0, 600, AHEAD_STD),
        skip_case(
            "V",
            cdn(line(150, 40.0, 1200, 0.0)),
            20.0,
            1500,
            AHEAD_LARGE,
        ),
        skip_case(
            "W",
            cdn(line(150, 150.0, 3000, 0.0)),
            20.0,
            1500,
            AHEAD_LARGE,
        ),
        skip_case(
            "X",
            cdn(line(150, 100.0, 3000, 0.0005)),
            20.0,
            1500,
            AHEAD_LARGE,
        ),
        skip_case(
            "P",
            far(line(26, 500.0, 3000, 0.0), line(104, 500.0, 6000, 0.0)),
            20.0,
            1500,
            AHEAD_LARGE,
        ),
        skip_case(
            "Q",
            far(line(26, 500.0, 3000, 0.0), line(104, 500.0, 6000, 0.0)),
            20.0,
            4000,
            AHEAD_LARGE,
        ),
        skip_case(
            "R",
            far(line(26, 100.0, 700, 0.0), line(104, 1000.0, 9000, 0.0)),
            20.0,
            1500,
            AHEAD_LARGE,
        ),
        skip_case("S", think(a, 100), 20.0, 1500, AHEAD_LARGE),
        skip_case("T", think(a, 300), 20.0, 2000, AHEAD_LARGE),
        skip_case(
            "U",
            far(line(26, 500.0, 3000, 0.0002), line(104, 500.0, 6000, 0.0)),
            20.0,
            1500,
            AHEAD_LARGE,
        ),
        skip_case(
            "K",
            plain(line(200, 50.0, 900, 0.0), true),
            8.0,
            4000,
            AHEAD_STD,
        ),
        skip_case(
            "L",
            plain(line(50, 100.0, 600, 0.002), true),
            8.0,
            4000,
            AHEAD_STD,
        ),
        skip_case(
            "M",
            plain(line(136, 500.0, 6000, 0.0001), true),
            8.0,
            4000,
            AHEAD_STD,
        ),
        // The first skip comes right after opening, while the speed still doubles.
        skip_case("O", plain(away, false), 40.0, 1500, AHEAD_STD),
        // The buffer of a console is still filling at each skip, with much under way (HTTP-D74).
        skip_case(
            "N",
            plain(line(130, 200.0, 3300, 0.0001), true),
            8.0,
            2500,
            180 << 20,
        ),
        skip_case("C1", cold(plain(a, false)), 8.0, 600, AHEAD_STD),
        skip_case(
            "C2",
            cold(plain(line(50, 100.0, 600, 0.002), false)),
            8.0,
            600,
            AHEAD_STD,
        ),
        // Every skip meets connections that are dead.
        skip_case("D1", forgets(plain(a, false)), 8.0, 10_000, AHEAD_STD),
        skip_case("D2", forgets(think(a, 300)), 8.0, 10_000, AHEAD_STD),
        film_with("C3", cold(plain(line(80, 100.0, 1000, 0.001), false)), 15.0),
        film_with(
            "D3",
            forgets(think(line(50, 100.0, 1000, 0.001), 300)),
            15.0,
        ),
        film_case("F0", 200, 100.0, 0.0, 0, 40.0),
        film_case("F1", 80, 100.0, 0.001, 0, 30.0),
        film_with(
            "F4",
            far(line(26, 100.0, 700, 0.001), line(104, 1000.0, 9000, 0.0)),
            30.0,
        ),
        film_case("F5", 80, 100.0, 0.001, 300, 15.0),
        film_case("F6", 80, 100.0, 0.005, 0, 15.0),
        film_case("F7", 50, 20.0, 0.0, 0, 30.0),
        film_case("F8", 50, 35.0, 0.0, 0, 30.0),
        film_case("F9", 50, 35.0, 0.0002, 100, 30.0),
        film_case("F2", 80, 100.0, 0.001, 100, 30.0),
        film_case("F3", 80, 100.0, 0.005, 100, 15.0),
    ];
    for (name, like) in [
        ("A3", "A"),
        ("P3", "P"),
        ("S3", "S"),
        ("V3", "V"),
        ("W3", "W"),
    ] {
        let case = cases.iter().find(|c| c.name == like).unwrap().clone();
        cases.push(quick(name, case));
    }
    cases
}

pub(super) fn percentile(vals: &mut [f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(f64::total_cmp);
    let idx = ((vals.len() - 1) as f64 * p).round() as usize;
    vals[idx.min(vals.len() - 1)]
}

#[derive(Default)]
pub(super) struct Summary {
    pub(super) med: [f64; 4],
    pub(super) p90: [f64; 4],
    /// The slowest skip until 4 MiB were there.
    pub(super) worst: f64,
    pub(super) standstill_med_ms: f64,
    pub(super) mean: f64,
    pub(super) standstill_p90_ms: f64,
    pub(super) bytes_med: u64,
    pub(super) conns_med: usize,
    pub(super) conns_max: usize,
}

pub(super) fn summarize(runs: &[RunStats]) -> Summary {
    let mut t0 = Vec::new();
    let mut t1 = Vec::new();
    let mut t2 = Vec::new();
    let mut t3 = Vec::new();
    let mut stalls = Vec::new();
    let mut bytes = Vec::new();
    let mut conns = Vec::new();
    let mut conns_max = 0usize;

    for r in runs {
        for s in &r.skips {
            t0.push(s.first_ms);
            t1.push(s.k256_ms);
            t2.push(s.m1_ms);
            t3.push(s.m4_ms);
        }
        stalls.push(r.standstill_ms);
        bytes.push(r.bytes_received as f64);
        conns.push(r.max_conns as f64);
        conns_max = conns_max.max(r.total_conns);
    }

    Summary {
        med: [
            percentile(&mut t0, 0.5),
            percentile(&mut t1, 0.5),
            percentile(&mut t2, 0.5),
            percentile(&mut t3, 0.5),
        ],
        p90: [
            percentile(&mut t0, 0.9),
            percentile(&mut t1, 0.9),
            percentile(&mut t2, 0.9),
            percentile(&mut t3, 0.9),
        ],
        worst: percentile(&mut t3, 1.0),
        mean: stalls.iter().sum::<f64>() / stalls.len().max(1) as f64,
        standstill_med_ms: percentile(&mut stalls, 0.5),
        standstill_p90_ms: percentile(&mut stalls, 0.9),
        bytes_med: percentile(&mut bytes, 0.5) as u64,
        conns_med: percentile(&mut conns, 0.5).round() as usize,
        conns_max,
    }
}

#[test]
#[ignore]
fn sim_table() {
    let started = Instant::now();
    let cases_filter: Option<Vec<String>> = std::env::var("CASES").ok().map(|v| {
        v.split(',')
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let runs: usize = std::env::var("RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20)
        .max(1);
    let protos: Vec<bool> = match std::env::var("H").ok().as_deref() {
        Some("1") => vec![false],
        Some("2") => vec![true],
        _ => {
            #[cfg(feature = "http2")]
            {
                vec![false, true]
            }
            #[cfg(not(feature = "http2"))]
            {
                vec![false]
            }
        }
    };
    let trace = std::env::var("TRACE").ok().as_deref() == Some("1");

    let cases: Vec<Case> = all_cases()
        .into_iter()
        .filter(|c| {
            cases_filter
                .as_ref()
                .is_none_or(|f| f.iter().any(|k| k == c.name))
        })
        .collect();

    // Build flat list of (case_idx, proto_idx, seed) jobs for bounded 4-thread pool.
    let mut jobs = Vec::new();
    for ci in 0..cases.len() {
        for (pi, &h2) in protos.iter().enumerate() {
            let one = std::env::var("SEED")
                .ok()
                .and_then(|s| s.parse::<u64>().ok());
            for seed in one.map_or(1..=(runs as u64), |s| s..=s) {
                jobs.push((ci, pi, h2, seed));
            }
        }
    }

    let results: Mutex<Vec<Vec<Vec<RunStats>>>> =
        Mutex::new(vec![vec![Vec::new(); protos.len()]; cases.len()]);
    let next_job = Mutex::new(0usize);
    let threads = if trace { 1 } else { 4.min(jobs.len().max(1)) };

    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let idx = {
                        let mut g = next_job.lock().unwrap();
                        let cur = *g;
                        if cur >= jobs.len() {
                            break;
                        }
                        *g += 1;
                        cur
                    };
                    let (ci, pi, h2, seed) = jobs[idx];
                    let c = &cases[ci];
                    let mut r = run_sim(&c.net, h2, &c.workload, seed, trace);
                    if c.changes() {
                        r.skips.drain(..2);
                    }
                    if std::env::var("EACH").is_ok() {
                        println!(
                            "each {} {} {seed} {:.0} conns {} {:?}",
                            c.name,
                            if h2 { 2 } else { 1 },
                            r.standstill_ms,
                            r.total_conns,
                            r.skips.iter().map(|s| s.m4_ms as u64).collect::<Vec<_>>()
                        );
                    }
                    results.lock().unwrap()[ci][pi].push(r);
                }
            });
        }
    });

    let results = results.into_inner().unwrap();
    println!(
        "{:<4} {:<4} {:<23} {:<23} {:<15} {:>9} {:>10}",
        "Case", "H", "Median (ms)", "P90 (ms)", "Standstill", "MiB", "Conns(a/t)"
    );
    println!("{}", "-".repeat(94));
    for (ci, c) in cases.iter().enumerate() {
        let is_film = matches!(c.workload, Workload::Film { .. });
        for (pi, &h2) in protos.iter().enumerate() {
            let sum = summarize(&results[ci][pi]);
            let h_label = if h2 { "H2" } else { "H1" };
            let med = if is_film {
                "-".to_string()
            } else {
                format!(
                    "{:.0}/{:.0}/{:.0}/{:.0}",
                    sum.med[0], sum.med[1], sum.med[2], sum.med[3]
                )
            };
            let p90 = if is_film {
                "-".to_string()
            } else {
                format!(
                    "{:.0}/{:.0}/{:.0}/{:.0}",
                    sum.p90[0], sum.p90[1], sum.p90[2], sum.p90[3]
                )
            };
            let stall = if is_film {
                format!(
                    "mean {:5.0} median {:5.0} p90 {:5.0}",
                    sum.mean, sum.standstill_med_ms, sum.standstill_p90_ms
                )
            } else {
                format!("worst {:.0}", sum.worst)
            };
            println!(
                "{:<4} {:<4} {:<23} {:<23} {:<15} {:>9.1} {:>4}/{:<5}",
                c.name,
                h_label,
                med,
                p90,
                stall,
                sum.bytes_med as f64 / (1024.0 * 1024.0),
                sum.conns_med,
                sum.conns_max
            );
        }
    }
    println!(
        "Done in {:.2} s ({} runs/case, {} threads)",
        started.elapsed().as_secs_f64(),
        runs,
        threads
    );
}
