// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{Packet, Rational, Track};
use std::fmt::{Display, Write};

pub fn quote(s: &str) -> String {
    let mut out = String::new();
    write_str(&mut out, s);
    out
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Default)]
pub struct Fields(Vec<(String, String)>);
impl Fields {
    pub fn value(&mut self, k: &str, v: impl Display) {
        self.0.push((k.into(), v.to_string()))
    }
    pub fn string(&mut self, k: &str, v: &str) {
        self.value(k, quote(v))
    }
    pub fn time(&mut self, key: &str, us: Option<i64>) {
        self.value(
            &format!("{key}_us"),
            us.map_or("null".into(), |v| v.to_string()),
        );
        self.value(
            &format!("{key}_s"),
            us.map_or("null".into(), |v| format!("{:.6}", v as f64 / 1e6)),
        );
    }
    pub fn render(&self, json: bool) -> String {
        let fields = self
            .0
            .iter()
            .map(|(k, v)| {
                if json {
                    format!("\"{k}\":{v}")
                } else {
                    format!("{k}={v}")
                }
            })
            .collect::<Vec<_>>();
        if json {
            format!("{{{}}}", fields.join(","))
        } else {
            fields.join(" ")
        }
    }
}

pub fn micros(t: i64, tb: Rational) -> Option<i64> {
    (i128::from(t) * i128::from(tb.num) * 1_000_000)
        .checked_div(i128::from(tb.den))?
        .try_into()
        .ok()
}

fn side_entry(kind: &str, id: u64, mapping_type: u64, size: usize) -> String {
    let mut entry = Fields::default();
    entry.string("kind", kind);
    entry.value("id", id);
    entry.value("mapping_type", mapping_type);
    entry.value("size", size);
    entry.render(true)
}

pub fn track(t: &Track, refined: Option<huitzil_core::AudioProfile>) -> Fields {
    let mut f = Fields::default();
    f.value("id", t.id);
    if !t.block_addition_mappings.is_empty() {
        let entries = t
            .block_addition_mappings
            .iter()
            .map(|m| side_entry("BlockMapping", m.id, m.mapping_type, m.extra_data.len()))
            .collect::<Vec<_>>();
        f.value(
            "block_addition_mappings",
            format!("[{}]", entries.join(",")),
        );
    }
    f.string("kind", &format!("{:?}", t.kind));
    f.string("codec", &format!("{:?}", t.codec.codec));
    if let Some(v) = &t.codec.video {
        f.value("width", v.width);
        f.value("height", v.height);
        if let Some(r) = v.frame_rate {
            f.string("frame_rate", &format!("{}/{}", r.num, r.den))
        }
        if let Some(order) = v.field_order {
            f.string("field_order", &format!("{order:?}"))
        }
    }
    if let Some(profile) = refined.or_else(|| t.codec.audio.and_then(|a| a.profile)) {
        f.string("profile", &format!("{profile:?}"));
    }
    if let Some(a) = t.codec.audio {
        f.value("sample_rate", a.sample_rate);
        f.value("channels", a.channels);
    }
    if let Some(lang) = &t.language {
        f.string("language", lang)
    }
    f.value("default", t.default);
    f.value("forced", t.forced);
    f.string(
        "time_base",
        &format!("{}/{}", t.time_base.num, t.time_base.den),
    );
    f
}

pub fn packet(p: &Packet, tb: Rational) -> Fields {
    let mut f = Fields::default();
    f.value("track", p.track_id);
    f.time("pts", p.pts.and_then(|x| micros(x, tb)));
    f.time("dts", p.dts.and_then(|x| micros(x, tb)));
    f.time("duration", micros(p.duration, tb));
    f.value("size", p.data.len());
    f.value("keyframe", p.keyframe);
    f.value("pos", p.pos);
    if !p.side_data.is_empty() {
        let entries = p
            .side_data
            .iter()
            .map(|m| side_entry(&format!("{:?}", m.kind), m.id, m.mapping_type, m.data.len()))
            .collect::<Vec<_>>();
        f.value("side_data", format!("[{}]", entries.join(",")));
    }
    f
}
