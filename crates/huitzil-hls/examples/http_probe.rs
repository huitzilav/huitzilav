// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
//! Reads the first seconds of a remote stream through `huitzil-transport-http` and prints packets.
//!
//! Usage: `http_probe <mp4|mkv|ts|hls> <url> [seconds] [--progressive] [--seek <seconds>]
//! [--shared-client] [--reopen <url> <origin seconds>] [--block <KiB>]`
//!
//! `--block` sets the transport's `block_size` for ranged reads (its default is 1 MiB).
//!
//! Environment (values are never printed): `HUITZIL_AUTH` is sent as the `Authorization` header;
//! `HUITZIL_HEADER` (`Name: value`) adds one more arbitrary request header. For `hls`, `url` is a
//! media playlist; segments are fetched with `HttpSource` (one shared `HttpClient` for the
//! playlist and all segments with `--shared-client`; one whole-object GET per segment with
//! `--progressive`). `--seek` opens, seeks, reads until the
//! first video packet and prints timings and transport stats instead of packets. When that seek
//! returns `NeedsReopen` (a forward-only stream), `--reopen` names the server's new stream and
//! its origin: the probe opens it, calls `resume(source, Timeline::StartsAt(origin))` and prints
//! the first packet of every track on the resumed timeline.
//! Output: one line per packet (`track pts_s dts_s size keyframe`), then transport stats and
//! diagnostics on stderr.

use std::env;
use std::process;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use huitzil_container::isobmff::Mp4Demuxer;
use huitzil_container::matroska::MkvDemuxer;
use huitzil_container::mpegts::TsDemuxer;
use huitzil_container::{SeekOutcome, Timeline};
use huitzil_core::{HeapAllocator, IoError, Limits, Track, TrackKind};
use huitzil_hls::{HlsDemuxer, Playlist, SegmentFetcher, SegmentRequest, parse};
use huitzil_transport_http::{
    HttpClient, HttpClientConfig, HttpConfig, HttpSource, Mode, TransportMonitor,
};

/// `--block`, in bytes; unset keeps the transport's default.
static BLOCK_SIZE: OnceLock<u32> = OnceLock::new();

fn config(url: &str) -> HttpConfig {
    let mut cfg = HttpConfig::new(url);
    if let Some(block) = BLOCK_SIZE.get() {
        cfg.block_size = *block;
    }
    if let Ok(v) = env::var("HUITZIL_AUTH") {
        cfg.headers.push(("Authorization".into(), v));
    }
    if let Ok(v) = env::var("HUITZIL_HEADER") {
        match v.split_once(':') {
            Some((name, value)) => cfg
                .headers
                .push((name.trim().into(), value.trim().to_string())),
            None => fail("HUITZIL_HEADER", "expected `Name: value`"),
        }
    }
    cfg
}

fn open(client: Option<&HttpClient>, url: &str, mode: Mode) -> Result<HttpSource, IoError> {
    match client {
        Some(c) => HttpSource::open_with_client(c, config(url), mode),
        None => HttpSource::open(config(url), mode),
    }
}

struct HttpFetcher {
    mode: Mode,
    client: Option<HttpClient>,
    monitors: Arc<Mutex<Vec<TransportMonitor>>>,
}

impl SegmentFetcher for HttpFetcher {
    type Source = HttpSource;

    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
        if req.byte_range.is_some() {
            eprintln!("note: byte-range segment ignored by this probe");
        }
        let src = open(self.client.as_ref(), req.uri, self.mode)?;
        if let Ok(mut m) = self.monitors.lock() {
            m.push(src.monitor());
        }
        Ok(src)
    }
}

fn secs(v: Option<i64>, tb: (u32, u32)) -> String {
    v.map_or_else(
        || "N/A".into(),
        |v| format!("{:.6}", v as f64 * f64::from(tb.0) / f64::from(tb.1)),
    )
}

fn fail(what: &str, e: impl std::fmt::Display) -> ! {
    eprintln!("{what}: {e}");
    process::exit(1);
}

fn report(monitors: &[TransportMonitor]) {
    let (mut req, mut bytes, mut retries, mut reconnects) = (0, 0, 0, 0);
    for m in monitors {
        let s = m.stats();
        req += s.requests;
        bytes += s.bytes_received;
        retries += s.retries;
        reconnects += s.reconnects;
    }
    let last = monitors.iter().rev().find_map(TransportMonitor::last_error);
    eprintln!(
        "transport: sources={} requests={req} bytes={bytes} retries={retries} reconnects={reconnects} last_error={last:?}",
        monitors.len()
    );
}

/// The server's new stream for a forward-only seek (`--reopen`).
struct Reopen {
    url: String,
    origin_us: i64,
}

impl Reopen {
    fn open(&self, client: Option<&HttpClient>) -> (HttpSource, Timeline) {
        let src = open(client, &self.url, Mode::Progressive).unwrap_or_else(|e| fail("reopen", e));
        (src, Timeline::StartsAt(self.origin_us))
    }
}

/// `resume` for the demuxers that can be reopened; HLS seeks never need it.
trait Resume {
    fn resume_on(&mut self, source: HttpSource, timeline: Timeline) -> Result<(), String>;
}

macro_rules! impl_resume {
    ($($demuxer:ty),+) => {$(
        impl Resume for $demuxer {
            fn resume_on(&mut self, source: HttpSource, timeline: Timeline) -> Result<(), String> {
                self.resume(source, timeline).map_err(|e| e.to_string())
            }
        }
    )+};
}

impl_resume!(
    Mp4Demuxer<HttpSource, HeapAllocator>,
    MkvDemuxer<HttpSource, HeapAllocator>,
    TsDemuxer<HttpSource, HeapAllocator>
);

impl Resume for HlsDemuxer<HttpFetcher, HeapAllocator> {
    fn resume_on(&mut self, _: HttpSource, _: Timeline) -> Result<(), String> {
        Err("HLS seeks never need a reopen".into())
    }
}

/// Reads packets. With `seek = Some(t)`: seeks to `t` seconds, reads until the first video
/// packet and prints one `seek:` line; otherwise prints packets for `limit` seconds.
macro_rules! run {
    ($demux:expr, $limit:expr, $seek:expr, $t0:expr, $client:expr, $reopen:expr, $monitors:expr) => {{
        let mut d = $demux;
        let opened = $t0.elapsed();
        let tbs: Vec<(u32, (u32, u32), bool)> = d
            .tracks()
            .iter()
            .map(|t: &Track| {
                (
                    t.id,
                    (t.time_base.num, t.time_base.den),
                    t.kind == TrackKind::Video,
                )
            })
            .collect();
        let mut first: Vec<Option<f64>> = vec![None; tbs.len()];
        let seek: Option<f64> = $seek;
        let mut outcome = String::new();
        let mut resumed = false;
        let ts = Instant::now();
        if let Some(t) = seek {
            let o = d
                .seek((t * 1e6) as i64)
                .unwrap_or_else(|e| fail("seek", e));
            outcome = format!("{o:?}");
            if let (SeekOutcome::NeedsReopen { .. }, Some(r)) = (o, $reopen) {
                let (src, timeline) = r.open($client);
                $monitors.push(src.monitor());
                d.resume_on(src, timeline).unwrap_or_else(|e| fail("resume", e));
                resumed = true;
            }
        }
        loop {
            match d.read_packet() {
                Ok(Some(p)) => {
                    let i = tbs.iter().position(|t| t.0 == p.track_id).unwrap_or(0);
                    let tb = tbs[i].1;
                    if resumed {
                        if first[i].is_none() {
                            first[i] = Some(0.0);
                            eprintln!(
                                "resumed: track={i} ms={} first_pts={} first_dts={} size={} keyframe={}",
                                ts.elapsed().as_millis(),
                                secs(p.pts, tb),
                                secs(p.dts, tb),
                                p.data.len(),
                                u8::from(p.keyframe)
                            );
                        }
                        if first.iter().all(Option::is_some) {
                            break;
                        }
                        continue;
                    }
                    if seek.is_some() {
                        if tbs[i].2 {
                            eprintln!(
                                "seek: outcome={outcome} open_ms={} seek_ms={} first_video_pts={} keyframe={}",
                                opened.as_millis(),
                                ts.elapsed().as_millis(),
                                secs(p.pts, tb),
                                u8::from(p.keyframe)
                            );
                            break;
                        }
                        continue;
                    }
                    if first.iter().all(Option::is_none) {
                        eprintln!("first_packet_ms={}", $t0.elapsed().as_millis());
                    }
                    let pts = p.pts.map(|v| v as f64 * f64::from(tb.0) / f64::from(tb.1));
                    if first[i].is_none() {
                        first[i] = pts;
                    }
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        i,
                        secs(p.pts, tb),
                        secs(p.dts, tb),
                        p.data.len(),
                        u8::from(p.keyframe)
                    );
                    if let (Some(f), Some(t)) = (first[i], pts) {
                        if t - f > $limit {
                            break;
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => fail("read_packet error", e),
            }
        }
        for diag in d.take_diagnostics() {
            eprintln!(
                "diag: rule={} offset={} track={:?}",
                diag.rule, diag.offset, diag.track
            );
        }
    }};
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let progressive = args.iter().any(|a| a == "--progressive");
    let shared = args.iter().any(|a| a == "--shared-client");
    let mut seek: Option<f64> = None;
    let mut reopen: Option<Reopen> = None;
    let mut pos: Vec<&String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--seek" {
            seek = it.next().and_then(|s| s.parse().ok());
            if seek.is_none() {
                fail("--seek", "expected seconds");
            }
        } else if a == "--block" {
            match it.next().and_then(|s| s.parse::<u32>().ok()) {
                Some(kib) if kib > 0 => drop(BLOCK_SIZE.set(kib * 1024)),
                _ => fail("--block", "expected KiB"),
            }
        } else if a == "--reopen" {
            let url = it.next().cloned();
            let origin: Option<f64> = it.next().and_then(|s| s.parse().ok());
            let (Some(url), Some(origin)) = (url, origin) else {
                fail("--reopen", "expected a URL and seconds");
            };
            reopen = Some(Reopen {
                url,
                origin_us: (origin * 1e6).round() as i64,
            });
        } else if !a.starts_with("--") {
            pos.push(a);
        }
    }
    if pos.len() < 2 {
        eprintln!(
            "usage: http_probe <mp4|mkv|ts|hls> <url> [seconds] [--progressive] [--seek <s>] [--shared-client] [--reopen <url> <origin s>] [--block <KiB>]"
        );
        process::exit(2);
    }
    let (kind, url) = (pos[0].as_str(), pos[1].as_str());
    let limit: f64 = pos.get(2).and_then(|s| s.parse().ok()).unwrap_or(30.0);
    let mode = if progressive {
        Mode::Progressive
    } else {
        Mode::Auto
    };
    let limits = Limits::default();
    let client = shared.then(|| {
        HttpClient::new(&HttpClientConfig::default()).unwrap_or_else(|e| fail("client", e))
    });
    let t0 = Instant::now();

    if kind == "hls" {
        let mut src = open(client.as_ref(), url, Mode::Progressive)
            .unwrap_or_else(|e| fail("playlist open", e));
        let mut bytes = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = huitzil_core::ByteSource::read_at(&mut src, bytes.len() as u64, &mut buf)
                .unwrap_or_else(|e| fail("playlist read", e));
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        let playlist = match parse(&bytes, url) {
            Ok(Playlist::Media(m)) => m,
            Ok(Playlist::Multivariant(_)) => fail("playlist", "expected a media playlist"),
            Err(e) => fail("playlist parse", e),
        };
        let monitors = Arc::new(Mutex::new(vec![src.monitor()]));
        let fetcher = HttpFetcher {
            mode,
            client: client.clone(),
            monitors: Arc::clone(&monitors),
        };
        run!(
            HlsDemuxer::open(fetcher, HeapAllocator, limits, playlist)
                .unwrap_or_else(|e| fail("hls open", e)),
            limit,
            seek,
            t0,
            client.as_ref(),
            reopen.as_ref(),
            Vec::<TransportMonitor>::new()
        );
        report(&monitors.lock().map(|m| m.clone()).unwrap_or_default());
        return;
    }

    let src = open(client.as_ref(), url, mode).unwrap_or_else(|e| fail("open", e));
    let mut monitors = vec![src.monitor()];
    match kind {
        "mp4" => run!(
            Mp4Demuxer::open(src, HeapAllocator, limits).unwrap_or_else(|e| fail("mp4 open", e)),
            limit,
            seek,
            t0,
            client.as_ref(),
            reopen.as_ref(),
            monitors
        ),
        "mkv" => run!(
            MkvDemuxer::open(src, HeapAllocator, limits).unwrap_or_else(|e| fail("mkv open", e)),
            limit,
            seek,
            t0,
            client.as_ref(),
            reopen.as_ref(),
            monitors
        ),
        "ts" => run!(
            TsDemuxer::open(src, HeapAllocator, limits).unwrap_or_else(|e| fail("ts open", e)),
            limit,
            seek,
            t0,
            client.as_ref(),
            reopen.as_ref(),
            monitors
        ),
        _ => fail("kind", "expected mp4, mkv, ts or hls"),
    }
    report(&monitors);
}
