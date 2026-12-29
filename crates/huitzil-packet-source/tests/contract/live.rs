// SPDX-License-Identifier: MPL-2.0
use super::*;

#[test]
fn window_lifetime() {
    let mut script = Script::vod("fmp4");
    script.block = Some(("read", 1, 0));
    let s = Session::new(script, Config::new());
    s.ctx.wait(|g| g.blocked);
    assert_eq!(s.window().err(), Some(ARG));
    s.ctx.resume();
    let i = s.info().unwrap();
    let w = s.window().unwrap();
    assert_eq!(w.flags, ENDED);
    assert_eq!(w.newest_us - w.oldest_us, i.duration_us);
    s.cancel();
    assert_eq!(s.window().err(), Some(CANCELLED));
}
