// SPDX-License-Identifier: MPL-2.0
/// Red, green, blue and alpha, the first three multiplied by alpha.
pub type Rgba = [u8; 4];

pub fn premultiply([r, g, b, a]: Rgba) -> Rgba {
    let m = |c: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
    [m(r), m(g), m(b), a]
}

/// Video-range YCbCr to premultiplied RGB with the matrix of BT.709 or BT.601.
pub fn from_ycbcr(y: u8, cb: u8, cr: u8, a: u8, hd: bool) -> Rgba {
    // IMG-D04, BT.709 and BT.601 through H.273 table 4.
    let (kr, kb) = if hd { (0.2126, 0.0722) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let y = (f32::from(y) - 16.0) * 255.0 / 219.0;
    let cb = (f32::from(cb) - 128.0) * 255.0 / 224.0;
    let cr = (f32::from(cr) - 128.0) * 255.0 / 224.0;
    let r = y + 2.0 * (1.0 - kr) * cr;
    let b = y + 2.0 * (1.0 - kb) * cb;
    let g = (y - kr * r - kb * b) / kg;
    // The cast stops at 0 and 255.
    premultiply([r.round() as u8, g.round() as u8, b.round() as u8, a])
}
