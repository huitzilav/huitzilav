// SPDX-License-Identifier: MPL-2.0
//! Unit tests for the TCP/line model and fast planner regression tests.

use super::cases::{all_cases, summarize};
use super::client::run_sim;
use super::line::{Line, LineSpec};
use super::tcp::{Ack, MSS, Segment, TcpConn};
use super::{MS, Rng, SEC, Time};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TcpEv {
    Seg(Segment),
    Ack(Ack),
    Timer(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    at: Time,
    seq: u64,
    ev: TcpEv,
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.at
            .cmp(&other.at)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

/// Drive a single `TcpConn` over a `Line` until `total_bytes` are delivered or `max_time` elapses.
fn run_tcp_bulk(spec: LineSpec, total_bytes: u64, max_time: Time, seed: u64) -> (u64, Time) {
    let mut line = Line::new(spec, Vec::new());
    let mut tcp = TcpConn::new(false, false, 0);
    let mut rng = Rng::new(seed);
    let mut q: BinaryHeap<Reverse<Entry>> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut push = |q: &mut BinaryHeap<Reverse<Entry>>, at: Time, ev: TcpEv| {
        seq += 1;
        q.push(Reverse(Entry { at, seq, ev }));
    };

    let mut written = 0u64;
    let mut delivered = 0u64;
    let mut segs = Vec::new();

    let feed = |tcp: &mut TcpConn, written: &mut u64| {
        let want = total_bytes.saturating_sub(*written);
        let can = want.min(tcp.free_send_buf());
        if can > 0 {
            tcp.write(can, *written + can == total_bytes);
            *written += can;
        }
    };

    feed(&mut tcp, &mut written);
    tcp.send_ready(0, &mut segs);
    for seg in segs.drain(..) {
        if let Some(arr) = line.send_down(0, seg.wire_bytes, &mut rng) {
            push(&mut q, arr, TcpEv::Seg(seg));
        }
    }
    if let Some((t, g)) = tcp.take_timer() {
        push(&mut q, t, TcpEv::Timer(g));
    }

    let mut last_t = 0;
    while let Some(Reverse(e)) = q.pop() {
        if e.at > max_time {
            last_t = max_time;
            break;
        }
        last_t = e.at;
        match e.ev {
            TcpEv::Seg(seg) => {
                let (ack, n) = tcp.on_segment(seg);
                delivered += n;
                if delivered >= total_bytes {
                    return (delivered, e.at);
                }
                let arr = line.up_arrival(e.at);
                push(&mut q, arr, TcpEv::Ack(ack));
            }
            TcpEv::Ack(ack) => {
                segs.clear();
                tcp.on_ack(e.at, ack, &mut segs);
                feed(&mut tcp, &mut written);
                tcp.send_ready(e.at, &mut segs);
                for seg in segs.drain(..) {
                    if let Some(arr) = line.send_down(e.at, seg.wire_bytes, &mut rng) {
                        push(&mut q, arr, TcpEv::Seg(seg));
                    }
                }
                if let Some((t, g)) = tcp.take_timer() {
                    push(&mut q, t, TcpEv::Timer(g));
                }
            }
            TcpEv::Timer(g) => {
                segs.clear();
                tcp.on_timer(e.at, g, &mut segs);
                for seg in segs.drain(..) {
                    if let Some(arr) = line.send_down(e.at, seg.wire_bytes, &mut rng) {
                        push(&mut q, arr, TcpEv::Seg(seg));
                    }
                }
                if let Some((t, g2)) = tcp.take_timer() {
                    push(&mut q, t, TcpEv::Timer(g2));
                }
            }
        }
    }
    (delivered, last_t)
}

/// RFC 5681, section 3.1: when the same data times out again, the threshold stays.
#[test]
fn a_second_timeout_keeps_the_threshold() {
    let mut tcp = TcpConn::new(false, false, 0);
    tcp.write(1 << 20, true);
    tcp.send_ready(0, &mut Vec::new());
    let mut seen = Vec::new();
    for _ in 0..3 {
        let (at, epoch) = tcp.take_timer().unwrap();
        tcp.on_timer(at, epoch, &mut Vec::new());
        assert_eq!(tcp.cwnd, MSS);
        seen.push(tcp.ssthresh);
    }
    assert!(seen[0] > 2 * MSS);
    assert_eq!(seen, [seen[0]; 3]);
}

/// RFC 8985, section 7.3: after a probe the timeout starts again, so that its answer can come first.
#[test]
fn a_probe_repairs_a_lost_tail() {
    let mut tcp = TcpConn::new(false, false, 0);
    let (mut segs, mut now, mut resent) = (Vec::new(), 0, 0);
    // Everything arrives and is confirmed 200 ms later, until 640 packets are under way.
    while tcp.cwnd < 640 * MSS {
        tcp.write(tcp.cwnd, true);
        tcp.send_ready(now, &mut segs);
        now += 200 * MS;
        for seg in std::mem::take(&mut segs) {
            let (ack, _) = tcp.on_segment(seg);
            tcp.on_ack(now, ack, &mut segs);
        }
    }
    let before = tcp.cwnd;
    tcp.write(before, true);
    tcp.send_ready(now, &mut segs);
    let lost = segs.split_off(segs.len() - 100);
    let mut way = vec![(now + 200 * MS, segs)];
    while tcp.buffered() > 0 {
        let timer = tcp.take_timer().or(tcp.armed());
        let mut out = Vec::new();
        match timer {
            Some((at, epoch)) if way.first().is_none_or(|w| at < w.0) => {
                now = at;
                tcp.on_timer(now, epoch, &mut out);
            }
            _ => {
                let (at, segs) = way.remove(0);
                now = at;
                for seg in segs {
                    let (ack, _) = tcp.on_segment(seg);
                    tcp.on_ack(now, ack, &mut out);
                }
            }
        }
        resent += out.len();
        if !out.is_empty() {
            way.push((now + 200 * MS, out));
        }
    }
    assert!(tcp.cwnd * 2 > before, "{} of {before} left", tcp.cwnd);
    assert!(resent <= lost.len() + 1, "{resent} packets sent again");
}

#[test]
fn tcp_clean_line_reaches_rate() {
    let spec = LineSpec {
        rate_bps: 100e6,
        one_way_ns: 25 * MS,
        queue_pkts: 600,
        loss: 0.0,
    };
    let (bytes, dur) = run_tcp_bulk(spec, 25 << 20, 3 * SEC, 1);
    let mbps = (bytes as f64 * 8.0) / (dur as f64 / 1e9) / 1e6;
    assert!(
        mbps > 80.0 && mbps < 100.0,
        "expected clean 100 Mbit/s line to reach >80 Mbit/s, got {mbps:.1} Mbit/s"
    );
}

#[test]
fn tcp_cold_start_1mib_matches_doubling() {
    // 50 ms RTT, 1 Gbit/s (no bottleneck). IW = 10 pkts (~14.5 KB).
    // Flights: 10, 20, 40, 80, 160, 320, 640 => cumulative 10, 30, 70, 150, 310, 630, 1270 pkts.
    // 1 MiB = 725 packets -> needs 6 RTTs + 1 one-way (~325 ms).
    let spec = LineSpec {
        rate_bps: 1e9,
        one_way_ns: 25 * MS,
        queue_pkts: 10_000,
        loss: 0.0,
    };
    let (bytes, dur) = run_tcp_bulk(spec, 1 << 20, 2 * SEC, 1);
    assert_eq!(bytes, 1 << 20);
    let ms = dur as f64 / 1e6;
    assert!(
        (300.0..=380.0).contains(&ms),
        "expected 1 MiB cold start in ~325 ms (6.5 RTT), got {ms:.1} ms"
    );
}

#[test]
fn tcp_loss_throughput_matches_mathis() {
    // 50 ms RTT, 1% loss on a fast line: Mathis = 1.2 * 1448 / 0.05 / sqrt(0.01) ~= 347.5 KB/s.
    let p = 0.01;
    let rtt = 0.050;
    let spec = LineSpec {
        rate_bps: 500e6,
        one_way_ns: 25 * MS,
        queue_pkts: 5000,
        loss: p,
    };
    let mut sum_bps = 0.0;
    for seed in 1..=5 {
        let (bytes, dur) = run_tcp_bulk(spec, 50 << 20, 10 * SEC, seed);
        sum_bps += bytes as f64 / (dur as f64 / 1e9);
    }
    let avg_bps = sum_bps / 5.0;
    let expected = 1.2 * MSS as f64 / rtt / p.sqrt();
    let ratio = avg_bps / expected;
    assert!(
        (1.0 / 1.5..=1.5).contains(&ratio),
        "expected throughput near {expected:.0} B/s (within 1.5x), got {avg_bps:.0} B/s (ratio {ratio:.2})"
    );
}

#[test]
fn sim_is_deterministic_for_same_seed() {
    let cases = all_cases();
    let case_g = cases.iter().find(|c| c.name == "G").unwrap();
    // Short lossy film so determinism exercises the RNG and planner without adding >10 s in debug.
    let short = super::client::Workload::Film {
        file_size: 100 << 20,
        ahead: 16 << 20,
        film_rate_bps: 30e6,
        duration_ns: 2 * SEC,
        queue_ns: 2 * SEC,
    };
    let r1 = run_sim(&case_g.net, false, &short, 42, false);
    let r2 = run_sim(&case_g.net, false, &short, 42, false);
    assert_eq!(r1.bytes_received, r2.bytes_received);
    assert_eq!(r1.total_conns, r2.total_conns);
    assert_eq!(r1.standstill_ms.to_bits(), r2.standstill_ms.to_bits());
}

#[derive(Clone, Copy)]
enum Metric {
    K256,
    M1,
    M4,
    Standstill,
}

impl Metric {
    fn label(self) -> &'static str {
        match self {
            Metric::K256 => "256 KiB",
            Metric::M1 => "1 MiB",
            Metric::M4 => "4 MiB",
            Metric::Standstill => "standstill",
        }
    }
}

struct Limit {
    case: &'static str,
    http2: bool,
    metric: Metric,
    max_ms: f64,
}

/// Regression limits (~30% above current 3-seed median for skips, >= 500 ms above mean for films).
///
/// The full 11-case set takes ~72 s in a debug build; we drop the heaviest cases
/// (A, C, K, L, S, F1, F2) rather than dropping seeds so every remaining case still
/// runs 3 seeds and all `sim::` tests stay comfortably under 15 s in debug.
const LIMITS: &[Limit] = &[
    // Lossy line (G): multi-connection trial and recovery after skips.
    Limit {
        case: "G",
        http2: false,
        metric: Metric::M1,
        max_ms: 550.0,
    },
    Limit {
        case: "G",
        http2: false,
        metric: Metric::M4,
        max_ms: 1120.0,
    },
    Limit {
        case: "G",
        http2: true,
        metric: Metric::M4,
        max_ms: 1040.0,
    },
    // A console's buffer still fills (N): little under way and a second request at a skip.
    // Without them 256 KiB take 350 ms, and with only one of them 310 or 204 ms.
    Limit {
        case: "N",
        http2: true,
        metric: Metric::K256,
        max_ms: 240.0,
    },
    Limit {
        case: "N",
        http2: true,
        metric: Metric::M1,
        max_ms: 360.0,
    },
    // Slow/full clean line (I): full-line probe without over-opening connections.
    Limit {
        case: "I",
        http2: false,
        metric: Metric::K256,
        max_ms: 330.0,
    },
    Limit {
        case: "I",
        http2: false,
        metric: Metric::M4,
        max_ms: 2480.0,
    },
    Limit {
        case: "I",
        http2: true,
        metric: Metric::M4,
        max_ms: 2430.0,
    },
    // Sudden RTT jump film (F6): RTT rise detection and H2 reserve-connection ping.
    Limit {
        case: "F6",
        http2: false,
        metric: Metric::Standstill,
        max_ms: 500.0,
    },
    Limit {
        case: "F6",
        http2: true,
        metric: Metric::Standstill,
        max_ms: 1800.0,
    },
    // Lossy film (F3, HTTP/1.1): multi-connection ramp-up to avoid standstill.
    Limit {
        case: "F3",
        http2: false,
        metric: Metric::Standstill,
        max_ms: 1560.0,
    },
    // Every connection forgotten (D2, 0.3 s per request; D3 the same with a film): the server's own
    // time counts once.
    Limit {
        case: "D2",
        http2: false,
        metric: Metric::M4,
        max_ms: 1050.0,
    },
    Limit {
        case: "D3",
        http2: false,
        metric: Metric::Standstill,
        max_ms: 500.0,
    },
    Limit {
        case: "D2",
        http2: true,
        metric: Metric::M4,
        max_ms: 1030.0,
    },
    Limit {
        case: "D3",
        http2: true,
        metric: Metric::Standstill,
        max_ms: 700.0,
    },
    // Cloud storage (C1), 1 to 3 s for each new part: the request stays in place.
    Limit {
        case: "C1",
        http2: false,
        metric: Metric::M4,
        max_ms: 3600.0,
    },
    Limit {
        case: "C1",
        http2: true,
        metric: Metric::M4,
        max_ms: 3300.0,
    },
    // Slow first answer (I2): asked once more before the line is full.
    Limit {
        case: "I2",
        http2: true,
        metric: Metric::M4,
        max_ms: 2000.0,
    },
];

#[test]
fn planner_regression_table() {
    const SEEDS: [u64; 3] = [1, 2, 3];
    let cases = all_cases();

    // Collect unique (case, http2) pairs active under current features so shared rows run once.
    let mut pairs: Vec<(&'static str, bool)> = Vec::new();
    for row in LIMITS {
        if row.http2 && !cfg!(feature = "http2") {
            continue;
        }
        let key = (row.case, row.http2);
        if !pairs.contains(&key) {
            pairs.push(key);
        }
    }

    let mut jobs: Vec<(usize, u64)> = Vec::new();
    for (pi, _) in pairs.iter().enumerate() {
        for seed in SEEDS {
            jobs.push((pi, seed));
        }
    }

    let results: std::sync::Mutex<Vec<Vec<super::client::RunStats>>> =
        std::sync::Mutex::new(vec![Vec::new(); pairs.len()]);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8)
        .min(jobs.len().max(1));

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= jobs.len() {
                        break;
                    }
                    let (pi, seed) = jobs[idx];
                    let (name, http2) = pairs[pi];
                    let c = cases.iter().find(|c| c.name == name).unwrap();
                    let r = run_sim(&c.net, http2, &c.workload, seed, false);
                    results.lock().unwrap()[pi].push(r);
                }
            });
        }
    });

    let all_runs = results.into_inner().unwrap();
    let summaries: Vec<_> = all_runs.iter().map(|runs| summarize(runs)).collect();

    let mut over = Vec::new();
    for row in LIMITS {
        if row.http2 && !cfg!(feature = "http2") {
            continue;
        }
        let pi = pairs
            .iter()
            .position(|&k| k == (row.case, row.http2))
            .unwrap();
        let sum = &summaries[pi];
        let got = match row.metric {
            Metric::K256 => sum.med[1],
            Metric::M1 => sum.med[2],
            Metric::M4 => sum.med[3],
            Metric::Standstill => sum.mean,
        };
        if got > row.max_ms {
            let proto = if row.http2 { "H2" } else { "H1" };
            over.push(format!(
                "{} {} {}: {:.0} ms > limit {:.0} ms",
                row.case,
                proto,
                row.metric.label(),
                got,
                row.max_ms
            ));
        }
    }

    assert!(
        over.is_empty(),
        "planner regression(s):\n  {}",
        over.join("\n  ")
    );
}
