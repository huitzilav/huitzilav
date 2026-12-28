// SPDX-License-Identifier: MPL-2.0
//! Compare each track independently of container interleaving.
use super::*;
mod payload;
mod tracks;
use huitzil_core::{CodecId, Rational};
use payload::*;
use std::collections::BTreeMap;
use tracks::*;

#[derive(Clone, Debug, Default)]
struct Row {
    pes_start: bool,
    hash: Option<String>,
    data: Vec<u8>,
    times: [Option<i64>; 3],
    size: usize,
    key: bool,
    trim: [u32; 2],
}
#[derive(Clone, Default)]
struct Stream {
    id: u32,
    kind: String,
    base: (u32, u32),
    details: Details,
    fields: [Option<String>; 6],
    extradata: Vec<u8>,
    packets: Vec<Row>,
}
fn codec(id: CodecId) -> String {
    use CodecId::*;
    match id {
        Pcm { bits: 8, .. } => "pcm_u8".into(),
        Pcm {
            bits,
            float,
            big_endian,
        } => format!(
            "pcm_{}{bits}{}",
            if float { "f" } else { "s" },
            if big_endian { "be" } else { "le" }
        ),
        Mpeg4Visual => "mpeg4".into(),
        AacLatm => "aac_latm".into(),
        PcmBluray => "pcm_bluray".into(),
        HdmvPgs => "hdmv_pgs_subtitle".into(),
        DvbSubtitle => "dvb_subtitle".into(),
        DvbTeletext => "dvb_teletext".into(),
        DvdSubtitle => "dvd_subtitle".into(),
        BinData => "bin_data".into(),
        Cea608 => "eia_608".into(),
        MsMpeg4V3 => "msmpeg4".into(),
        Unknown(_) => "unknown".into(),
        _ => format!("{id:?}").to_ascii_lowercase(),
    }
}
fn digest(data: &[u8]) -> String {
    let mut hash = Sha256::default();
    hash.update(data);
    format!("SHA256:{}", hex(&hash.finish()))
}

// OGG-D02 preserves all three Xiph-laced headers. Rebuild just the
// comment header with its original vendor, zero comments and framing bit.
fn without_comments(data: &[u8]) -> Option<Vec<u8>> {
    if !data.starts_with(&[2, 30]) {
        return None;
    }
    let mut pos = 2;
    let mut len = 0usize;
    loop {
        let n = *data.get(pos)?;
        pos += 1;
        len += usize::from(n);
        if n != 255 {
            break;
        }
    }
    let id = data.get(pos..pos + 30)?;
    let comment = data.get(pos + 30..pos + 30 + len)?;
    let setup = data.get(pos + 30 + len..)?;
    if !id.starts_with(b"\x01vorbis")
        || !comment.starts_with(b"\x03vorbis")
        || !setup.starts_with(b"\x05vorbis")
    {
        return None;
    }
    let vendor_len = u32::from_le_bytes(comment.get(7..11)?.try_into().ok()?) as usize;
    let vendor = comment.get(..11usize.checked_add(vendor_len)?)?;
    let size = vendor.len() + 5;
    let mut out = vec![2, 30];
    out.resize(2 + size / 255, 255);
    out.push((size % 255) as u8);
    out.extend_from_slice(id);
    out.extend_from_slice(vendor);
    out.extend_from_slice(&[0, 0, 0, 0, 1]);
    out.extend_from_slice(setup);
    Some(out)
}

fn representation(format: &str, l: &Stream, r: &Stream) -> Option<&'static str> {
    if l.fields[0] != r.fields[0] {
        return None;
    }
    let data = &l.extradata;
    let expected = r.fields[5].as_ref()?;
    let (reason, alternate) = match (format, l.fields[0].as_deref()?) {
        ("ts" | "hls", "h264") if data.starts_with(&[0, 0, 0, 1]) => {
            // TS-D27 emits four-byte start codes. Allow one extra zero
            // preceding the PPS only when every other byte matches.
            let pos = data
                .windows(5)
                .position(|w| w[..4] == [0, 0, 0, 1] && w[4] & 31 == 8)?;
            let mut out = data.clone();
            out.insert(pos, 0);
            ("annexb_padding", out)
        }
        ("ogg", "vorbis") => ("vorbis_comments", without_comments(data)?),
        _ => return None,
    };
    (digest(&alternate) == *expected).then_some(reason)
}

fn engine(t: &Track) -> Stream {
    let a = t.codec.audio;
    let v = t.codec.video.as_ref();
    let Rational { num, den } = t.time_base;
    Stream {
        details: engine_details(t),
        id: t.id,
        kind: format!("{:?}", t.kind).to_ascii_lowercase(),
        base: (num, den),
        fields: [
            Some(codec(t.codec.codec)),
            a.map(|p| p.sample_rate.to_string()),
            a.map(|p| p.channels.to_string()),
            v.map(|p| p.width.to_string()),
            v.map(|p| p.height.to_string()),
            (!t.codec.extradata.is_empty()).then(|| digest(&t.codec.extradata)),
        ],
        extradata: t.codec.extradata.clone(),
        packets: vec![],
    }
}

mod probe;
use probe::{META, field, probe};

fn interpolation(l: &Stream, r: &Stream, start: usize, i: usize, j: usize) -> bool {
    if i == start
        || l.base != (1, 90000)
        || r.base != l.base
        || l.fields[0].as_deref() != Some("aac")
        || l.fields[..2] != r.fields[..2]
    {
        return false;
    }
    let Some(rate) = l.fields[1]
        .as_deref()
        .and_then(|v| v.parse::<i128>().ok())
        .filter(|v| *v > 0)
    else {
        return false;
    };
    let (Some(origin), Some(a), Some(b)) = (
        r.packets[start].times[j],
        l.packets[i].times[j],
        r.packets[i].times[j],
    ) else {
        return false;
    };
    let ticks = (i - start) as i128 * 1024 * 90000;
    l.packets[start].times[j] == Some(origin)
        && ticks % rate != 0
        && i128::from(a) == i128::from(origin) + ticks / rate
        && a.abs_diff(b) == 1
}

fn scale(v: Option<i64>, base: (u32, u32), other_den: u32) -> Option<i128> {
    v.map(|n| i128::from(n) * i128::from(base.0) * i128::from(other_den))
}
#[derive(Default)]
struct Report {
    resumed: bool,
    limit: usize,
    examples: Vec<Object>,
    tracks: Vec<Object>,
    total: usize,
    same: usize,
    explained: usize,
    diffs: usize,
    summary: String,
}
impl Report {
    fn track(&mut self, format: &str, left: Option<Stream>, right: Option<Stream>) {
        let mut record = Object::new();
        let kind = left.as_ref().or(right.as_ref()).unwrap().kind.clone();
        let mut counts = BTreeMap::new();
        let mut reasons = BTreeMap::new();
        let mut metadata = vec![];
        let mut identical = 0;
        let mut diff = |index: Option<usize>,
                        field: &str,
                        a: Option<String>,
                        b: Option<String>,
                        reason: Option<&str>| {
            *counts.entry(field.to_owned()).or_insert(0usize) += 1;
            self.diffs += 1;
            if let Some(code) = reason {
                *reasons.entry(code.to_owned()).or_insert(0usize) += 1;
                self.explained += 1;
            }
            if index.is_none() || self.examples.len() < self.limit {
                let mut o = Object::new();
                o.set("track", self.tracks.len())
                    .set("packet", index)
                    .set("field", field)
                    .set("engine", a)
                    .set("ffprobe", b)
                    .set("reason", reason);
                if index.is_none() {
                    o.set(
                        "only",
                        match (&o.get("engine"), &o.get("ffprobe")) {
                            (Some(Value::Null), _) => Some("ffprobe"),
                            (_, Some(Value::Null)) => Some("engine"),
                            _ => None,
                        },
                    );
                    metadata.push(o.clone());
                }
                if self.examples.len() < self.limit {
                    self.examples.push(o);
                }
            }
        };
        record
            .set("kind", kind.as_str())
            .set("engine_id", left.as_ref().map(|t| u64::from(t.id)))
            .set("ffprobe_index", right.as_ref().map(|t| u64::from(t.id)));
        if let (Some(l), Some(r)) = (&left, &right) {
            if !self.resumed {
                for k in l
                    .details
                    .keys()
                    .chain(r.details.keys())
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    let (a, b) = (l.details.get(k), r.details.get(k));
                    if a != b && !(k == "language" && b.is_none()) {
                        diff(None, k, a.cloned(), b.cloned(), None)
                    }
                }
                for (i, k) in META.iter().enumerate() {
                    let a = &l.fields[i];
                    let b = &r.fields[i];
                    if a != b {
                        let reason = if *k == "extradata_hash" {
                            representation(format, l, r)
                        } else {
                            None
                        };
                        diff(None, k, a.clone(), b.clone(), reason)
                    }
                }
            }
        } else {
            diff(
                None,
                "track",
                left.as_ref().map(|t| t.kind.clone()),
                right.as_ref().map(|t| t.kind.clone()),
                None,
            )
        }
        let l = left.unwrap_or_default();
        let r = right.unwrap_or_default();
        let n = l.packets.len().max(r.packets.len());
        let rate = l.fields[1]
            .as_deref()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| v > 0);
        let den = i128::from(l.base.1) * i128::from(r.base.1);
        let mut pes = None;
        for i in 0..n {
            let pair = (l.packets.get(i), r.packets.get(i));
            let (Some(a), Some(b)) = pair else {
                diff(
                    Some(i),
                    "packet",
                    pair.0.map(|_| "present".into()),
                    pair.1.map(|_| "present".into()),
                    None,
                );
                continue;
            };
            if b.pes_start {
                pes = Some(i);
            }
            let mut same = true;
            for (j, k) in ["pts", "dts", "duration"].iter().enumerate() {
                let x = scale(a.times[j], l.base, r.base.1);
                let y = scale(b.times[j], r.base, l.base.1);
                if x != y {
                    same = false;
                    // Only classify a trim when the exact delta equals
                    // signalled priming or padding in the sample clock.
                    let trim_matches = || {
                        let (Some(rate), Some(x), Some(y)) = (rate, x, y) else {
                            return false;
                        };
                        let Some(delta) = x.abs_diff(y).checked_mul(u128::from(rate)) else {
                            return false;
                        };
                        [a.trim, b.trim].into_iter().any(|[start, end]| {
                            let samples =
                                i128::from(start) + if j == 2 { i128::from(end) } else { 0 };
                            delta == (samples * den) as u128
                        })
                    };
                    let reordered_avi = format == "avi"
                        && a.times[0].is_none()
                        && matches!(
                            l.fields[0].as_deref(),
                            Some("h264" | "hevc" | "mpeg4" | "mpeg1video" | "mpeg2video" | "wmv3")
                        );
                    let reason = if y.is_none() {
                        Some("ffprobe_unknown")
                    } else if j == 1
                        && x.is_none()
                        && kind == "video"
                        && (format == "mkv" || reordered_avi)
                    {
                        Some("container_no_dts")
                    } else if format == "avi" && kind == "video" && j == 0 && x.is_none() {
                        Some("avi_unknown_pts")
                    } else if kind == "audio" && trim_matches() {
                        Some("audio_trim")
                    } else if matches!(format, "hls" | "ts")
                        && j < 2
                        && pes.is_some_and(|start| interpolation(&l, &r, start, i, j))
                    {
                        Some("aac_interpolation")
                    } else if j == 2
                        && x.zip(y).is_some_and(|(a, b)| {
                            a > 0
                                && b > 0
                                && a.abs_diff(b) <= u128::from(l.base.0) * u128::from(r.base.1)
                        })
                    {
                        Some("duration_rounding")
                    } else {
                        None
                    };
                    let show =
                        |v: i128| format!("{v}/{}", u64::from(l.base.1) * u64::from(r.base.1));
                    diff(Some(i), k, x.map(show), y.map(show), reason)
                }
            }
            let mut form = None;
            if a.hash != b.hash {
                same = false;
                if l.fields[0] == r.fields[0]
                    && a.hash.is_some()
                    && b.hash.as_ref() == Some(&digest(&b.data))
                {
                    form = framing(l.fields[0].as_deref().unwrap_or_default(), &a.data, &b.data);
                }
                diff(
                    Some(i),
                    "payload_hash",
                    a.hash.clone(),
                    b.hash.clone(),
                    form,
                );
            }
            if a.size != b.size {
                same = false;
                diff(
                    Some(i),
                    "size",
                    Some(a.size.to_string()),
                    Some(b.size.to_string()),
                    form,
                )
            }
            if a.key != b.key {
                same = false;
                diff(
                    Some(i),
                    "keyframe",
                    Some(a.key.to_string()),
                    Some(b.key.to_string()),
                    None,
                )
            }
            identical += usize::from(same);
        }
        let object = |map: BTreeMap<String, usize>| {
            let mut o = Object::new();
            for (k, v) in map {
                o.set(&k, v);
            }
            Value::Nested(o)
        };
        if !counts.is_empty() {
            use std::fmt::Write as _;
            let _ = write!(self.summary, "; track {} ({kind})", self.tracks.len());
            let _ = write!(
                self.summary,
                " {}",
                counts.keys().cloned().collect::<Vec<_>>().join(",")
            );
            for (code, count) in &reasons {
                let _ = write!(self.summary, " {code}={count}");
            }
        }
        record
            .set("metadata_diffs", Value::Objects(metadata))
            .set("packets", n)
            .set("engine_packets", l.packets.len())
            .set("ffprobe_packets", r.packets.len())
            .set("identical", identical)
            .set("differing", object(counts))
            .set("explained", object(reasons));
        self.total += n;
        self.same += identical;
        self.tracks.push(record);
    }
}
mod resume;
fn read(s: &Settings, mut d: BenchDemuxer<HeapAllocator>) -> Result<Vec<Stream>, String> {
    let mut tracks: Vec<_> = d.tracks().iter().map(engine).collect();
    while let Some(p) = d.read_packet()? {
        let t = tracks
            .iter_mut()
            .find(|t| t.id == p.track_id)
            .ok_or("unknown engine track")?;
        t.packets.push(Row {
            pes_start: false,
            hash: s.payload.then(|| digest(&p.data)),
            data: if s.payload { p.data.to_vec() } else { vec![] },
            times: [p.pts, p.dts, Some(p.duration)],
            size: p.data.len(),
            key: p.keyframe,
            trim: [p.trim_start_samples, p.trim_end_samples],
        });
    }
    // The first keyframe can fill missing colour and HDR values (MP4-D42, MKV-D46).
    for now in d.tracks() {
        if let Some(t) = tracks.iter_mut().find(|t| t.id == now.id) {
            t.details = engine(now).details;
        }
    }
    Ok(tracks)
}
fn compare_tracks(
    s: &Settings,
    c: &Common,
    tracks: Vec<Stream>,
    mut refs: Vec<Stream>,
    resumed: bool,
) -> Report {
    let mut report = Report {
        limit: s.max_diffs,
        resumed,
        ..Report::default()
    };
    for mut t in tracks {
        if let Some(us) = t.packets.first().and_then(|p| micros(p, t.base)) {
            t.details.insert("start_time_us", us.to_string());
        }
        let other = refs
            .iter()
            .position(|r| r.kind == t.kind)
            .map(|i| refs.remove(i));
        report.track(&c.format, Some(t), other);
    }
    for r in refs {
        report.track(&c.format, None, Some(r))
    }
    report
}
fn totals(rec: &mut Object, report: Report) {
    let pct = 100. * report.same as f64 / report.total.max(1) as f64;

    rec.set("packets", report.total)
        .set("identical", report.same)
        .set("identical_pct", pct)
        .set("differences", report.diffs)
        .set("explained", report.explained)
        .set("tracks", Value::Objects(report.tracks))
        .set("first_diffs", Value::Objects(report.examples));
}
pub fn compare(s: &Settings, c: &Common) -> Result<Object, String> {
    if !s.resume.is_empty() && c.format != "hls" {
        return Err("--resume requires HLS".into());
    }
    let refs = probe(s)?;
    let d = local::open(s, c)?;
    let mut results = vec![];
    let mut unexplained = 0;
    let mut summary = String::new();
    if let BenchDemuxer::LocalHls(ordinary) = &d {
        for &seconds in &s.resume {
            let result = resume::run(s, c, &refs, ordinary.start_us(), seconds)?;
            unexplained += result.unexplained;
            summary.push_str(&result.summary);
            results.push(result.record);
        }
    }
    let report = compare_tracks(s, c, read(s, d)?, refs, false);
    unexplained += report.diffs - report.explained;
    let pct = 100. * report.same as f64 / report.total.max(1) as f64;
    let mut rec = c.record("parity", s);
    rec.set("resume", Value::Objects(results))
        .set("unexplained", unexplained)
        .set("payload", s.payload);
    eprintln!(
        "parity: {}/{} packets identical ({pct:.3}%), {} field differences, {} explained{}{summary}",
        report.same, report.total, report.diffs, report.explained, report.summary
    );
    totals(&mut rec, report);
    Ok(rec)
}

#[cfg(test)]
mod tests;
