// SPDX-License-Identifier: MPL-2.0
use nix::sys::{
    resource::{UsageWho, getrusage},
    time::TimeValLike,
};

#[derive(Default)]
pub struct Report {
    #[cfg(test)]
    pub submitted: Option<f32>,
    pub skips: Vec<(f64, f64, f64)>,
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
            .map(|(asked, landed, ms)| {
                format!(r#"{{"asked":{asked:.9},"landed":{landed:.9},"sound_ms":{ms:.3}}}"#)
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            concat!(
                r#"{{"codec":"{}","rate":{},"channels":{},"first_sound_ms":{},"#,
                r#""wall_seconds":{:.6},"played_seconds":{:.6},"position":{:.6},"underruns":{},"underrun_seconds":{:.6},"#,
                r#""jumps":{},"damaged_packets":{},"skips":[{}],"queue_bytes":{},"queue_seconds":{:.6},"#,
                r#""cpu_seconds":{:.6},"peak_kib":{}}}"#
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
            cpu,
            memory
        )
    }
}
