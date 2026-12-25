// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{FieldOrder, VideoParams};

pub(super) type Details = BTreeMap<&'static str, String>;
const DV: [&str; 6] = [
    "dv_profile",
    "dv_level",
    "dv_bl_signal_compatibility_id",
    "rpu_present_flag",
    "el_present_flag",
    "bl_present_flag",
];
const MASTER: [&str; 10] = [
    "green_x",
    "green_y",
    "blue_x",
    "blue_y",
    "red_x",
    "red_y",
    "white_point_x",
    "white_point_y",
    "max_luminance",
    "min_luminance",
];
const COLOR: [&str; 3] = ["color_primaries", "color_transfer", "color_space"];
const NAMES: [&str; 3] = [
    "_ bt709 _ _ bt470m bt470bg smpte170m smpte240m film bt2020 smpte428 smpte431 smpte432",
    "_ bt709 _ _ gamma22 gamma28 smpte170m smpte240m linear log100 log316 iec61966-2-4 bt1361e iec61966-2-1 bt2020-10 bt2020-12 smpte2084 smpte428 arib-std-b67",
    "gbr bt709 _ _ fcc bt470bg smpte170m smpte240m ycgco bt2020nc bt2020c smpte2085 chroma-derived-nc chroma-derived-c ictcp",
];
fn ratio(n: u32, d: u32) -> Option<String> {
    if n == 0 || d == 0 {
        return None;
    }
    let (mut a, mut b) = (n, d);
    while b != 0 {
        (a, b) = (b, a % b)
    }
    Some(format!("{}/{}", n / a, d / a))
}
pub(super) fn video(m: &mut Details, v: &VideoParams) {
    for (key, r) in [
        ("avg_frame_rate", v.frame_rate),
        ("r_frame_rate", v.frame_rate),
        ("sample_aspect_ratio", v.sample_aspect_ratio),
    ] {
        if let Some(value) = r.and_then(|r| ratio(r.num, r.den)) {
            m.insert(key, value);
        }
    }
    if let Some(order) = v.field_order {
        m.insert(
            "field_order",
            match order {
                FieldOrder::Progressive => "progressive",
                FieldOrder::TopFirst => "top",
                FieldOrder::BottomFirst => "bottom",
                FieldOrder::Interlaced => "interlaced",
            }
            .into(),
        );
    }
    if let Some(c) = v.color {
        for (i, n) in [c.primaries, c.transfer, c.matrix].into_iter().enumerate() {
            if n != 2 {
                m.insert(
                    COLOR[i],
                    NAMES[i]
                        .split_whitespace()
                        .nth(n as usize)
                        .filter(|v| *v != "_")
                        .map_or_else(|| n.to_string(), str::to_owned),
                );
            }
        }
        if let Some(full) = c.full_range {
            m.insert("color_range", if full { "pc" } else { "tv" }.into());
        }
    }
    if let Some(d) = v.mastering_display {
        let [(gx, gy), (bx, by), (rx, ry)] = d.primaries_xy;
        let (x, y) = d.white_point_xy;
        for (k, n) in MASTER.into_iter().zip([gx, gy, bx, by, rx, ry, x, y]) {
            m.insert(k, format!("{n}/50000"));
        }
        m.insert("max_luminance", format!("{}/10000", d.max_luminance));
        m.insert("min_luminance", format!("{}/10000", d.min_luminance));
    }
    if let Some(c) = v.content_light {
        m.insert("max_content", c.max_cll.to_string());
        m.insert("max_average", c.max_fall.to_string());
    }
    if let Some([_, _, a, b, c, ..]) = v.dolby_vision_config.as_deref() {
        for (k, n) in DV.into_iter().zip([
            a >> 1,
            (a & 1) << 5 | b >> 3,
            c >> 4,
            b >> 2 & 1,
            b >> 1 & 1,
            b & 1,
        ]) {
            m.insert(k, n.to_string());
        }
    }
}
pub(super) fn configuration(m: &mut Details, codec: &str, data: &[u8], engine: bool) {
    if data.is_empty() {
        return;
    }
    m.insert("extradata_present", "true".into());
    if !matches!(codec, "h264" | "hevc") {
        return;
    }
    let annex = data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]);
    let form = if annex {
        "Annex B"
    } else if data[0] != 1 {
        "unknown"
    } else if codec == "h264" {
        "avcC"
    } else {
        "hvcC"
    };
    m.insert("extradata_form", form.into());
    if !engine || form == "unknown" {
        return;
    }
    let avc = codec == "h264";
    let mut bytes;
    let p = if annex {
        let Some(start) = data.windows(4).position(|w| {
            w[..3] == [0, 0, 1]
                && if avc {
                    w[3] & 31 == 7
                } else {
                    w[3] >> 1 & 63 == 33
                }
        }) else {
            return;
        };
        bytes = Vec::new();
        for i in start + if avc { 4 } else { 6 }..data.len() {
            if data[i - 2..=i] != [0, 0, 3] {
                bytes.push(data[i]);
            }
        }
        &bytes[..]
    } else {
        &data[1..]
    };
    let Some(&level) = p.get(if avc { 2 } else { 11 }) else {
        return;
    };
    let name = if avc {
        match p[0] {
            66 if p[1] & 64 != 0 => "Constrained Baseline",
            66 => "Baseline",
            77 => "Main",
            88 => "Extended",
            100 => "High",
            110 => "High 10",
            122 => "High 4:2:2",
            244 => "High 4:4:4 Predictive",
            _ => return,
        }
    } else {
        match p[0] & 31 {
            1 => "Main",
            2 => "Main 10",
            3 => "Main Still Picture",
            4 => "Rext",
            _ => return,
        }
    };
    m.insert("profile", name.into());
    m.insert("level", level.to_string());
}
pub(super) fn engine_details(t: &Track) -> Details {
    let mut m = Details::new();
    configuration(&mut m, &codec(t.codec.codec), &t.codec.extradata, true);
    if let Some(v) = &t.codec.video {
        video(&mut m, v)
    }
    if let Some(a) = t.codec.audio {
        if let Some(b) = a.bits_per_sample.filter(|n| *n > 0) {
            m.insert("bits_per_sample", b.to_string());
        }
        if let Some(p) = a.profile {
            use huitzil_core::AudioProfile::*;
            m.insert(
                "profile",
                match p {
                    DtsCore => "DTS",
                    DtsEs => "DTS-ES",
                    Dts9624 => "DTS 96/24",
                    DtsHdHra => "DTS-HD HRA",
                    DtsHdMa => "DTS-HD MA",
                    DtsExpress => "DTS Express",
                    DtsX => "DTS-HD MA + DTS:X",
                    DtsUhd => "DTS-UHD",
                    TrueHd => "TrueHD",
                    TrueHdAtmos => "TrueHD + Dolby Atmos",
                    Eac3 => "E-AC-3",
                    Eac3Atmos => "E-AC-3 + Dolby Atmos",
                }
                .into(),
            );
        }
    }
    if let Some(l) = &t.language {
        m.insert("language", l.clone());
    }
    m
}
pub(super) fn probe_details(o: &str, frame: &str) -> Details {
    let mut m = Details::new();
    configuration(
        &mut m,
        field(o, "codec_name").unwrap_or_default(),
        &dump(o, "extradata"),
        false,
    );
    for key in COLOR.into_iter().chain(MASTER).chain(DV).chain([
        "max_content",
        "max_average",
        "language",
        "profile",
        "level",
        "color_range",
        "field_order",
        "bits_per_sample",
        "sample_aspect_ratio",
        "avg_frame_rate",
        "r_frame_rate",
    ]) {
        let Some(v) = field(o, key)
            .or_else(|| field(frame, key))
            .filter(|v| !matches!(*v, "unknown" | "unspecified" | "-99" | "0/0" | "0:1"))
        else {
            continue;
        };
        let value = match key {
            "bits_per_sample" if v == "0" => continue,
            "field_order" => match v {
                "tt" | "bt" => "top",
                "bb" | "tb" => "bottom",
                _ => v,
            }
            .into(),
            "sample_aspect_ratio" | "avg_frame_rate" | "r_frame_rate" => {
                let Some((n, d)) = v.split_once(['/', ':']) else {
                    continue;
                };
                let Some(r) = ratio(n.parse().unwrap_or_default(), d.parse().unwrap_or_default())
                else {
                    continue;
                };
                r
            }
            _ => v.into(),
        };
        m.insert(key, value);
    }
    if field(o, "codec_type") == Some("audio")
        && let Some(bits) = field(o, "bits_per_raw_sample").filter(|v| *v != "0" && *v != "unknown")
    {
        m.insert("bits_per_sample", bits.into());
    }
    if let Some(us) = field(o, "start_time").and_then(|v| v.parse::<f64>().ok()) {
        m.insert("start_time_us", format!("{:.0}", us * 1e6));
    }
    m
}
pub(super) fn micros(p: &Row, base: (u32, u32)) -> Option<i64> {
    let x = scale(p.times[0], base, 1_000_000)?;
    let d = i128::from(base.1);
    (x + x.signum() * (d / 2)).checked_div(d)?.try_into().ok()
}
