// SPDX-License-Identifier: MPL-2.0
//! HTTP-D71 over both protocols: a landing inside a cell, then reads from before it.
use super::*;
use huitzil_core::{ByteSource, TransportHint::Landing};

#[test]
fn a_landing_starts_at_its_byte_and_reads_can_begin_before_it() {
    for mode in [Mode::One, Mode::Normal] {
        for (place, before) in [(12 << 20, 3000), (20 << 20, 200_000)] {
            let server = Server::new(mode);
            let r = server.open();
            check(&r, 0, 100_000);
            let landing = place + 40_000;
            r.view(0).hint(Landing {
                offset: landing,
                len: 100_000,
            });
            let t = Instant::now();
            while !r.resident(landing, 1000) {
                assert!(t.elapsed() < Duration::from_secs(5), "{mode:?}");
                thread::park_timeout(Duration::from_millis(5));
            }
            assert!(!r.resident(landing - 1, 1));
            check(&r, landing - before, before + 700_000);
            let seen = server.log.ranges_seen.lock().unwrap();
            assert!(seen.iter().any(|r| r.0 == landing), "{seen:?}");
        }
    }
}
