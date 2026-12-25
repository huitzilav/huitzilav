// SPDX-License-Identifier: MPL-2.0
// Local measurement only. srv <file> <ms per request> <Mbit/s or 0>: prints the port, then the counters for every line on stdin.
#![allow(dead_code)]
#[path = "../../../../crates/huitzil-bench/src/http.rs"] mod http;
#[path = "../../../../crates/huitzil-bench/src/server.rs"] mod server;
use std::{io::BufRead, path::Path, time::Duration};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mbit: u64 = a[3].parse().unwrap();
    let cfg = server::NetConfig { mode: server::Mode::Ranged, rtt: Duration::from_millis(a[2].parse().unwrap()), connect_rtt: true, trace_requests: std::env::var_os("TRACE").is_some(), rate_bps: (mbit > 0).then_some(mbit * 1_000_000) };
    let s = server::Server::serve(Path::new(&a[1]), cfg, false).unwrap();
    println!("{}", s.addr().port());
    for l in std::io::stdin().lock().lines() { if l.is_err() { break } let c = s.counts(); println!("{} {} {}", c.requests, c.bytes, c.connections); }
}
