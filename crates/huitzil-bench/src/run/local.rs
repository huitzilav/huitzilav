// SPDX-License-Identifier: MPL-2.0
//! In-process local input and warm-cache measurements.
use super::*;
use std::collections::BTreeMap;

pub(super) struct Files;
fn file(path: &Path) -> Result<BenchSource, IoError> {
    let f = File::open(path)?;
    let len = f.metadata()?.len();
    Ok(BenchSource::Local(f, len))
}
impl SegmentFetcher for Files {
    type Source = SegmentSource;
    fn open(&mut self, r: &SegmentRequest<'_>) -> Result<SegmentSource, IoError> {
        Ok(SegmentSource {
            inner: file(Path::new(r.uri))?,
            range: r.byte_range,
        })
    }
}
pub(super) fn open(s: &Settings, c: &Common) -> Result<BenchDemuxer<HeapAllocator>, String> {
    let limits = Limits::default();
    if c.format != "hls" {
        return BenchDemuxer::open(
            &c.format,
            file(&s.file).map_err(|e| e.to_string())?,
            HeapAllocator,
            limits,
        );
    }
    let (media, imports) = playlist(s)?;
    HlsDemuxer::open_with_imports(Files, HeapAllocator, limits, media, imports)
        .map(|d| BenchDemuxer::LocalHls(Box::new(d)))
        .map_err(|e| e.to_string())
}
pub(super) fn playlist(s: &Settings) -> Result<(huitzil_hls::MediaPlaylist, Imports), String> {
    let path = std::path::absolute(&s.file).map_err(|e| e.to_string())?;
    media_playlist(path.to_str().ok_or("invalid playlist name")?, |uri| {
        std::fs::read(uri).map_err(|e| e.to_string())
    })
}
fn warm(path: &Path) -> Result<u64, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    std::io::copy(&mut f, &mut std::io::sink()).map_err(|e| e.to_string())
}
fn ticks() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    Some(fields.next()?.parse::<u64>().ok()? + fields.next()?.parse::<u64>().ok()?)
}
fn stats(mut v: Vec<f64>) -> Value {
    v.sort_by(f64::total_cmp);
    let mut o = Object::new();
    let n = v.len();
    o.set("min", v[0])
        .set("median", (v[n / 2] + v[(n - 1) / 2]) / 2.)
        .set("max", v[n - 1]);
    Value::Nested(o)
}
#[derive(Default)]
struct Samples(BTreeMap<String, Vec<f64>>);
impl Samples {
    fn add(&mut self, k: &str, v: f64) {
        self.0.entry(k.into()).or_default().push(v)
    }
    fn program(
        &mut self,
        s: &Settings,
        name: &str,
        key: &str,
        args: &[&str],
        startup: Option<f64>,
    ) -> Result<f64, String> {
        let timed = key == "ffmpeg_full" && Path::new("/usr/bin/time").exists();
        let mut cmd = if timed {
            let mut cmd = Command::new("/usr/bin/time");
            cmd.args(["-f", "cpu %U %S"]).arg(s.program(name));
            cmd
        } else {
            Command::new(s.program(name))
        };
        if startup.is_some() {
            cmd.args(["-protocol_whitelist", "file,crypto,data"]);
        }
        cmd.args(args).stdout(Stdio::null()).env("LC_ALL", "C");
        if startup.is_some() {
            cmd.arg(&s.file);
        }
        if key == "ffmpeg_full" {
            cmd.args(["-map", "0", "-c", "copy", "-f", "null", "-"]);
        }
        let t = Instant::now();
        let output = cmd.output().map_err(|e| e.to_string())?;
        let wall = ms(t.elapsed());
        if !output.status.success() {
            return Err(format!("{key} failed"));
        }
        if timed {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut fields = stderr
                .lines()
                .last()
                .and_then(|l| l.strip_prefix("cpu "))
                .ok_or("missing CPU data")?
                .split_whitespace();
            let mut seconds = || {
                fields
                    .next()
                    .and_then(|n| n.parse::<f64>().ok())
                    .ok_or("invalid CPU data")
            };
            self.add("ffmpeg_full_cpu_ms", 1000. * (seconds()? + seconds()?));
        }
        self.add(&format!("{key}_ms"), wall);
        if let Some(start) = startup {
            self.add(&format!("{key}_net_ms"), wall - start);
        }
        Ok(wall)
    }
}
pub fn measure(s: &Settings, c: &Common) -> Result<Object, String> {
    let mut rec = c.record("local", s);
    let mut bytes = warm(&s.file)?;
    let mut playlist_duration = None;
    if c.format == "hls" {
        let (media, _) = playlist(s)?;
        playlist_duration = Some(
            (media.segments.iter().map(|s| s.duration_secs).sum::<f64>() * 1e6).round() as i128,
        );
        let mut seen = std::collections::BTreeSet::new();
        bytes = 0;
        for seg in &media.segments {
            for uri in std::iter::once(&seg.uri).chain(seg.map.iter().map(|m| &m.uri)) {
                if seen.insert(uri) {
                    bytes += warm(Path::new(uri))?;
                }
            }
        }
    }
    rec.set("throughput_bytes", bytes);
    let hz = command_line("getconf", &["CLK_TCK"]).and_then(|h| h.parse::<f64>().ok());
    let mut samples = Samples::default();
    rec.set("runs", s.runs).set("warm_cache", true);
    if !Path::new("/usr/bin/time").exists() {
        eprintln!("GNU time unavailable, reporting FFmpeg wall time only");
    }
    for _ in 0..s.runs {
        let t = Instant::now();
        let d = open(s, c)?;
        samples.add("engine_open_ms", ms(t.elapsed()));
        let video = d
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .map(|t| t.id);
        let mut duration = d
            .tracks()
            .iter()
            .filter(|t| video.is_none_or(|id| id == t.id))
            .filter_map(|t| {
                Some(
                    i128::from(t.duration?) * i128::from(t.time_base.num) * 1_000_000
                        / i128::from(t.time_base.den.max(1)),
                )
            })
            .max();
        if let BenchDemuxer::Container(AnyDemuxer::Mkv(m)) = &d {
            duration = m.duration_us().map(i128::from).or(duration)
        }
        drop(d);
        let cpu = ticks();
        let t = Instant::now();
        let mut d = open(s, c)?;
        duration = playlist_duration.or(duration);
        // Some formats expose no duration at open. Track their timestamp span
        // in the full read, without an extra demux pass.
        let mut span: Option<(i64, i64, u32)> = None;
        while let Some(p) = d.read_packet()? {
            if duration.is_none()
                && video.is_none_or(|id| p.track_id == id)
                && let Some(t) = p.pts.or(p.dts)
            {
                let end = t.saturating_add(p.duration);
                let (lo, hi, id) = span.get_or_insert((t, end, p.track_id));
                if *id == p.track_id {
                    *lo = (*lo).min(t);
                    *hi = (*hi).max(end);
                }
            }
        }
        let wall = ms(t.elapsed());
        if let (Some(a), Some(b), Some(hz)) = (cpu, ticks(), hz) {
            samples.add("engine_full_cpu_ms", (b - a) as f64 * 1000. / hz)
        }
        samples.add("engine_full_ms", wall);
        samples.add("engine_full_MB_s", bytes as f64 / 1000. / wall);
        if let Some((lo, hi, id)) = span
            && let Some(track) = d.tracks().iter().find(|t| t.id == id)
        {
            duration = Some(
                (i128::from(hi) - i128::from(lo)) * i128::from(track.time_base.num) * 1_000_000
                    / i128::from(track.time_base.den.max(1)),
            );
        }
        drop(d);
        let target = (i128::from(s.target_s) * 1_000_000)
            .min(
                duration
                    .unwrap_or(i128::from(i64::MAX))
                    .saturating_sub(1)
                    .max(0),
            )
            .min(i128::from(i64::MAX)) as i64;
        rec.set("target_us", target);
        let t = Instant::now();
        let mut d = open(s, c)?;
        d.seek(target)?;
        let mut landed = false;
        while let Some(p) = d.read_packet()? {
            if video.is_none_or(|id| id == p.track_id) {
                landed = true;
                break;
            }
        }
        samples.add("engine_seek_ms", ms(t.elapsed()));
        rec.set("engine_seek_packet", landed);
        drop(d);
        let probe = samples.program(s, "ffprobe", "ffprobe_startup", &["-version"], None)?;
        let ff = samples.program(s, "ffmpeg", "ffmpeg_startup", &["-version"], None)?;
        samples.program(
            s,
            "ffprobe",
            "ffprobe_open",
            &["-v", "error", "-show_streams"],
            Some(probe),
        )?;
        let wall = samples.program(s, "ffmpeg", "ffmpeg_full", &["-v", "error", "-i"], Some(ff))?;
        samples.add("ffmpeg_full_MB_s", bytes as f64 / 1000. / wall);
        let interval = format!("{}.{:06}%+#1", target / 1_000_000, target % 1_000_000);
        let mut args = vec!["-v", "error", "-read_intervals", &interval];
        if video.is_some() {
            args.extend(["-select_streams", "v:0"])
        }
        args.push("-show_packets");
        samples.program(s, "ffprobe", "ffprobe_seek", &args, Some(probe))?;
    }
    for (k, v) in samples.0 {
        rec.set(&k, stats(v));
    }
    Ok(rec)
}
