// SPDX-License-Identifier: MPL-2.0
use super::*;

/// HTTP-D120, with the times and amounts that were measured.
#[test]
fn what_waits_for_others() {
    let ms = Duration::from_millis;
    let waits = |known, mib: f64, needed, round| {
        behind_others(ms(known), (mib * 1048576.) as u64, ms(needed), ms(round))
    };
    assert!(waits(190, 2., 2, 40), "Kestrel");
    assert!(waits(2_500, 14., 2, 26), "Kestrel, 26 ms and 40 Mbit/s");
    assert!(!waits(8, 0.03, 2, 40), "Caddy");
    assert!(!waits(221, 1.03, 2, 26), "nginx with 1 MiB ready");
    assert!(!waits(140, 2., 2, 40), "the first packet was lost");
    assert!(!waits(450, 4., 200, 40), "every answer takes a while");
    assert!(!waits(2_500, 0.5, 2, 40), "nothing else came either");
}
