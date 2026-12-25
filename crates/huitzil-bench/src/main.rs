// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! `huitzil-bench`: measures what a streaming client feels (requests, bytes and time until
//! the tracks are known; time and memory to demux a whole file) for the engine and for
//! FFmpeg (run as a program) over the same local test HTTP server.

mod client;
mod http;
mod json;
mod run;
mod server;
mod sha256;

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::json::Object;
use crate::server::{Mode, NetConfig};

const USAGE: &str = "\
usage:
  huitzil-bench open     <file> [options]   engine over the test server
  huitzil-bench baseline <file> [options]   ffprobe + ffmpeg over the test server
  huitzil-bench compare  <file> [options]   both, then a one-line summary on stderr
  huitzil-bench seek     <file> [options]   open, prime playback, seek and read first video packet
  huitzil-bench scrub    <file> [options]   post rapid scrub targets and measure final landing

  huitzil-bench parity <file> [options]    compare packets and tracks with ffprobe
  huitzil-bench local <file> [options]     warm-cache open, full read and seek

options:
  --format F                  mp4|ts|mkv|hls|rawaudio|flac|ogg|wav|avi (default detect)
  --ffmpeg-bin DIR            binary directory (enables ffprobe comparison for seek)
  --ffmpeg-label NAME         short build label (default parent name or stock)
  --resume S1,S2,...         compare hinted HLS seeks at these seconds
  --fail-on-diff              exit 1 on unexplained parity differences
  --payload                   compare packet bytes in parity
  --max-diffs N               parity examples (default 10)
  --runs N                    local repetitions (default 5)
  --mode ranged|forward       server mode (default ranged)
  --client simple|transport   engine HTTP client (default simple; transport for scrub)
  --rtt <dur>                 latency added before each response, e.g. 50ms (default 0)
  --connect-rtt               also delay each new TCP connection by --rtt (default off)
  --rate <rate>               bandwidth cap, e.g. 40mbit (default none)
  --block <size>              engine client block size, e.g. 1MiB (default 1MiB)
  --open-tail <size>          transport resume suffix, e.g. 128KiB (default off, max 1MiB)
  --target <s1,s2,...>          seek target in seconds from the listed start for HLS (default 300)
  --trace-requests            print served ranges to stderr
  --settle <duration>         pause after first video packet before seek (default 0ms)
  --warmup <keyframes>        read packets until N keyframes before seeking (default 0)
  --start-hint                predict initial seek with --immediate, otherwise zero (HLS uses playlist time)
  --seek-tolerance <duration> accept an earlier HLS keyframe within this duration (default 0ms)
  --immediate                 seek right after open, without reading a packet first (default off)
  --capi                      HLS seek through the C functions (needs a build with --features capi)
  --scrub <s1,s2,...>         comma-separated scrub targets in seconds (default 60,300,120,500,90)
  --interval <dur>            delay between scrub posts, e.g. 150ms (default 150ms)
  --no-interrupt              do not call Interrupter::interrupt() during scrub (coalesce only)
  --out <file>                also append each JSON record to this file
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    Simple,
    Transport,
}

impl ClientKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Transport => "transport",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "simple" => Ok(Self::Simple),
            "transport" => Ok(Self::Transport),
            _ => Err(format!("unknown client {s} (simple|transport)")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub format: Option<String>,
    pub bin: Option<PathBuf>,
    pub label: Option<String>,
    pub runs: usize,
    pub resume: Vec<u64>,
    pub fail_on_diff: bool,
    pub payload: bool,
    pub max_diffs: usize,
    pub file: PathBuf,
    pub net: NetConfig,
    pub client: ClientKind,
    pub block: usize,
    pub open_tail_bytes: u32,
    pub target_s: u64,
    pub targets: Vec<u64>,
    pub settle: Duration,
    pub warmup_keyframes: u64,
    pub immediate: bool,
    pub start_hint: bool,
    pub seek_tolerance_us: Option<u64>,
    pub capi: bool,
    pub scrub_targets_s: Vec<u64>,
    pub scrub_interval: Duration,
    pub no_interrupt: bool,
    pub out: Option<PathBuf>,
}

fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 64
        && l.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
}
impl Settings {
    fn program(&self, name: &str) -> PathBuf {
        self.bin
            .as_ref()
            .map_or_else(|| name.into(), |d| d.join(name))
    }
    fn build_label(&self) -> &str {
        let Some(d) = &self.bin else { return "stock" };
        self.label
            .as_deref()
            .or_else(|| d.parent()?.file_name()?.to_str().filter(|x| valid_label(x)))
            .unwrap_or("custom")
    }
}
fn parse_targets(s: &str, flag: &str) -> Result<Vec<u64>, String> {
    let mut out = Vec::new();
    for part in s.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let secs = trimmed
            .parse::<u64>()
            .map_err(|_| format!("invalid {flag} target seconds: {trimmed}"))?;
        out.push(secs);
    }
    if out.is_empty() {
        return Err(format!("{flag} requires at least one target"));
    }
    Ok(out)
}

fn parse_args(args: &[String]) -> Result<(String, Settings), String> {
    let mut it = args.iter();
    let cmd = it.next().ok_or("missing subcommand")?.clone();
    let mut format = None;
    let mut bin = None;
    let mut label = None;
    let mut runs = 5;
    let mut resume = vec![];
    let mut fail_on_diff = false;
    let mut payload = false;
    let mut max_diffs = 10;
    let mut file = None;
    let mut net = NetConfig {
        mode: Mode::Ranged,
        rtt: Duration::ZERO,
        connect_rtt: false,
        trace_requests: false,
        rate_bps: None,
    };
    let mut client = None;
    let mut block = 1 << 20;
    let mut open_tail_bytes = 0;
    let mut targets = vec![300];
    let mut settle = Duration::ZERO;
    let mut warmup_keyframes = 0u64;
    let mut immediate = false;
    let mut start_hint = false;
    let mut seek_tolerance_us = None;
    let mut capi = false;
    let mut scrub_targets_s = vec![60, 300, 120, 500, 90];
    let mut scrub_interval = Duration::from_millis(150);
    let mut no_interrupt = false;
    let mut out = None;
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--format" => {
                let f = val()?;
                if !matches!(
                    f.as_str(),
                    "mp4" | "ts" | "mkv" | "hls" | "rawaudio" | "flac" | "ogg" | "wav" | "avi"
                ) {
                    return Err("invalid format".into());
                }
                format = Some(f.clone());
            }
            "--ffmpeg-bin" => bin = Some(PathBuf::from(val()?)),
            "--ffmpeg-label" => {
                let l = val()?;
                if !valid_label(l) {
                    return Err("invalid build label".into());
                }
                label = Some(l.clone())
            }
            "--runs" => {
                runs = val()?
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("invalid runs")?
            }
            "--resume" => resume = parse_targets(val()?, "--resume")?,
            "--fail-on-diff" => fail_on_diff = true,
            "--payload" => payload = true,
            "--max-diffs" => max_diffs = val()?.parse().map_err(|_| "invalid max-diffs")?,
            "--mode" => net.mode = Mode::parse(val()?)?,
            "--client" => client = Some(ClientKind::parse(val()?)?),
            "--rtt" => net.rtt = http::parse_duration(val()?)?,
            "--connect-rtt" => net.connect_rtt = true,
            "--rate" => net.rate_bps = http::parse_rate(val()?)?,
            "--block" => block = http::parse_size(val()?)?,
            "--open-tail" => open_tail_bytes = http::parse_size(val()?)?.min(1 << 20) as u32,
            "--target" => targets = parse_targets(val()?, "--target")?,
            "--trace-requests" => net.trace_requests = true,
            "--settle" => settle = http::parse_duration(val()?)?,
            "--warmup" => {
                let v = val()?;
                warmup_keyframes = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --warmup keyframes: {v}"))?;
            }
            "--start-hint" => start_hint = true,
            "--seek-tolerance" => {
                let us = http::parse_duration(val()?)?.as_micros();
                seek_tolerance_us = Some(us.min(i64::MAX as u128) as u64);
            }
            "--immediate" => immediate = true,
            "--capi" => capi = true,
            "--scrub" => scrub_targets_s = parse_targets(val()?, "--scrub")?,
            "--interval" => scrub_interval = http::parse_duration(val()?)?,
            "--no-interrupt" => no_interrupt = true,
            "--out" => out = Some(PathBuf::from(val()?)),
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            s => {
                if file.replace(PathBuf::from(s)).is_some() {
                    return Err("only one input file".into());
                }
            }
        }
    }
    let file = file.ok_or("missing input file")?;
    let client = client.unwrap_or(if cmd == "scrub" {
        ClientKind::Transport
    } else {
        ClientKind::Simple
    });
    if open_tail_bytes > 0 && client != ClientKind::Transport {
        return Err("--open-tail requires --client transport".into());
    }
    if seek_tolerance_us.is_some()
        && (cmd != "seek" || format.as_deref().is_some_and(|f| f != "hls"))
    {
        return Err("--seek-tolerance applies to HLS seek".into());
    }
    if start_hint && cmd != "seek" {
        return Err("--start-hint applies to seek".into());
    }
    if capi && cmd != "seek" {
        return Err("--capi applies to seek".into());
    }
    if immediate && (warmup_keyframes > 0 || cmd != "seek") {
        return Err("--immediate applies to seek without --warmup".into());
    }
    if cmd != "parity" && (payload || fail_on_diff || !resume.is_empty()) {
        return Err("parity option on another command".into());
    }
    Ok((
        cmd,
        Settings {
            format,
            bin,
            label,
            runs,
            resume,
            fail_on_diff,
            payload,
            max_diffs,
            file,
            net,
            client,
            block,
            open_tail_bytes,
            target_s: targets[0],
            targets,
            settle,
            warmup_keyframes,
            immediate,
            start_hint,
            seek_tolerance_us,
            capi,
            scrub_targets_s,
            scrub_interval,
            no_interrupt,
            out,
        },
    ))
}

fn emit(rec: &Object, out: Option<&PathBuf>) -> Result<(), String> {
    let line = rec.to_line();
    println!("{line}");
    if let Some(path) = out {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("cannot open --out file: {e}"))?;
        writeln!(f, "{line}").map_err(|e| format!("cannot write --out file: {e}"))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        eprint!("{USAGE}");
        return if args.is_empty() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }
    let (cmd, mut settings) = match parse_args(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("huitzil-bench: {e}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let mut exit = ExitCode::SUCCESS;
    let result = (|| -> Result<(), String> {
        let common = run::Common::collect(&settings)?;
        match cmd.as_str() {
            "parity" => {
                let rec = run::parity::compare(&settings, &common)?;
                emit(&rec, settings.out.as_ref())?;
                if settings.fail_on_diff
                    && matches!(rec.get("unexplained"),Some(crate::json::Value::Int(n)) if *n>0)
                {
                    exit = ExitCode::FAILURE
                }
                Ok(())
            }
            "local" => emit(
                &run::local::measure(&settings, &common)?,
                settings.out.as_ref(),
            ),
            "open" => emit(&run::engine(&settings, &common)?, settings.out.as_ref()),
            "baseline" => emit(&run::ffmpeg(&settings, &common)?, settings.out.as_ref()),
            "compare" => {
                let e = run::engine(&settings, &common)?;
                emit(&e, settings.out.as_ref())?;
                let f = run::ffmpeg(&settings, &common)?;
                emit(&f, settings.out.as_ref())?;
                eprintln!("{}", run::summary(&e, &f));
                Ok(())
            }
            "seek" => {
                for target in std::mem::take(&mut settings.targets) {
                    settings.target_s = target;
                    emit(&run::seek(&settings, &common)?, settings.out.as_ref())?;
                }
                Ok(())
            }
            "scrub" => emit(&run::scrub(&settings, &common)?, settings.out.as_ref()),
            other => Err(format!("unknown subcommand {other}")),
        }
    })();
    match result {
        Ok(()) => exit,
        Err(e) => {
            eprintln!("huitzil-bench: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn open_tail_requires_transport() {
        assert!(parse_args(&s(&["seek", "x.mkv", "--open-tail", "128KiB"])).is_err());
        for (size, expected) in [("128KiB", 131072), ("2MiB", 1048576)] {
            let (_, settings) = parse_args(&s(&[
                "seek",
                "x.mkv",
                "--open-tail",
                size,
                "--client",
                "transport",
            ]))
            .unwrap();
            assert_eq!(settings.open_tail_bytes, expected);
        }
    }

    #[test]
    fn parses_options() {
        let (cmd, st) = parse_args(&s(&[
            "compare", "x.mp4", "--mode", "forward", "--rtt", "50ms", "--rate", "40mbit",
            "--block", "256KiB",
        ]))
        .unwrap();
        assert_eq!(cmd, "compare");
        assert_eq!(st.net.mode, Mode::Forward);
        assert_eq!(st.net.rtt, Duration::from_millis(50));
        assert_eq!(st.net.rate_bps, Some(40_000_000));
        assert_eq!(st.block, 256 * 1024);
        assert!(parse_args(&s(&["open"])).is_err());
        assert!(parse_args(&s(&["open", "a", "--bogus", "1"])).is_err());

        let (cmd, st) = parse_args(&s(&[
            "scrub",
            "x.mp4",
            "--scrub",
            "60,300,120,500,90",
            "--interval",
            "150ms",
            "--no-interrupt",
        ]))
        .unwrap();
        assert_eq!(cmd, "scrub");
        assert_eq!(st.client, ClientKind::Transport);
        assert_eq!(st.scrub_targets_s, vec![60, 300, 120, 500, 90]);
        assert_eq!(st.scrub_interval, Duration::from_millis(150));
        assert!(st.no_interrupt);
        assert_eq!(st.warmup_keyframes, 0);

        let (cmd, st) = parse_args(&s(&["seek", "x.mp4", "--warmup", "3"])).unwrap();
        assert_eq!(cmd, "seek");
        assert_eq!(st.warmup_keyframes, 3);
        assert_eq!(st.settle, Duration::ZERO);
        let (_, st) = parse_args(&s(&["seek", "x.mp4", "--settle", "1s"])).unwrap();
        assert_eq!(st.settle, Duration::from_secs(1));
        assert!(parse_args(&s(&["seek", "x.mp4", "--settle", "-1ms"])).is_err());
        assert!(parse_args(&s(&["seek", "x.mp4", "--warmup", "abc"])).is_err());
        assert!(parse_args(&s(&["seek", "x.mp4", "--warmup", "-1"])).is_err());
        assert!(parse_args(&s(&["seek", "x.mp4", "--warmup"])).is_err());
        assert!(!st.immediate);
        assert!(!st.start_hint);
        assert_eq!(st.seek_tolerance_us, None);
        let (_, hls) = parse_args(&s(&["seek", "x", "--seek-tolerance", "1.25s"])).unwrap();
        assert_eq!(hls.seek_tolerance_us, Some(1_250_000));
        assert!(parse_args(&s(&["open", "x", "--seek-tolerance", "0"])).is_err());
        assert!(
            parse_args(&s(&[
                "seek",
                "x",
                "--format",
                "mp4",
                "--seek-tolerance",
                "0"
            ]))
            .is_err()
        );
        assert!(parse_args(&s(&["seek", "x", "--seek-tolerance", "1e99s"])).is_err());
        assert!(
            parse_args(&s(&["seek", "x.mp4", "--start-hint"]))
                .unwrap()
                .1
                .start_hint
        );
        assert!(parse_args(&s(&["open", "x.mp4", "--start-hint"])).is_err());
        let (_, st) = parse_args(&s(&["seek", "x.mp4", "--immediate"])).unwrap();
        assert!(st.immediate);
        assert!(parse_args(&s(&["seek", "x.mp4", "--immediate", "--warmup", "1"])).is_err());
        assert!(parse_args(&s(&["open", "x.mp4", "--immediate"])).is_err());
    }
}
