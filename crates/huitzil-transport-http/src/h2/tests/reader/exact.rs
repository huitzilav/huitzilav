// SPDX-License-Identifier: MPL-2.0
//! Over both protocols: a landing inside a cell, then reads from before it (HTTP-D71), and how much
//! of what was read stays (HTTP-D115).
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

#[test]
fn a_host_may_keep_less_of_what_was_read() {
    const MIB: u64 = 1 << 20;
    for mode in [Mode::One, Mode::Normal] {
        // The start of the file always stays, and 1 MiB may be loaded ahead.
        for (history, least, most) in [(16, 14, 18), (2, 1, 4)] {
            let server = Server::new(mode);
            let r = server.reader_with(|cfg| cfg.history_bytes = history << 20);
            assert_eq!(r.open(), Ok(SIZE));
            for at in 0..24 {
                check(&r, at * MIB, MIB);
                let kept = r.stats().cached_bytes;
                assert!(kept <= most * MIB, "{mode:?} {at}: {kept}");
            }
            assert!(r.stats().cached_bytes >= least * MIB, "{mode:?}");
            assert_eq!(r.resident(12 * MIB, 1000), history == 16, "{mode:?}");
            check(&r, 12 * MIB, MIB);
        }
    }
}
