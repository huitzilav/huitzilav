// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
mod decode;
mod input;
mod output;
use huitzil_container::{SeekOutcome, Timeline, any::AnyDemuxer};
use huitzil_core::{Diagnostic, HeapAllocator, Limits, Packet, Track};
use huitzil_hls::{HlsDemuxer, OpenOptions, Playlist, SoundPlaylist};
use huitzil_transport_http::Mode;
use input::{Fetcher, Source, Totals};
use output::{Fields, micros, quote};
use std::{
    env,
    io::{self, Write},
    process::ExitCode,
    time::Instant,
};

type Failure = (u8, &'static str);
type Result<T> = std::result::Result<T, Failure>;
const READ: Failure = (3, "media read failed");
const OPEN: Failure = (2, "cannot open input");
const USAGE: Failure = (1, "invalid arguments, see --help");
const HELP: &str = "huitzil-probe [options] <file-or-url>
  --format mp4|mkv|ts|hls|rawaudio|flac|ogg|wav|avi|srt|webvtt|ass|sup  Override detection
  --text-code-page N  SRT fallback Windows code page (default 1252)
  --packets [N]            List up to N packets (default all)
  --decode FILE            Write a new 32-bit float WAV file (first audio track)
  --track ID               Select an audio track by id for --decode
  --duration SECONDS       Limit packet listing or decoded audio
  --exact-duration         Scan seekable raw audio for exact duration
  --seek SECONDS           Seek before listing or decoding
  --reopen-url TEMPLATE    Follow forward-only seeks (except HLS) with HTTP
                           {us} microseconds, {ms} whole milliseconds,
                           {s} seconds, {ticks} 100 ns ticks
  --reopen-timeline starts-at|continues
                           Shift reset timestamps by target (default starts-at)
                           or keep original timestamps (continues)
  --no-refine              Skip audio profile packet inspection
  --json                   Stream one JSON document
  --stats                  Show timings and transport counters
  -H, --header 'Name: value'  Repeatable HTTP header
  --proxy URL              HTTP CONNECT proxy (default direct, ignores environment)
  --timeout SECONDS        HTTP retry and connect limit (default 15)
  --progressive            Use sequential HTTP
  -h, --help               Show help
  --version                Show version";

#[derive(Default)]
struct Options {
    input: String,
    format: Option<String>,
    text_code_page: Option<u32>,
    packets: Option<usize>,
    decode: Option<String>,
    track: Option<u32>,
    duration: Option<i64>,
    exact_duration: bool,
    seek: Option<i64>,
    reopen_url: Option<String>,
    continues: bool,
    no_refine: bool,
    json: bool,
    stats: bool,
    progressive: bool,
    proxy: Option<String>,
    timeout_ms: Option<u32>,
    headers: Vec<(String, String)>,
}

fn seconds(s: &str) -> Result<i64> {
    let us = s.parse::<f64>().map_err(|_| USAGE)? * 1e6;
    if !(0.0..i64::MAX as f64).contains(&us) {
        return Err(USAGE);
    }
    Ok(us.round() as i64)
}

fn display_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{path}")
}

fn expand(template: &str, us: i64) -> Result<String> {
    let mut url = String::new();
    let mut rest = template;
    while let Some(i) = rest.find(['{', '}']) {
        url.push_str(&rest[..i]);
        let (key, suffix) = rest[i..].split_once('}').ok_or(USAGE)?;
        match key {
            "{us" => url.push_str(&us.to_string()),
            "{ms" => url.push_str(&(us / 1000).to_string()),
            "{ticks" => url.push_str(&(i128::from(us) * 10).to_string()),
            "{s" => {
                let seconds = format!("{}.{:06}", us / 1_000_000, us % 1_000_000);
                url.push_str(seconds.trim_end_matches('0').trim_end_matches('.'));
            }
            _ => return Err(USAGE),
        }
        rest = suffix;
    }
    url.push_str(rest);
    Ok(url)
}

#[test]
fn placeholder_units() {
    assert_eq!(expand("{s}", 1_500_000).unwrap(), "1.5");
    assert_eq!(expand("{ticks}/{s}", 1).unwrap(), "10/0.000001");
    assert_eq!(expand("{ms}/{us}", 1999).unwrap(), "1/1999");
    assert_eq!(expand("{s}", 10_000_000).unwrap(), "10");
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            eprintln!("huitzil-probe: {msg}");
            ExitCode::from(code)
        }
    }
}

fn run() -> Result<()> {
    let mut o = Options::default();
    let mut args = env::args_os()
        .skip(1)
        .map(|a| a.into_string().map_err(|_| USAGE))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("huitzil-probe {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--stats" => o.stats = true,
            "--no-refine" => o.no_refine = true,
            "--json" => o.json = true,
            "--progressive" => o.progressive = true,
            "--proxy" => o.proxy = Some(args.next().ok_or(USAGE)?),
            "--timeout" => {
                let us = seconds(&args.next().ok_or(USAGE)?)?;
                if us < 1000 {
                    return Err(USAGE);
                }
                o.timeout_ms = Some(u32::try_from(us / 1000).map_err(|_| USAGE)?);
            }
            "--reopen-url" => {
                let template = args.next().ok_or(USAGE)?;
                expand(&template, 0)?;
                o.reopen_url = Some(template);
            }
            "--reopen-timeline" => {
                o.continues = match args.next().as_deref() {
                    Some("starts-at") => false,
                    Some("continues") => true,
                    _ => return Err(USAGE),
                }
            }
            "--exact-duration" => o.exact_duration = true,
            "--seek" => o.seek = Some(seconds(&args.next().ok_or(USAGE)?)?),
            "--duration" => o.duration = Some(seconds(&args.next().ok_or(USAGE)?)?),
            "--text-code-page" => {
                o.text_code_page = Some(args.next().ok_or(USAGE)?.parse().map_err(|_| USAGE)?)
            }
            "--format" => {
                let f = args.next().ok_or(USAGE)?;
                if !matches!(
                    f.as_str(),
                    "mp4"
                        | "mkv"
                        | "ts"
                        | "hls"
                        | "rawaudio"
                        | "flac"
                        | "ogg"
                        | "wav"
                        | "avi"
                        | "ass"
                        | "sup"
                        | "srt"
                        | "webvtt"
                ) {
                    return Err(USAGE);
                }
                o.format = Some(f)
            }
            "--decode" => o.decode = Some(args.next().filter(|p| p != "-").ok_or(USAGE)?),
            "--track" => o.track = Some(args.next().ok_or(USAGE)?.parse().map_err(|_| USAGE)?),
            "--packets" => {
                o.packets = Some(
                    if args
                        .peek()
                        .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
                    {
                        args.next().ok_or(USAGE)?.parse().map_err(|_| USAGE)?
                    } else {
                        usize::MAX
                    },
                )
            }
            "-H" | "--header" => {
                let h = args.next().ok_or(USAGE)?;
                let (k, v) = h.split_once(':').ok_or(USAGE)?;
                if k.trim().is_empty() || h.contains(['\r', '\n']) {
                    return Err(USAGE);
                }
                o.headers.push((k.trim().into(), v.trim().into()))
            }
            _ if !arg.starts_with('-') && o.input.is_empty() => o.input = arg,
            _ => return Err(USAGE),
        }
    }
    if o.input.is_empty()
        || o.decode.is_none() && (o.track.is_some() || o.duration.is_some() && o.packets.is_none())
        || o.decode.is_some() && o.packets.is_some()
    {
        return Err(USAGE);
    }
    probe(&o)
}

trait Demux {
    fn tracks(&self) -> &[Track];
    fn diagnostics(&mut self) -> Vec<Diagnostic>;
    fn seek(&mut self, t: i64) -> Result<SeekOutcome>;
    fn resume(&mut self, _source: Source, _timeline: Timeline) -> Result<()> {
        Err((2, "resume unsupported"))
    }
    fn packet(&mut self) -> Result<Option<Packet>>;
}

macro_rules! adapter {
    ($ty:ty $(, $module:ident)?) => {
        impl Demux for $ty {
            fn tracks(&self) -> &[Track] {
                self.tracks()
            }
            fn diagnostics(&mut self) -> Vec<Diagnostic> {
                self.take_diagnostics()
            }
            fn seek(&mut self, t: i64) -> Result<SeekOutcome> {
                self.seek(t).map_err(|_| (3, "seek failed"))
            }
            $(
            fn resume(&mut self, source: Source, timeline: Timeline) -> Result<()> {
                self.resume(source, timeline).map_err(|err| match err {
                    huitzil_container::$module::Error::Io(_) => READ,
                    huitzil_container::$module::Error::NotContinuation => (2, "reopened tracks differ"),
                    _ => (2, "cannot resume reopened stream"),
                })
            }
            )?
            fn packet(&mut self) -> Result<Option<Packet>> {
                self.read_packet().map_err(|_| READ)
            }
        }
    };
}
adapter!(AnyDemuxer<Source,HeapAllocator>, any);
adapter!(HlsDemuxer<Fetcher<'_>, HeapAllocator>);

fn rows(meta: &mut Fields, json: bool, key: &str, items: impl Iterator<Item = Fields>) {
    let mut array = Vec::new();
    for item in items {
        if json {
            array.push(item.render(true))
        } else {
            println!("{key} {}", item.render(false))
        }
    }
    if json {
        meta.value(key, format!("[{}]", array.join(",")))
    }
}

fn probe(o: &Options) -> Result<()> {
    let start = Instant::now();
    let totals = Totals::default();
    let fetch = Fetcher {
        input: &o.input,
        headers: &o.headers,
        proxy: o.proxy.as_deref(),
        timeout_ms: o.timeout_ms.unwrap_or(15_000),
        mode: if o.progressive {
            Mode::Progressive
        } else {
            Mode::Auto
        },
        totals: totals.clone(),
        client: Default::default(),
    };
    let mut src = fetch.open_input(&o.input)?;
    let format = match o.format.as_deref() {
        Some(f) => f,
        None => src.sniff()?,
    };
    let limits = Limits::default();
    let open = |src: Source| {
        let mut scan_time = None;
        let mut duration = None;
        let mut variants = Vec::new();
        let mut diagnostics = Vec::new();
        let d: Box<dyn Demux + '_> = match format {
            "mp4" | "ts" | "mkv" | "flac" | "ogg" | "avi" | "wav" | "rawaudio" | "ass" | "sup"
            | "srt" | "webvtt" => {
                let mut options = huitzil_container::any::OpenOptions::default();
                options.text_code_page = o.text_code_page;
                let mut d = AnyDemuxer::open_with(format, src, HeapAllocator, limits, &options)
                    .map_err(|_| {
                        (
                            2,
                            match format {
                                "mp4" => "cannot open MP4",
                                "ts" => "cannot open MPEG-TS",
                                "mkv" => "cannot open Matroska",
                                "flac" => "cannot open flac",
                                "ogg" => "cannot open ogg",
                                "sup" => "cannot open SUP",
                                "ass" => "cannot open ASS or unsupported code page",
                                "srt" => "cannot open SRT or unsupported code page",
                                "webvtt" => "cannot open WebVTT",
                                "avi" => "cannot open avi",
                                "wav" => "cannot open wav",
                                _ => "cannot open raw audio",
                            },
                        )
                    })?;
                if let AnyDemuxer::Mkv(mkv) = &d {
                    duration = mkv.duration_us();
                }
                if o.exact_duration
                    && let AnyDemuxer::RawAudio(raw) = &mut d
                {
                    let now = Instant::now();
                    raw.scan_duration()
                        .map_err(|_| (3, "duration scan failed"))?
                        .ok_or((3, "exact duration unavailable"))?;
                    scan_time = Some(now.elapsed().as_micros() as i64);
                }
                Box::new(d)
            }
            "hls" => {
                // URI resolution removes leading parent components from relative bases.
                let base = if input::origin(&o.input).is_none() {
                    let path = std::path::absolute(&o.input).map_err(|_| OPEN)?;
                    let path = path.to_str().ok_or(OPEN)?;
                    if cfg!(windows) {
                        path.replace('\\', "/")
                    } else {
                        path.to_owned()
                    }
                } else {
                    o.input.clone()
                };
                let mut playlist = src.playlist(&base, None)?;
                let mut options = OpenOptions::default();
                let mut sound = None;
                if let Playlist::Multivariant(m) = playlist {
                    let first = m.variants.first().ok_or((2, "no HLS variants"))?;
                    if let Some(rendition) = m.separate_sound(first)
                        && let Some(uri) = &rendition.uri
                    {
                        let list = fetch.open_input(uri)?.playlist(uri, Some(&m.defines))?;
                        let Playlist::Media(playlist) = list else {
                            return Err((2, "expected HLS media playlist"));
                        };
                        let rendition = rendition.clone();
                        sound = Some(SoundPlaylist {
                            rendition,
                            playlist,
                        });
                    }
                    playlist = fetch
                        .open_input(&first.uri)?
                        .playlist(&first.uri, Some(&m.defines))?;
                    options.imports = Some(m.defines);
                    variants = m.variants;
                    diagnostics = m.diagnostics;
                }
                let Playlist::Media(media) = playlist else {
                    return Err((2, "expected HLS media playlist"));
                };
                if media.end_list {
                    duration = Some(
                        (media.segments.iter().map(|s| s.duration_secs).sum::<f64>() * 1e6).round()
                            as i64,
                    )
                }
                let (main, alloc) = (fetch.clone(), HeapAllocator);
                let film = if let Some(sound) = sound {
                    let audio = fetch.clone();
                    HlsDemuxer::open_with_sound(main, alloc, limits, media, options, audio, sound)
                } else {
                    HlsDemuxer::open_with(main, alloc, limits, media, options)
                };
                Box::new(film.map_err(|err| match err {
                    huitzil_hls::Error::Io(_) => READ,
                    _ => (2, "cannot open HLS media"),
                })?)
            }
            _ => return Err(USAGE),
        };
        Ok((d, duration, variants, diagnostics, scan_time))
    };
    let (mut d, mut duration, variants, mut diagnostics, scan_time) = open(src)?;
    let opened = start.elapsed();
    // Keep the listing and any subsequent seek on the original demuxer.
    use huitzil_core::{AudioProfile, CodecId};
    let mut pending = std::collections::BTreeMap::new();
    let mut profiles = std::collections::BTreeMap::new();
    if !o.no_refine && o.decode.is_none() {
        for t in d.tracks() {
            let codec = t.codec.codec;
            let limit = match (codec, t.codec.audio.and_then(|a| a.profile)) {
                (CodecId::Dts, None | Some(AudioProfile::DtsCore)) => 1,
                (CodecId::TrueHd, None) => 64,
                (CodecId::Eac3, None) => 8,
                _ => continue,
            };
            pending.insert(t.id, (codec, limit));
        }
    }
    if !pending.is_empty()
        && let Ok((mut scan, ..)) = fetch.open_input(&o.input).and_then(open)
    {
        for _ in 0..500 {
            let Ok(Some(p)) = scan.packet() else { break };
            if let Some((codec, left)) = pending.get_mut(&p.track_id) {
                *left -= 1;
                if let Some(profile) = huitzil_container::audio_profile(*codec, &p.data) {
                    profiles.insert(p.track_id, profile);
                    // A later packet can still carry the first JOC payload.
                    if profile != AudioProfile::Eac3 {
                        *left = 0;
                    }
                }
                if *left == 0 {
                    pending.remove(&p.track_id);
                }
            }
            if pending.is_empty() {
                break;
            }
        }
    }
    diagnostics.extend(d.diagnostics());
    if duration.is_none() && format != "hls" {
        duration = d
            .tracks()
            .iter()
            .filter_map(|t| micros(t.duration?, t.time_base))
            .filter(|v| *v > 0)
            .max()
    }
    let mut meta = Fields::default();
    meta.string("container", format);
    if duration.is_some() {
        meta.time("duration", duration)
    }
    if format == "hls" {
        if variants.is_empty() {
            meta.string("selected", "media playlist")
        } else {
            meta.value("selected", 0)
        }
    }
    if !o.json {
        println!("{}", meta.render(false))
    }
    if !variants.is_empty() {
        rows(
            &mut meta,
            o.json,
            "variants",
            variants.iter().enumerate().map(|(i, v)| {
                let mut f = Fields::default();
                f.value("index", i);
                f.value("bandwidth", v.bandwidth);
                if let Some((w, h)) = v.resolution {
                    f.value("width", w);
                    f.value("height", h)
                }
                f
            }),
        );
    }
    rows(
        &mut meta,
        o.json,
        "tracks",
        d.tracks()
            .iter()
            .map(|t| output::track(t, profiles.get(&t.id).copied())),
    );
    if o.json {
        meta.value(
            "diagnostics",
            format!(
                "[{}]",
                diagnostics
                    .iter()
                    .map(|x| quote(x.rule))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        )
    } else {
        for x in diagnostics {
            println!("diagnostic {}", x.rule)
        }
    }
    let mut stats = Fields::default();
    if scan_time.is_some() {
        stats.time("duration_scan", scan_time);
    }
    stats.time("open", Some(opened.as_micros() as i64));
    let mut skip_packets = false;
    if let Some(t) = o.seek {
        let now = Instant::now();
        let outcome = d.seek(t)?;
        stats.time("seek", Some(now.elapsed().as_micros() as i64));
        let mut seek = Fields::default();
        match outcome {
            SeekOutcome::Done { landed_us } => seek.time("landed", Some(landed_us)),
            SeekOutcome::NeedsReopen { time_us } => {
                seek.time("reopen", Some(time_us));
                if let Some(template) = o.reopen_url.as_deref().filter(|_| format != "hls") {
                    let url = expand(template, time_us)?;
                    let timeline = if o.continues {
                        Timeline::Continues
                    } else {
                        Timeline::StartsAt(time_us)
                    };
                    d.resume(fetch.open_input(&url)?, timeline)?;
                    seek.value("reopened", true);
                    seek.string("reopen_url", &display_url(&url));
                } else {
                    skip_packets = true;
                    if format != "hls" {
                        eprintln!("huitzil-probe: use --reopen-url to follow this seek");
                    }
                }
            }
        }
        seek.value(
            "needs_reopen",
            matches!(outcome, SeekOutcome::NeedsReopen { .. }),
        );
        if o.json {
            meta.value("seek", seek.render(true))
        } else {
            println!("seek {}", seek.render(false))
        }
    }
    if o.json {
        let mut line = meta.render(true);
        line.pop();
        print!("{line}");
    }
    let result = if let Some(path) = &o.decode {
        if skip_packets {
            Err((3, "seek needs a new input"))
        } else {
            decode::write(&mut *d, o, path)
        }
    } else if let Some(n) = o.packets {
        if o.json {
            print!(",\"packets\":[")
        }
        let result = list(&mut *d, if skip_packets { 0 } else { n }, o);
        if o.json {
            print!("]")
        }
        result
    } else {
        Ok(())
    };
    drop(d);
    if o.stats {
        let s = totals.lock().map_err(|_| READ)?;
        if s.requests > 0 {
            stats.value("requests", s.requests);
            stats.value("bytes_received", s.bytes_received);
            stats.value("retries", s.retries);
            stats.value("cache_hits", s.cache_hits);
            stats.value("cache_misses", s.cache_misses);
            stats.value("interrupted_bytes", s.interrupted_bytes);
            stats.value("reconnects", s.reconnects);
        }
        if o.json {
            print!(",\"stats\":{}", stats.render(true))
        } else {
            println!("stats {}", stats.render(false))
        }
    }
    if o.json {
        println!("}}")
    }
    result
}

fn list(d: &mut dyn Demux, n: usize, o: &Options) -> Result<()> {
    let mut origin = None;
    let mut out = io::stdout().lock();
    for i in 0..n {
        if o.duration == Some(0) {
            break;
        }
        let Some(p) = d.packet()? else { break };
        // Only open diagnostics are reported. Bound later diagnostics on long inputs.
        if i % 256 == 255 {
            drop(d.diagnostics());
        }
        let tb = d
            .tracks()
            .iter()
            .find(|t| t.id == p.track_id)
            .ok_or(READ)?
            .time_base;
        if let Some(limit) = o.duration
            && let Some(t) = p.pts.or(p.dts).and_then(|x| micros(x, tb))
            && t.saturating_sub(*origin.get_or_insert(t)) >= limit
        {
            break;
        }
        let line = output::packet(&p, tb).render(o.json);
        if o.json {
            write!(out, "{}{line}", if i == 0 { "" } else { "," })
        } else {
            writeln!(out, "packet {line}")
        }
        .map_err(|_| (3, "output failed"))?;
    }
    Ok(())
}

#[test]
fn display_url_hides_only_url_secrets() {
    for (url, expected) in [
        ("http://user@example.invalid", "http://example.invalid"),
        (
            "http://user:p@ss@[::1]:8080/a@b?q#f",
            "http://[::1]:8080/a@b",
        ),
        (
            "https://example.invalid/a@b#f",
            "https://example.invalid/a@b",
        ),
        ("https://example.invalid?q=@b", "https://example.invalid"),
        ("dir/a@b?q#f", "dir/a@b?q#f"),
    ] {
        assert_eq!(display_url(url), expected);
    }
}
