// SPDX-License-Identifier: MPL-2.0
use super::*;

#[test]
fn outlined_lines() {
    if Command::new("fc-match").arg("--version").output().is_err() {
        return;
    }
    let mut fonts = Fonts::new().unwrap();
    let one = fonts.bitmap("HuitzilAV", 640, 360);
    let (pixels, _) = one.pixels.as_chunks::<4>();
    assert!(pixels.iter().any(|p| p[0] > 128));
    assert!(pixels.iter().any(|p| p[0] == 0 && p[3] > 128));
    assert!(fonts.bitmap("One\nTwo", 640, 360).height > one.height);
    assert!(fonts.bitmap(&"wrapping ".repeat(20), 640, 360).height > one.height);
    assert!(fonts.bitmap(&"W".repeat(100), 640, 360).height > one.height);
    fonts.bitmap("\u{10ffff}", 640, 360);
}
