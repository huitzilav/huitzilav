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

/// Video-range BT.2020 PQ YCbCr (UHD Blu-ray PGS) to premultiplied SDR sRGB,
/// scaled against BT.2408 graphics white (203 cd/m²).
pub fn from_ycbcr_pq(y: u8, cb: u8, cr: u8, a: u8) -> Rgba {
    // BT.2020 non-constant luminance matrix (H.273 table 4: Kr=0.2627, Kb=0.0593).
    const KR: f32 = 0.2627;
    const KB: f32 = 0.0593;
    const KG: f32 = 1.0 - KR - KB;
    let y_n = ((f32::from(y) - 16.0) / 219.0).clamp(0.0, 1.0);
    let cb_n = ((f32::from(cb) - 128.0) / 224.0).clamp(-0.5, 0.5);
    let cr_n = ((f32::from(cr) - 128.0) / 224.0).clamp(-0.5, 0.5);
    let r_pq = (y_n + 2.0 * (1.0 - KR) * cr_n).clamp(0.0, 1.0);
    let b_pq = (y_n + 2.0 * (1.0 - KB) * cb_n).clamp(0.0, 1.0);
    let g_pq = ((y_n - KR * r_pq - KB * b_pq) / KG).clamp(0.0, 1.0);

    // ST 2084 PQ EOTF -> linear cd/m² normalized to 203 nits (BT.2408 graphics white).
    let [r2020, g2020, b2020] = [r_pq, g_pq, b_pq].map(pq_eotf_203);

    // Linear BT.2020 -> Linear BT.709 (ITU-R BT.2087).
    let r709 = (1.6605 * r2020 - 0.5876 * g2020 - 0.0728 * b2020).clamp(0.0, 1.0);
    let g709 = (-0.1246 * r2020 + 1.1329 * g2020 - 0.0083 * b2020).clamp(0.0, 1.0);
    let b709 = (-0.0182 * r2020 - 0.1006 * g2020 + 1.1187 * b2020).clamp(0.0, 1.0);

    let [r, g, b] = [r709, g709, b709].map(linear_to_srgb_u8);
    premultiply([r, g, b, a])
}

fn pq_eotf_203(v: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 32.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 128.0;
    const C3: f32 = 2392.0 / 128.0;
    if v <= 0.0 {
        return 0.0;
    }
    let p = v.powf(1.0 / M2);
    let num = (p - C1).max(0.0);
    let den = (C2 - C3 * p).max(1e-6);
    let linear_10k = (num / den).powf(1.0 / M1);
    (linear_10k * (10_000.0 / 203.0)).clamp(0.0, 1.0)
}

fn linear_to_srgb_u8(v: f32) -> u8 {
    let s = if v <= 0.003_130_8 {
        12.92 * v
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s.clamp(0.0, 1.0) * 255.0).round() as u8
}
