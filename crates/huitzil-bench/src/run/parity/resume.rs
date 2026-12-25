// SPDX-License-Identifier: MPL-2.0
use super::*;

pub(super) struct ResultRow {
    pub record: Object,
    pub summary: String,
    pub unexplained: usize,
}

// HLS converts packet timestamps to microseconds by truncation.
pub(super) fn tail(mut streams: Vec<Stream>, landed: i64) -> (Vec<Stream>, bool) {
    let primary = streams.iter().position(|t| t.kind == "video").unwrap_or(0);
    let mut found = false;
    for (i, t) in streams.iter_mut().enumerate() {
        let start = t.packets.iter().position(|p| {
            let Some(time) = scale(p.times[0], t.base, 1_000_000)
                .and_then(|v| v.checked_div(i128::from(t.base.1)))
            else {
                return false;
            };
            if i == primary {
                p.key && time == i128::from(landed)
            } else {
                time >= i128::from(landed)
            }
        });
        if i == primary {
            found = start.is_some()
        }
        t.packets.drain(..start.unwrap_or(t.packets.len()));
    }
    (streams, found)
}
pub(super) fn run(
    s: &Settings,
    c: &Common,
    refs: &[Stream],
    ordinary: i64,
    seconds: u64,
) -> Result<ResultRow, String> {
    let hint = seconds
        .checked_mul(1_000_000)
        .and_then(|us| i64::try_from(us).ok())
        .ok_or("resume position too large")?;
    let (media, imports) = local::playlist(s)?;
    let mut options = huitzil_hls::OpenOptions::default();
    options.imports = imports;
    options.start_time_us = Some(hint);
    let mut d = HlsDemuxer::open_with(
        local::Files,
        HeapAllocator,
        Limits::default(),
        media,
        options,
    )
    .map_err(|e| e.to_string())?;
    let start = d.start_us();
    let target = start.checked_add(hint).ok_or("resume target too large")?;
    let huitzil_hls::SeekOutcome::Done { landed_us } = d.seek(target).map_err(|e| e.to_string())?
    else {
        return Err("resume needs reopen".into());
    };
    let (expected, found) = tail(refs.to_vec(), landed_us);
    let tracks = read(s, BenchDemuxer::LocalHls(Box::new(d)))?;
    let report = compare_tracks(s, c, tracks, expected, true);
    let deviation = start.saturating_sub(ordinary);
    let distance = landed_us.saturating_sub(target);
    let mut record = Object::new();
    let unexplained =
        report.diffs - report.explained + usize::from(!found) + usize::from(start != ordinary);
    record
        .set("position_s", seconds)
        .set("target_us", target)
        .set("landed_us", landed_us)
        .set("distance_us", distance)
        .set("start_deviation_us", deviation)
        .set("keyframe_found", found)
        .set("unexplained", unexplained);
    let summary = format!(
        "; resume {seconds}s {}/{} unexplained={unexplained}{}",
        report.same, report.total, report.summary
    );
    totals(&mut record, report);
    Ok(ResultRow {
        record,
        summary,
        unexplained,
    })
}
