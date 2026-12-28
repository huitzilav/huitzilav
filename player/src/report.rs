// SPDX-License-Identifier: MPL-2.0
use nix::sys::{
    resource::{UsageWho, getrusage},
    time::TimeValLike,
};

#[derive(Default)]
pub struct Report {
    pub subtitle_codec: Option<String>,
    pub captions: std::collections::BTreeSet<huitzil_subtitles::CaptionChannel>,
    pub subtitles_shown: u64,
    pub subtitle_late_ms: f64,
    #[cfg(test)]
    pub submitted: Option<f32>,
    pub skips: Vec<Skip>,
    pub video: VideoStats,
    pub codec: String,
    pub rate: u32,
    pub channels: u16,
    pub first_ms: Option<f64>,
    pub wall: f64,
    pub played: f64,
    pub position: f64,
    pub dry_count: u64,
    pub dry_seconds: f64,
    pub jumps: u64,
    pub damaged: u64,
    pub queue_bytes: usize,
    pub queue_seconds: f64,
}

impl Report {
    pub fn json(&self) -> String {
        let usage = getrusage(UsageWho::RUSAGE_SELF).unwrap();
        let cpu = (usage.user_time() + usage.system_time()).num_microseconds() as f64 / 1e6;
        let memory = usage.max_rss();
        let first = self.first_ms.map_or("null".into(), |t| format!("{t:.3}"));
        let skips = self
            .skips
            .iter()
            .map(Skip::json)
            .collect::<Vec<_>>()
            .join(",");
        format!(
            concat!(
                r#"{{"codec":"{}","rate":{},"channels":{},"first_sound_ms":{},"#,
                r#""wall_seconds":{:.6},"played_seconds":{:.6},"position":{:.6},"underruns":{},"underrun_seconds":{:.6},"#,
                r#""jumps":{},"damaged_packets":{},"skips":[{}],"queue_bytes":{},"queue_seconds":{:.6},"#,
                r#""subtitle_codec":{},"captions":[{}],"subtitles_shown":{},"subtitle_late_ms":{:.3},"#,
                r#""cpu_seconds":{:.6},"peak_kib":{}, {}}}"#
            ),
            self.codec,
            self.rate,
            self.channels,
            first,
            self.wall,
            self.played,
            self.position,
            self.dry_count,
            self.dry_seconds,
            self.jumps,
            self.damaged,
            skips,
            self.queue_bytes,
            self.queue_seconds,
            self.subtitle_codec
                .as_ref()
                .map_or("null".into(), |codec| format!("\"{codec}\"")),
            self.captions
                .iter()
                .map(|&c| format!("{:?}", crate::subtitles::name(c)))
                .collect::<Vec<_>>()
                .join(","),
            self.subtitles_shown,
            self.subtitle_late_ms,
            cpu,
            memory,
            self.video.json()
        )
    }
}

use std::time::Instant;

fn optional(n: Option<f64>) -> String {
    n.map_or("null".into(), |t| format!("{t:.9}"))
}

pub struct Skip {
    pub asked: f64,
    pub start: Instant,
    pub sound: Option<(f64, f64)>,
    pub picture_ms: Option<f64>,
    pub picture_time: Option<f64>,
}
impl Skip {
    pub fn elapsed(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.
    }
    fn json(&self) -> String {
        format!(
            r#"{{"asked":{:.9},"landed":{},"sound_ms":{},"picture_ms":{},"picture_time":{}}}"#,
            self.asked,
            optional(self.sound.map(|p| p.0).or(self.picture_time)),
            optional(self.sound.map(|p| p.1)),
            optional(self.picture_ms),
            optional(self.picture_time)
        )
    }
}

#[derive(Default)]
pub struct VideoStats {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub bits: u8,
    pub first_ms: Option<f64>,
    pub dropped: u64,
    pub damaged: u64,
    pub late: u64,
    pub last: Option<Instant>,
    pub longest: f64,
    pub offsets: Vec<f64>,
}
impl VideoStats {
    fn json(&self) -> String {
        let mut values = self.offsets.clone();
        values.sort_by(|a, b| a.abs().total_cmp(&b.abs()));
        let n = values.len();
        let pct = |p: usize| optional(values.get((p * n).div_ceil(100).saturating_sub(1)).copied());
        format!(
            concat!(
                r#""video_codec":"{}","width":{},"height":{},"bits":{},"first_picture_ms":{},"#,
                r#""damaged_pictures":{},"pictures_shown":{},"pictures_dropped":{},"pictures_late":{},"longest_gap_ms":{:.3},"#,
                r#""offset_ms":{{"median":{},"p95":{},"worst":{}}}"#
            ),
            self.codec,
            self.width,
            self.height,
            self.bits,
            optional(self.first_ms),
            self.damaged,
            n,
            self.dropped,
            self.late,
            self.longest,
            pct(50),
            pct(95),
            pct(100)
        )
    }
}
