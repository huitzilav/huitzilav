// SPDX-License-Identifier: MPL-2.0
//! The measured runs: engine over [`HttpSource`], and FFmpeg as a black box.

use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use huitzil_container::any::{AnyDemuxer, Error as ContainerError};
use huitzil_core::{
    AllocError, Allocator, ByteSource, HeapAllocator, IoError, Limits, Packet, PacketBuf, SeekSlot,
    Track, TrackKind, TransportHint,
};
use huitzil_hls::{HlsDemuxer, Playlist, SegmentFetcher, SegmentRequest};
use huitzil_transport_http::ConnectionTurn;

use crate::client::HttpSource;
use crate::json::{Object, Value};
use crate::server::{Mode, Server};
use crate::sha256::{Sha256, hex};
use crate::{ClientKind, Settings};

/// Directory names whose files are synthetic fixtures; their ids are the base name.
const FIXTURE_DIRS: &[&str] = &["huitzil-fmp4-fixtures", "fixtures"];

/// Fields shared by every record of one invocation.
pub struct Common {
    pub format: String,
    pub engine_commit: String,
    pub ffmpeg_version: Option<String>,
    pub cpu: Option<String>,
    pub cores: usize,
    pub input_id: String,
    pub file_size: u64,
}

impl Common {
    pub fn collect(s: &Settings) -> Result<Self, String> {
        let file_size = std::fs::metadata(&s.file)
            .map_err(|e| format!("cannot read input: {e}"))?
            .len();
        Ok(Self {
            format: match &s.format {
                Some(f) => f.clone(),
                None => {
                    let mut f = File::open(&s.file).map_err(|e| e.to_string())?;
                    let mut bytes = Vec::new();
                    f.by_ref()
                        .take(4096)
                        .read_to_end(&mut bytes)
                        .map_err(|e| e.to_string())?;
                    if let Some(n) = huitzil_container::id3_end(&bytes)
                        .map(|n| n + 4)
                        .filter(|n| {
                            *n <= Limits::default().max_box_size as usize && *n > bytes.len()
                        })
                    {
                        f.take((n - bytes.len()) as u64)
                            .read_to_end(&mut bytes)
                            .map_err(|e| e.to_string())?;
                    }
                    huitzil_container::detect_format(&bytes)
                        .ok_or("unrecognised input, try --format")?
                        .into()
                }
            },
            engine_commit: engine_commit(),
            ffmpeg_version: ffmpeg_version(s),
            cpu: cpu_model(),
            cores: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            input_id: input_id(&s.file)?,
            file_size,
        })
    }

    fn record(&self, tool: &str, s: &Settings) -> Object {
        let mut o = Object::new();
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        o.set("tool", tool)
            .set("unix_time", unix)
            .set("engine_commit", self.engine_commit.as_str())
            .set("format", self.format.as_str())
            .set("ffmpeg_bin", s.build_label())
            .set("ffmpeg_version", self.ffmpeg_version.clone())
            .set("cpu", self.cpu.clone())
            .set("cores", self.cores)
            .set(
                "mode",
                if matches!(tool, "local" | "parity") {
                    "local"
                } else {
                    s.net.mode.as_str()
                },
            )
            .set("client", (tool == "engine").then_some(s.client.as_str()))
            .set(
                "open_tail_bytes",
                (tool == "engine" && s.client == ClientKind::Transport)
                    .then_some(u64::from(s.open_tail_bytes)),
            )
            .set("rtt_ms", ms(s.net.rtt))
            .set("connect_rtt", s.net.connect_rtt)
            .set("rate_bps", s.net.rate_bps)
            .set(
                "block_bytes",
                (tool == "engine" && s.net.mode == Mode::Ranged).then_some(s.block),
            )
            .set("input_id", self.input_id.as_str())
            .set("file_size", self.file_size);
        o
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Base name for synthetic fixtures; otherwise the first 12 hex chars of the SHA-256.
pub fn input_id(path: &Path) -> Result<String, String> {
    let in_fixtures = path
        .canonicalize()
        .ok()
        .and_then(|p| {
            p.parent()
                .and_then(|d| d.file_name())
                .map(|n| FIXTURE_DIRS.iter().any(|f| n == *f))
        })
        .unwrap_or(false);
    if in_fixtures && let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        return Ok(name.to_string());
    }
    let mut f = File::open(path).map_err(|e| format!("cannot read input: {e}"))?;
    let mut h = Sha256::default();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("cannot read input: {e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finish())[..12].to_string())
}

fn command_line(cmd: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    Some(s.lines().next()?.trim().to_string()).filter(|s| !s.is_empty())
}

fn engine_commit() -> String {
    let dir = env!("CARGO_MANIFEST_DIR");
    let Some(hash) = command_line("git", &["-C", dir, "rev-parse", "--short", "HEAD"]) else {
        return "unknown".into();
    };
    let dirty = Command::new("git")
        .args(["-C", dir, "status", "--porcelain", "--untracked-files=no"])
        .stderr(Stdio::null())
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if dirty { format!("{hash}-dirty") } else { hash }
}

fn ffmpeg_version(s: &Settings) -> Option<String> {
    // "ffmpeg version 9.0.2 Copyright ..." -> "9.0.2"
    command_line(s.program("ffmpeg"), &["-hide_banner", "-version"])
        .and_then(|l| l.split_whitespace().nth(2).map(ToString::to_string))
}

fn cpu_model() -> Option<String> {
    let s = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    s.lines()
        .find(|l| l.starts_with("model name"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_string())
}

/// Process peak resident set size in KiB (`VmHWM`).
fn peak_rss_kib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    s.lines()
        .find(|l| l.starts_with("VmHWM:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Allocator wrapper that tracks live and peak packet bytes. The bench loop
/// calls [`CountingAllocator::release`] when it drops a packet.
#[derive(Clone, Default)]
pub struct CountingAllocator {
    live: Arc<AtomicU64>,
    peak: Arc<AtomicU64>,
}

impl CountingAllocator {
    pub fn release(&self, n: usize) {
        self.live.fetch_sub(n as u64, Ordering::Relaxed);
    }

    #[must_use]
    pub fn peak(&self) -> u64 {
        self.peak.load(Ordering::Relaxed)
    }
}

impl Allocator for CountingAllocator {
    fn alloc(&mut self, size: usize) -> Result<PacketBuf, AllocError> {
        self.record(HeapAllocator.alloc(size)?)
    }
    fn alloc_copy(&mut self, bytes: &[u8]) -> Result<PacketBuf, AllocError> {
        self.record(HeapAllocator.alloc_copy(bytes)?)
    }
}
impl CountingAllocator {
    fn record(&self, buf: PacketBuf) -> Result<PacketBuf, AllocError> {
        let size = buf.len();
        let live = self.live.fetch_add(size as u64, Ordering::Relaxed) + size as u64;
        self.peak.fetch_max(live, Ordering::Relaxed);
        Ok(buf)
    }
}

#[derive(Debug)]
enum DemuxStepErr {
    Interrupted,
    Other(String),
}

impl DemuxStepErr {
    fn from_container(e: ContainerError) -> Self {
        match e {
            ContainerError::Io(IoError::Interrupted) => Self::Interrupted,
            other => Self::Other(other.to_string()),
        }
    }
    fn from_hls(e: huitzil_hls::Error) -> Self {
        match e {
            huitzil_hls::Error::Io(IoError::Interrupted) => Self::Interrupted,
            other => Self::Other(other.to_string()),
        }
    }
}

enum BenchDemuxer<A: Allocator> {
    Container(AnyDemuxer<BenchSource, A>),
    LocalHls(Box<HlsDemuxer<local::Files, A>>),
    Hls(Box<HlsDemuxer<BenchSegmentFetcher, A>>),
}
macro_rules! dispatch {
    ($this:expr,$d:ident,$op:expr) => {
        match $this {
            BenchDemuxer::Container($d) => $op,
            BenchDemuxer::LocalHls($d) => $op,
            BenchDemuxer::Hls($d) => $op,
        }
    };
}
impl<A: Allocator> BenchDemuxer<A> {
    fn open(format: &str, src: BenchSource, alloc: A, limits: Limits) -> Result<Self, String> {
        AnyDemuxer::open(format, src, alloc, limits)
            .map(Self::Container)
            .map_err(|e| e.to_string())
    }
    fn tracks(&self) -> &[Track] {
        dispatch!(self, d, d.tracks())
    }
    fn read_packet(&mut self) -> Result<Option<Packet>, String> {
        dispatch!(self, d, d.read_packet().map_err(|e| e.to_string()))
    }
    fn take_diagnostics_len(&mut self) -> usize {
        dispatch!(self, d, d.take_diagnostics().len())
    }
    fn seek(&mut self, target_us: i64) -> Result<(), String> {
        dispatch!(
            self,
            d,
            d.seek(target_us).map(|_| ()).map_err(|e| e.to_string())
        )
    }
    fn seek_interruptible(&mut self, target_us: i64) -> Result<(), DemuxStepErr> {
        match self {
            Self::Container(d @ (AnyDemuxer::Mp4(_) | AnyDemuxer::Ts(_) | AnyDemuxer::Mkv(_))) => d
                .seek(target_us)
                .map(|_| ())
                .map_err(DemuxStepErr::from_container),
            other @ (Self::LocalHls(_) | Self::Container(_)) => {
                other.seek(target_us).map_err(DemuxStepErr::Other)
            }
            Self::Hls(d) => d
                .seek(target_us)
                .map(|_| ())
                .map_err(DemuxStepErr::from_hls),
        }
    }

    fn read_packet_interruptible(&mut self) -> Result<Option<Packet>, DemuxStepErr> {
        match self {
            Self::Container(d @ (AnyDemuxer::Mp4(_) | AnyDemuxer::Ts(_) | AnyDemuxer::Mkv(_))) => {
                d.read_packet().map_err(DemuxStepErr::from_container)
            }
            other @ (Self::LocalHls(_) | Self::Container(_)) => {
                other.read_packet().map_err(DemuxStepErr::Other)
            }
            Self::Hls(d) => d.read_packet().map_err(DemuxStepErr::from_hls),
        }
    }
}

#[derive(Clone, Default)]
struct SharedCounters {
    delivered: Arc<AtomicU64>,
    hints: Arc<AtomicU64>,
    interrupted_bytes: Arc<AtomicU64>,
}

enum BenchSource {
    Local(File, u64),
    Simple {
        inner: HttpSource,
        counters: SharedCounters,
    },
    Transport {
        inner: huitzil_transport_http::HttpSource,
        counters: SharedCounters,
    },
}

impl Drop for BenchSource {
    fn drop(&mut self) {
        if let Self::Transport { inner, counters } = self {
            counters
                .interrupted_bytes
                .fetch_add(inner.stats().interrupted_bytes, Ordering::Relaxed);
        }
    }
}

impl BenchSource {
    fn open(srv: &Server, s: &Settings) -> Result<Self, String> {
        Self::open_target(
            srv.addr(),
            srv.url_path(),
            &srv.url(),
            s,
            SharedCounters::default(),
            None,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_target(
        addr: SocketAddr,
        path: &str,
        url: &str,
        s: &Settings,
        counters: SharedCounters,
        transport_mode: Option<huitzil_transport_http::Mode>,
        http_client: Option<&huitzil_transport_http::HttpClient>,
        interrupter: Option<huitzil_transport_http::Interrupter>,
        turn: Option<ConnectionTurn>,
    ) -> Result<Self, String> {
        match s.client {
            ClientKind::Simple => HttpSource::open(addr, path, s.net.mode, s.block)
                .map(|inner| Self::Simple { inner, counters })
                .map_err(|e| format!("http: {e}")),
            ClientKind::Transport => {
                let mut cfg = huitzil_transport_http::HttpConfig::new(url.to_string());
                cfg.block_size = u32::try_from(s.block).unwrap_or(1024 * 1024);
                cfg.open_tail_bytes = s.open_tail_bytes;
                cfg.interrupter = interrupter;
                cfg.turn = turn;
                let mode = transport_mode.unwrap_or(match s.net.mode {
                    Mode::Ranged => huitzil_transport_http::Mode::Auto,
                    Mode::Forward => huitzil_transport_http::Mode::Progressive,
                });
                let res = match http_client {
                    Some(client) => {
                        huitzil_transport_http::HttpSource::open_with_client(client, cfg, mode)
                    }
                    None => huitzil_transport_http::HttpSource::open(cfg, mode),
                };
                res.map(|inner| Self::Transport { inner, counters })
                    .map_err(|e| format!("http: {e}"))
            }
        }
    }
}

impl ByteSource for BenchSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        match self {
            Self::Local(f, _) => {
                use std::io::{Seek, SeekFrom};
                f.seek(SeekFrom::Start(offset))?;
                Ok(f.read(buf)?)
            }
            Self::Simple { inner, counters } => {
                let n = inner.read_at(offset, buf)?;
                counters.delivered.fetch_add(n as u64, Ordering::Relaxed);
                Ok(n)
            }
            Self::Transport { inner, counters } => {
                let n = inner.read_at(offset, buf)?;
                counters.delivered.fetch_add(n as u64, Ordering::Relaxed);
                Ok(n)
            }
        }
    }

    fn size(&self) -> Option<u64> {
        match self {
            Self::Local(_, len) => Some(*len),
            Self::Simple { inner, .. } => inner.size(),
            Self::Transport { inner, .. } => inner.size(),
        }
    }

    fn seekable(&self) -> bool {
        match self {
            Self::Local(..) => true,
            Self::Simple { inner, .. } => inner.seekable(),
            Self::Transport { inner, .. } => inner.seekable(),
        }
    }

    fn resident(&self, offset: u64, len: u64) -> bool {
        match self {
            Self::Local(..) => true,
            Self::Simple { inner, .. } => inner.resident(offset, len),
            Self::Transport { inner, .. } => inner.resident(offset, len),
        }
    }

    fn aborted(&self) -> bool {
        match self {
            Self::Local(..) => false,
            Self::Simple { inner, .. } => inner.aborted(),
            Self::Transport { inner, .. } => inner.aborted(),
        }
    }

    fn hint(&mut self, hint: TransportHint) {
        match self {
            Self::Local(..) => (),
            Self::Simple { inner, counters } => {
                counters.hints.fetch_add(1, Ordering::Relaxed);
                inner.hint(hint);
            }
            Self::Transport { inner, counters } => {
                counters.hints.fetch_add(1, Ordering::Relaxed);
                inner.hint(hint);
            }
        }
    }
}

/// Optional byte-range slice wrapper over a [`BenchSource`] for `EXT-X-BYTERANGE`.
struct SegmentSource {
    inner: BenchSource,
    range: Option<(u64, u64)>,
}

impl ByteSource for SegmentSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        match self.range {
            None => self.inner.read_at(offset, buf),
            Some((base, len)) => {
                if offset >= len {
                    return Ok(0);
                }
                let avail = usize::try_from(len - offset).unwrap_or(buf.len());
                let want = buf.len().min(avail);
                self.inner.read_at(base + offset, &mut buf[..want])
            }
        }
    }

    fn size(&self) -> Option<u64> {
        match self.range {
            None => self.inner.size(),
            Some((_, len)) => Some(len),
        }
    }

    fn seekable(&self) -> bool {
        self.inner.seekable()
    }

    fn resident(&self, offset: u64, len: u64) -> bool {
        match self.range {
            None => self.inner.resident(offset, len),
            Some((base, size)) => {
                offset >= size
                    || base
                        .checked_add(offset)
                        .is_some_and(|pos| self.inner.resident(pos, len.min(size - offset)))
            }
        }
    }

    fn aborted(&self) -> bool {
        self.inner.aborted()
    }

    fn hint(&mut self, hint: TransportHint) {
        self.inner.hint(hint);
    }
}

struct PrefetchedSegment {
    kind: huitzil_hls::RequestKind,
    uri: String,
    byte_range: Option<(u64, u64)>,
    worker: Option<std::thread::JoinHandle<Option<SegmentSource>>>,
}

impl PrefetchedSegment {
    fn matches(&self, req: &SegmentRequest<'_>) -> bool {
        self.kind == req.kind && self.uri == req.uri && self.byte_range == req.byte_range
    }

    fn finish(&mut self) -> Option<SegmentSource> {
        self.worker.take()?.join().ok().flatten()
    }
}

impl Drop for PrefetchedSegment {
    fn drop(&mut self) {
        // Never detach a request on replacement, failure or benchmark teardown.
        self.finish();
    }
}

#[derive(Clone)]
struct SegmentClient {
    addr: SocketAddr,
    settings: Settings,
    http_client: Option<huitzil_transport_http::HttpClient>,
    interrupter: Option<huitzil_transport_http::Interrupter>,
    counters: SharedCounters,
}

struct BenchSegmentFetcher {
    client: SegmentClient,
    segments_opened: Arc<AtomicU64>,
    segments_prefetched: Arc<AtomicU64>,
    prefetched: Option<PrefetchedSegment>,
}

impl SegmentClient {
    fn open_fresh(
        &self,
        req: &SegmentRequest<'_>,
        turn: Option<ConnectionTurn>,
    ) -> Result<SegmentSource, IoError> {
        let path = uri_path(req.uri);
        // For `--client transport`, fetch whole segments in one streaming GET
        // (`Mode::Progressive`); keep `Mode::Auto` for `EXT-X-BYTERANGE` segments.
        let transport_mode = if self.settings.client == ClientKind::Transport {
            Some(if req.byte_range.is_some() {
                huitzil_transport_http::Mode::Auto
            } else {
                huitzil_transport_http::Mode::Progressive
            })
        } else {
            None
        };
        let inner = BenchSource::open_target(
            self.addr,
            path,
            req.uri,
            &self.settings,
            self.counters.clone(),
            transport_mode,
            self.http_client.as_ref(),
            self.interrupter.clone(),
            turn,
        )
        .map_err(std::io::Error::other)?;
        Ok(SegmentSource {
            inner,
            range: req.byte_range,
        })
    }
}

fn uri_path(uri: &str) -> &str {
    if let Some(rest) = uri.strip_prefix("http://")
        && let Some(idx) = rest.find('/')
    {
        return &rest[idx..];
    }
    uri
}

impl SegmentFetcher for BenchSegmentFetcher {
    type Source = SegmentSource;

    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
        self.segments_opened.fetch_add(1, Ordering::Relaxed);
        let mut pending = self.prefetched.take();
        if let Some(prepared) = pending.as_mut()
            && prepared.matches(req)
            && let Some(source) = prepared.finish()
        {
            return Ok(source);
        }
        // Release a stale response immediately. If headers are still in
        // flight, overlap their wait with the authoritative request.
        if pending
            .as_ref()
            .and_then(|p| p.worker.as_ref())
            .is_some_and(|w| w.is_finished())
        {
            drop(pending);
        }
        self.client.open_fresh(req, None)
    }

    fn open_init(
        &mut self,
        init: &SegmentRequest<'_>,
        media: &SegmentRequest<'_>,
    ) -> Result<Self::Source, IoError> {
        self.segments_opened.fetch_add(1, Ordering::Relaxed);
        let (segment, turn) = ConnectionTurn::pair();
        self.prefetch(media, Some(segment));
        let result = self.client.open_fresh(init, Some(turn));
        if result.is_err() {
            self.prefetched = None;
        }
        result
    }

    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        self.prefetch(req, None);
    }
}

impl BenchSegmentFetcher {
    fn prefetch(&mut self, req: &SegmentRequest<'_>, turn: Option<ConnectionTurn>) {
        if self.client.settings.client != ClientKind::Transport {
            return;
        }
        if self.prefetched.as_ref().is_some_and(|p| p.matches(req)) {
            return;
        }
        self.prefetched = None;
        // Progressive open waits for headers. An advisory hint must not
        // charge that wait to the landing packet.
        let client = self.client.clone();
        let counter = self.segments_prefetched.clone();
        let kind = req.kind;
        let byte_range = req.byte_range;
        let uri = req.uri.to_owned();
        if let Ok(worker) = std::thread::Builder::new().spawn(move || {
            let source = client
                .open_fresh(
                    &SegmentRequest {
                        kind,
                        byte_range,
                        uri: &uri,
                    },
                    turn,
                )
                .ok()?;
            counter.fetch_add(1, Ordering::Relaxed);
            Some(source)
        }) {
            self.prefetched = Some(PrefetchedSegment {
                kind,
                byte_range,
                uri: req.uri.to_owned(),
                worker: Some(worker),
            });
        }
    }
}

fn read_all_source(src: &mut BenchSource) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut pos = 0u64;
    loop {
        let n = src
            .read_at(pos, &mut buf)
            .map_err(|e| format!("playlist read: {e}"))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        pos += n as u64;
    }
    Ok(out)
}

type Imports = Option<std::collections::BTreeMap<String, String>>;
fn media_playlist(
    uri: &str,
    mut read: impl FnMut(&str) -> Result<Vec<u8>, String>,
) -> Result<(huitzil_hls::MediaPlaylist, Imports), String> {
    let mut load = |uri: &str, imports: &Imports| {
        huitzil_hls::parse_with_options(&read(uri)?, uri, imports.as_ref(), &Limits::default())
            .map(|p| p.playlist)
            .map_err(|e| e.to_string())
    };
    let mut imports = None;
    let mut playlist = load(uri, &imports)?;
    if let Playlist::Multivariant(m) = playlist {
        imports = Some(m.defines);
        playlist = load(&m.variants.first().ok_or("no variants")?.uri, &imports)?;
    }
    let Playlist::Media(media) = playlist else {
        return Err("expected media playlist".into());
    };
    Ok((media, imports))
}

fn seek_target_us(s: &Settings) -> i64 {
    i64::try_from(s.target_s)
        .unwrap_or(i64::MAX / 1_000_000)
        .saturating_mul(1_000_000)
}

fn start_hint(s: &Settings) -> Option<i64> {
    s.start_hint
        .then(|| if s.immediate { seek_target_us(s) } else { 0 })
}

fn open_hls(
    srv: &Server,
    s: &Settings,
    alloc: CountingAllocator,
    counters: SharedCounters,
    segments_opened: Arc<AtomicU64>,
    segments_prefetched: Arc<AtomicU64>,
    interrupter: Option<huitzil_transport_http::Interrupter>,
) -> Result<(BenchDemuxer<CountingAllocator>, u64), String> {
    let http_client = if s.client == ClientKind::Transport {
        Some(
            huitzil_transport_http::HttpClient::new(
                &huitzil_transport_http::HttpClientConfig::default(),
            )
            .map_err(|e| format!("http client: {e}"))?,
        )
    } else {
        None
    };
    let mut playlist_len = 0;
    let (media, imports) = media_playlist(&srv.url(), |uri| {
        let mut src = BenchSource::open_target(
            srv.addr(),
            uri_path(uri),
            uri,
            s,
            counters.clone(),
            None,
            http_client.as_ref(),
            None,
            None,
        )?;
        let bytes = read_all_source(&mut src)?;
        playlist_len += bytes.len() as u64;
        Ok(bytes)
    })?;
    let fetcher = BenchSegmentFetcher {
        client: SegmentClient {
            addr: srv.addr(),
            settings: s.clone(),
            http_client,
            interrupter,
            counters,
        },
        segments_opened,
        segments_prefetched,
        prefetched: None,
    };
    let mut options = huitzil_hls::OpenOptions::default();
    options.imports = imports;
    options.start_time_us = start_hint(s);
    options.seek_tolerance_us = s.seek_tolerance_us.unwrap_or_default();
    let demux = HlsDemuxer::open_with(fetcher, alloc, Limits::default(), media, options)
        .map_err(|e| e.to_string())?;
    Ok((BenchDemuxer::Hls(Box::new(demux)), playlist_len))
}

/// Engine run: open (tracks known), then a full `read_packet()` loop.
pub fn engine(s: &Settings, c: &Common) -> Result<Object, String> {
    let mut rec = c.record("engine", s);
    let srv =
        Server::serve(&s.file, s.net, c.format == "hls").map_err(|e| format!("server: {e}"))?;
    let alloc = CountingAllocator::default();
    let t0 = Instant::now();
    let hls = c.format == "hls";
    let counters = SharedCounters::default();
    let segments_opened = Arc::new(AtomicU64::new(0));
    let segments_prefetched = Arc::new(AtomicU64::new(0));
    let mut playlist_bytes: Option<u64> = None;
    let mut simple_counts = None;
    let opened = if hls {
        match open_hls(
            &srv,
            s,
            alloc.clone(),
            counters.clone(),
            Arc::clone(&segments_opened),
            Arc::clone(&segments_prefetched),
            None,
        ) {
            Ok((d, plen)) => {
                playlist_bytes = Some(plen);
                Ok(d)
            }
            Err(e) => Err(e),
        }
    } else {
        match BenchSource::open_target(
            srv.addr(),
            srv.url_path(),
            &srv.url(),
            s,
            counters.clone(),
            None,
            None,
            None,
            None,
        ) {
            Ok(src) => {
                if let BenchSource::Simple { ref inner, .. } = src {
                    simple_counts = Some(inner.counts_handle());
                }
                BenchDemuxer::open(&c.format, src, alloc.clone(), Limits::default())
            }
            Err(e) => Err(e),
        }
    };
    let open_time = t0.elapsed();
    let open_counts = srv.counts();
    let (open_rx, open_consumed, open_hints) = if let Some(c) = &simple_counts {
        let g = *c.lock().unwrap_or_else(|e| e.into_inner());
        (g.bytes_received, g.bytes_delivered, g.hints)
    } else {
        (
            open_counts.bytes,
            counters.delivered.load(Ordering::Relaxed),
            counters.hints.load(Ordering::Relaxed),
        )
    };
    let mut demux = match opened {
        Ok(d) => d,
        Err(e) => {
            rec.set("error", e)
                .set("open_requests", open_counts.requests)
                .set("open_bytes", open_counts.bytes)
                .set("open_connections", open_counts.connections);
            if hls {
                rec.set("segments_opened", segments_opened.load(Ordering::Relaxed))
                    .set(
                        "segments_prefetched",
                        segments_prefetched.load(Ordering::Relaxed),
                    )
                    .set("playlist_bytes", playlist_bytes);
            }
            return Ok(rec);
        }
    };
    rec.set("open_ms", ms(open_time))
        .set("open_requests", open_counts.requests)
        .set("open_bytes", open_counts.bytes)
        .set("open_connections", open_counts.connections)
        .set("open_bytes_received", open_rx)
        .set("open_bytes_consumed", open_consumed)
        .set("open_hints", open_hints)
        .set("tracks", demux.tracks().len());

    let mut packets = 0u64;
    let mut payload = 0u64;
    let mut diagnostics = demux.take_diagnostics_len();
    let mut error = None;
    loop {
        match demux.read_packet() {
            Ok(Some(p)) => {
                packets += 1;
                payload += p.data.len() as u64;
                alloc.release(p.data.len());
            }
            Ok(None) => break,
            Err(e) => {
                error = Some(e);
                break;
            }
        }
        diagnostics += demux.take_diagnostics_len();
    }
    diagnostics += demux.take_diagnostics_len();
    let full_time = t0.elapsed();
    let total_hints = if let Some(c) = &simple_counts {
        c.lock().unwrap_or_else(|e| e.into_inner()).hints
    } else {
        counters.hints.load(Ordering::Relaxed)
    };
    drop(demux);
    let total = srv.counts();
    rec.set("full_ms", ms(full_time))
        .set("packets", packets)
        .set("payload_bytes", payload)
        .set("diagnostics", diagnostics)
        .set("total_requests", total.requests)
        .set("total_bytes", total.bytes)
        .set("total_connections", total.connections)
        .set("total_hints", total_hints);
    if hls {
        rec.set("segments_opened", segments_opened.load(Ordering::Relaxed))
            .set(
                "segments_prefetched",
                segments_prefetched.load(Ordering::Relaxed),
            )
            .set("playlist_bytes", playlist_bytes);
    }
    rec.set("peak_packet_bytes", alloc.peak())
        .set("peak_rss_kib", peak_rss_kib())
        .set("error", error);
    Ok(rec)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WarmupStats {
    keyframes: u64,
    packets: u64,
    bytes: u64,
    elapsed: Duration,
}

fn warmup_read<F>(keyframes: u64, track_id: Option<u32>, mut read_packet: F) -> Result<u64, String>
where
    F: FnMut() -> Result<Option<Packet>, String>,
{
    let mut packets = 0u64;
    let mut seen = 0u64;
    while seen < keyframes {
        let Some(p) = read_packet()? else {
            break;
        };
        packets += 1;
        if p.keyframe && track_id.is_none_or(|id| p.track_id == id) {
            seen += 1;
        }
    }
    Ok(packets)
}

fn warmup_demux(
    demux: &mut BenchDemuxer<CountingAllocator>,
    alloc: &CountingAllocator,
    srv: &Server,
    keyframes: u64,
    baseline: crate::server::Counts,
) -> Result<(Option<WarmupStats>, crate::server::Counts), String> {
    if keyframes == 0 {
        return Ok((None, baseline));
    }
    let warmup_track = demux
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .or_else(|| demux.tracks().first())
        .map(|t| t.id);
    let t_warmup = Instant::now();
    let packets = warmup_read(keyframes, warmup_track, || {
        let p = demux.read_packet()?;
        if let Some(ref pkt) = p {
            alloc.release(pkt.data.len());
        }
        Ok(p)
    })?;
    let elapsed = t_warmup.elapsed();
    let after = srv.counts();
    let stats = WarmupStats {
        keyframes,
        packets,
        bytes: after.bytes.saturating_sub(baseline.bytes),
        elapsed,
    };
    Ok((Some(stats), after))
}

fn record_warmup(rec: &mut Object, stats: Option<WarmupStats>) {
    if let Some(w) = stats {
        rec.set("warmup_keyframes", w.keyframes)
            .set("warmup_packets", w.packets)
            .set("warmup_bytes", w.bytes)
            .set("warmup_ms", ms(w.elapsed));
    }
}

fn read_first_video(
    demux: &mut BenchDemuxer<CountingAllocator>,
    alloc: &CountingAllocator,
    video_track: Option<u32>,
) -> Result<(Option<i64>, u64), String> {
    let mut first_video_pts = None;
    let mut packets_read = 0u64;
    while let Some(p) = demux.read_packet()? {
        packets_read += 1;
        alloc.release(p.data.len());
        if video_track.is_none_or(|id| p.track_id == id) {
            first_video_pts = p.pts;
            break;
        }
    }
    Ok((first_video_pts, packets_read))
}

/// Open, prime playback unless the seek is immediate, settle, then seek and read through the landing packet.
pub fn seek(s: &Settings, c: &Common) -> Result<Object, String> {
    if s.seek_tolerance_us.is_some() && c.format != "hls" {
        return Err("--seek-tolerance applies to HLS seek".into());
    }
    if s.capi {
        #[cfg(feature = "capi")]
        return capi::seek(s, c);
        #[cfg(not(feature = "capi"))]
        return Err("--capi needs a build with --features capi".into());
    }
    let mut rec = c.record("engine", s);
    let srv =
        Server::serve(&s.file, s.net, c.format == "hls").map_err(|e| format!("server: {e}"))?;
    let alloc = CountingAllocator::default();
    let hls = c.format == "hls";
    let counters = SharedCounters::default();
    let segments_opened = Arc::new(AtomicU64::new(0));
    let segments_prefetched = Arc::new(AtomicU64::new(0));
    let mut playlist_bytes: Option<u64> = None;
    let target_us = seek_target_us(s);
    let t0 = Instant::now();
    let mut demux = if hls {
        let (d, plen) = open_hls(
            &srv,
            s,
            alloc.clone(),
            counters,
            Arc::clone(&segments_opened),
            Arc::clone(&segments_prefetched),
            None,
        )?;
        playlist_bytes = Some(plen);
        d
    } else {
        let src = BenchSource::open(&srv, s)?;
        let mut options = huitzil_container::any::OpenOptions::default();
        options.start_time_us = start_hint(s);
        BenchDemuxer::Container(
            AnyDemuxer::open_with(&c.format, src, alloc.clone(), Limits::default(), &options)
                .map_err(|e| e.to_string())?,
        )
    };
    let open_time = t0.elapsed();
    let open_counts = srv.counts();
    let (warmup_stats, _) =
        warmup_demux(&mut demux, &alloc, &srv, s.warmup_keyframes, open_counts)?;
    let video_track = demux
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .map(|t| t.id);

    // A keyframe warmup already read through the first video packet.
    let mut first_video_time = None;
    if s.warmup_keyframes == 0 && !s.immediate {
        read_first_video(&mut demux, &alloc, video_track)?;
        first_video_time = Some(t0.elapsed());
    }
    std::thread::sleep(s.settle);
    let seek_base_counts = srv.counts();
    let t_seek = Instant::now();
    let landing = if let BenchDemuxer::Hls(d) = &mut demux {
        // HLS-D28: CLI positions are relative to the listed start.
        Some(
            d.seek(d.start_us().saturating_add(target_us))
                .map_err(|e| e.to_string())?,
        )
    } else {
        demux.seek(target_us)?;
        None
    };
    let (first_video_pts, packets_read) = read_first_video(&mut demux, &alloc, video_track)?;
    let seek_time = t_seek.elapsed();
    drop(demux);
    let total = srv.counts();
    rec.set("open_ms", ms(open_time))
        .set("open_requests", open_counts.requests)
        .set("open_bytes", open_counts.bytes)
        .set("open_connections", open_counts.connections);
    // Open through the first video packet: work an open defers to the first read shows up here.
    if let Some(t) = first_video_time {
        rec.set("open_first_video_ms", ms(t));
    }
    record_warmup(&mut rec, warmup_stats);
    if let Some(huitzil_hls::SeekOutcome::Done { landed_us }) = landing {
        rec.set("landed_us", landed_us);
    }
    rec.set("seek_target_s", s.target_s)
        .set("immediate", s.immediate)
        .set("start_hint", s.start_hint)
        .set(
            "seek_tolerance_ms",
            s.seek_tolerance_us.unwrap_or_default() as f64 / 1000.,
        )
        .set("settle_ms", ms(s.settle))
        .set("seek_ms", ms(seek_time))
        .set(
            "seek_requests",
            total.requests.saturating_sub(seek_base_counts.requests),
        )
        .set(
            "seek_bytes",
            total.bytes.saturating_sub(seek_base_counts.bytes),
        )
        .set("total_connections", total.connections)
        .set("seek_packets", packets_read)
        .set("first_video_pts", first_video_pts);
    if hls {
        rec.set("segments_opened", segments_opened.load(Ordering::Relaxed))
            .set(
                "segments_prefetched",
                segments_prefetched.load(Ordering::Relaxed),
            )
            .set("playlist_bytes", playlist_bytes);
    }
    rec.set("peak_rss_kib", peak_rss_kib())
        .set("open_seek_ms", ms(open_time + seek_time));
    drop(srv);
    if s.bin.is_some() {
        record_ffprobe_seek(&mut rec, s, hls)?;
    }
    Ok(rec)
}

// Use an independent pacer and counters. ffprobe opens the input on every invocation.
fn record_ffprobe_seek(rec: &mut Object, s: &Settings, hls: bool) -> Result<(), String> {
    let srv = Server::serve(&s.file, s.net, hls).map_err(|e| format!("server: {e}"))?;
    let interval = format!("{}%+#1", s.target_s);
    if s.net.trace_requests {
        eprintln!("ffprobe target {}s", s.target_s);
    }
    let mut command = Command::new(s.program("ffprobe"));
    command
        .args([
            "-v",
            "error",
            "-read_intervals",
            &interval,
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time,pos",
        ])
        .arg(srv.url());
    let start = Instant::now();
    let out = command
        .output()
        .map_err(|e| format!("cannot run ffprobe: {e}"))?;
    let elapsed = start.elapsed();
    let counts = settle(&srv);
    rec.set("ffprobe_open_seek_ms", ms(elapsed))
        .set("ffprobe_open_seek_requests", counts.requests)
        .set("ffprobe_open_seek_bytes", counts.bytes)
        .set("ffprobe_exit", out.status.code())
        .set(
            "ffprobe_has_packet",
            out.status.success() && !out.stdout.is_empty(),
        );
    Ok(())
}

/// FFmpeg baseline: `ffprobe` until the streams are known, then a full
/// `ffmpeg -c copy -f null` read. Each phase gets a fresh server.
pub fn ffmpeg(s: &Settings, c: &Common) -> Result<Object, String> {
    let mut rec = c.record("ffmpeg", s);

    // Process start-up cost alone, so readers can separate it from network time.
    let t0 = Instant::now();
    let startup_ok = Command::new(s.program("ffprobe"))
        .args(["-hide_banner", "-version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success());
    rec.set("probe_startup_ms", startup_ok.then(|| ms(t0.elapsed())));

    let srv =
        Server::serve(&s.file, s.net, c.format == "hls").map_err(|e| format!("server: {e}"))?;
    let t0 = Instant::now();
    let out = Command::new(s.program("ffprobe"))
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(srv.url())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run ffprobe: {e}"))?;
    let probe_time = t0.elapsed();
    let counts = settle(&srv);
    drop(srv);
    let streams = String::from_utf8_lossy(&out.stdout)
        .matches("\"codec_type\"")
        .count();
    rec.set("open_ms", ms(probe_time))
        .set("open_requests", counts.requests)
        .set("open_bytes", counts.bytes)
        .set("open_connections", counts.connections)
        .set("tracks", streams)
        .set("probe_exit", out.status.code());

    let srv =
        Server::serve(&s.file, s.net, c.format == "hls").map_err(|e| format!("server: {e}"))?;
    let time_bin = Path::new("/usr/bin/time");
    let rss_file =
        std::env::temp_dir().join(format!("huitzil-bench-rss-{}.txt", std::process::id()));
    let mut cmd = if time_bin.exists() {
        let mut c = Command::new(time_bin);
        c.arg("-f")
            .arg("%M")
            .arg("-o")
            .arg(&rss_file)
            .arg(s.program("ffmpeg"));
        c
    } else {
        Command::new(s.program("ffmpeg"))
    };
    cmd.args(["-nostdin", "-v", "error", "-i"])
        .arg(srv.url())
        .args(["-map", "0", "-c", "copy", "-f", "null", "-"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let t0 = Instant::now();
    let status = cmd
        .status()
        .map_err(|e| format!("cannot run ffmpeg: {e}"))?;
    let full_time = t0.elapsed();
    let counts = settle(&srv);
    drop(srv);
    let rss = if time_bin.exists() {
        let v = std::fs::read_to_string(&rss_file)
            .ok()
            .and_then(|t| t.lines().last().and_then(|l| l.trim().parse::<u64>().ok()));
        let _ = std::fs::remove_file(&rss_file);
        v
    } else {
        None
    };
    rec.set("full_ms", ms(full_time))
        .set("total_requests", counts.requests)
        .set("total_bytes", counts.bytes)
        .set("total_connections", counts.connections)
        .set("full_exit", status.code())
        .set("peak_rss_kib", rss);
    Ok(rec)
}

/// Lets connection threads finish their last write before reading the counters.
fn settle(srv: &Server) -> crate::server::Counts {
    let mut last = srv.counts();
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(10));
        let now = srv.counts();
        if now == last {
            return now;
        }
        last = now;
    }
    last
}

fn num(o: &Object, k: &str) -> String {
    match o.get(k) {
        Some(Value::Int(i)) => i.to_string(),
        Some(Value::Float(f)) => format!("{f:.0}"),
        _ => "-".into(),
    }
}

/// One-line human summary of an engine and an FFmpeg record.
#[must_use]
pub fn summary(e: &Object, f: &Object) -> String {
    format!(
        "open: engine {} req / {} B / {} ms vs ffprobe {} req / {} B / {} ms; full: engine {} ms, {} KiB RSS vs ffmpeg {} ms, {} KiB RSS",
        num(e, "open_requests"),
        num(e, "open_bytes"),
        num(e, "open_ms"),
        num(f, "open_requests"),
        num(f, "open_bytes"),
        num(f, "open_ms"),
        num(e, "full_ms"),
        num(e, "peak_rss_kib"),
        num(f, "full_ms"),
        num(f, "peak_rss_kib"),
    )
}

#[derive(Debug)]
struct ScrubOutcome {
    final_input_to_first_video: Duration,
    seeks_started: u64,
    seeks_interrupted: u64,
    landing_pts: Option<i64>,
}

/// Core scrub loop: a poster thread posts `targets_us` to a [`SeekSlot`] at `interval`
/// (calling `on_interrupt` unless `no_interrupt` is set), while the calling thread loops
/// `take -> seek -> first video packet` until the final generation lands.
fn run_scrub_loop<I, F>(
    targets_us: &[i64],
    interval: Duration,
    no_interrupt: bool,
    on_interrupt: I,
    mut seek_and_read_first_video: F,
) -> Result<ScrubOutcome, String>
where
    I: Fn() + Send + 'static,
    F: FnMut(i64) -> Result<Option<i64>, DemuxStepErr>,
{
    if targets_us.is_empty() {
        return Err("scrub requires at least one target".into());
    }
    let slot = Arc::new(SeekSlot::new());
    let final_gen = targets_us.len() as u64;
    let final_post_time = Arc::new(std::sync::Mutex::new(None::<Instant>));

    let poster_slot = Arc::clone(&slot);
    let poster_targets = targets_us.to_vec();
    let poster_final_time = Arc::clone(&final_post_time);
    let poster = std::thread::spawn(move || {
        for (i, &target_us) in poster_targets.iter().enumerate() {
            if i > 0 && !interval.is_zero() {
                std::thread::sleep(interval);
            }
            // Interrupt before posting: the demux thread takes a target only after its post,
            // so this interrupt can never land after that target's `rearm()` and fail it.
            if !no_interrupt {
                on_interrupt();
            }
            let generation = poster_slot.post(target_us);
            if generation == final_gen {
                *poster_final_time
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
            }
        }
    });

    let mut seeks_started = 0u64;
    let mut seeks_interrupted = 0u64;
    let mut landing_pts = None;
    let mut landed_final_at = None;

    loop {
        let Some((generation, target_us)) = slot.take() else {
            if landed_final_at.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };

        seeks_started += 1;
        let pts = match seek_and_read_first_video(target_us) {
            Ok(pts) => pts,
            Err(DemuxStepErr::Interrupted) => {
                seeks_interrupted += 1;
                continue;
            }
            Err(DemuxStepErr::Other(msg)) => {
                let _ = poster.join();
                return Err(msg);
            }
        };

        if !slot.is_current(generation) {
            // Stale completion: drop and loop to take() the newest target.
            continue;
        }
        landing_pts = pts;
        if generation == final_gen {
            landed_final_at = Some(Instant::now());
            break;
        }
    }

    let _ = poster.join();
    let t_post = final_post_time
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .unwrap_or_else(Instant::now);
    let t_land = landed_final_at.unwrap_or_else(Instant::now);

    Ok(ScrubOutcome {
        final_input_to_first_video: t_land.saturating_duration_since(t_post),
        seeks_started,
        seeks_interrupted,
        landing_pts,
    })
}

/// Scrub run: post a sequence of seek targets at a fixed interval and measure final-input-to-first-video-packet.
pub fn scrub(s: &Settings, c: &Common) -> Result<Object, String> {
    let mut rec = c.record("engine", s);
    let srv =
        Server::serve(&s.file, s.net, c.format == "hls").map_err(|e| format!("server: {e}"))?;
    let alloc = CountingAllocator::default();
    let hls = c.format == "hls";
    let counters = SharedCounters::default();
    let segments_opened = Arc::new(AtomicU64::new(0));
    let segments_prefetched = Arc::new(AtomicU64::new(0));
    let interrupter = huitzil_transport_http::Interrupter::new();
    let mut playlist_bytes: Option<u64> = None;

    let t0 = Instant::now();
    let mut demux = if hls {
        let (d, plen) = open_hls(
            &srv,
            s,
            alloc.clone(),
            counters.clone(),
            Arc::clone(&segments_opened),
            Arc::clone(&segments_prefetched),
            Some(interrupter.clone()),
        )?;
        playlist_bytes = Some(plen);
        d
    } else {
        let src = BenchSource::open_target(
            srv.addr(),
            srv.url_path(),
            &srv.url(),
            s,
            counters.clone(),
            None,
            None,
            Some(interrupter.clone()),
            None,
        )?;
        BenchDemuxer::open(&c.format, src, alloc.clone(), Limits::default())?
    };
    let open_time = t0.elapsed();
    let open_counts = srv.counts();
    let (warmup_stats, scrub_base_counts) =
        warmup_demux(&mut demux, &alloc, &srv, s.warmup_keyframes, open_counts)?;
    let video_track = demux
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .map(|t| t.id);

    let targets_us: Vec<i64> = s
        .scrub_targets_s
        .iter()
        .map(|&secs| {
            i64::try_from(secs)
                .unwrap_or(i64::MAX / 1_000_000)
                .saturating_mul(1_000_000)
        })
        .collect();

    let intr_for_poster = interrupter.clone();
    let intr_for_demux = interrupter.clone();
    let outcome = run_scrub_loop(
        &targets_us,
        s.scrub_interval,
        s.no_interrupt,
        move || intr_for_poster.interrupt(),
        |target_us| {
            intr_for_demux.rearm();
            demux.seek_interruptible(target_us)?;
            while let Some(p) = demux.read_packet_interruptible()? {
                alloc.release(p.data.len());
                if video_track.is_none_or(|id| p.track_id == id) {
                    return Ok(p.pts);
                }
            }
            Ok(None)
        },
    )?;

    drop(demux);
    let total = srv.counts();
    let interrupted_bytes = counters.interrupted_bytes.load(Ordering::Relaxed);

    rec.set("open_ms", ms(open_time))
        .set("open_requests", open_counts.requests)
        .set("open_bytes", open_counts.bytes);
    record_warmup(&mut rec, warmup_stats);
    rec.set("targets_posted", targets_us.len())
        .set("interval_ms", ms(s.scrub_interval))
        .set("no_interrupt", s.no_interrupt)
        .set(
            "final_input_to_first_video_ms",
            ms(outcome.final_input_to_first_video),
        )
        .set("seeks_started", outcome.seeks_started)
        .set("seeks_interrupted", outcome.seeks_interrupted)
        .set("total_bytes", total.bytes)
        .set(
            "scrub_bytes",
            total.bytes.saturating_sub(scrub_base_counts.bytes),
        )
        .set("interrupted_bytes", interrupted_bytes)
        .set("total_requests", total.requests)
        .set("total_connections", total.connections)
        .set("landing_pts", outcome.landing_pts);
    if hls {
        rec.set("segments_opened", segments_opened.load(Ordering::Relaxed))
            .set(
                "segments_prefetched",
                segments_prefetched.load(Ordering::Relaxed),
            )
            .set("playlist_bytes", playlist_bytes);
    }
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::NetConfig;
    use crate::server::tests::fixture;

    fn settings(mode: Mode) -> Settings {
        Settings {
            format: None,
            bin: None,
            label: None,
            runs: 5,
            resume: vec![],
            fail_on_diff: false,
            payload: false,
            max_diffs: 10,
            file: fixture(),
            net: NetConfig {
                mode,
                rtt: Duration::ZERO,
                connect_rtt: false,
                trace_requests: false,
                rate_bps: None,
            },
            client: ClientKind::Simple,
            block: 4096,
            open_tail_bytes: 0,
            target_s: 300,
            targets: vec![300],
            settle: Duration::ZERO,
            warmup_keyframes: 0,
            immediate: false,
            start_hint: false,
            seek_tolerance_us: None,
            capi: false,
            scrub_targets_s: vec![60, 300, 120, 500, 90],
            scrub_interval: Duration::from_millis(150),
            no_interrupt: false,
            out: None,
        }
    }

    #[test]
    fn scrub_loop_coalesces_and_interrupts() {
        use std::sync::atomic::AtomicBool;

        let interrupted_flag = Arc::new(AtomicBool::new(false));
        let intr_for_poster = Arc::clone(&interrupted_flag);
        let targets = [10_000_000, 20_000_000, 30_000_000];

        let outcome = run_scrub_loop(
            &targets,
            Duration::from_millis(15),
            false,
            move || intr_for_poster.store(true, Ordering::Release),
            |t| {
                if t != 30_000_000 {
                    // Simulate a slow seek that gets interrupted by the next post.
                    for _ in 0..30 {
                        if interrupted_flag.swap(false, Ordering::AcqRel) {
                            return Err(DemuxStepErr::Interrupted);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                Ok(Some(t))
            },
        )
        .expect("scrub loop");

        assert_eq!(outcome.landing_pts, Some(30_000_000));
        assert!(outcome.seeks_started >= 1);
    }

    #[test]
    fn warmup_read_stops_after_n_target_track_keyframes() {
        let make_pkt = |track_id: u32, keyframe: bool| Packet {
            side_data: Vec::new(),
            track_id,
            pts: Some(0),
            dts: Some(0),
            duration: 0,
            keyframe,
            pos: 0,
            data: HeapAllocator.alloc(4).unwrap(),
            trim_start_samples: 0,
            trim_end_samples: 0,
        };
        let mut seq = vec![
            make_pkt(2, true),  // audio keyframe (ignored)
            make_pkt(1, true),  // video kf #1
            make_pkt(1, false), // video non-kf
            make_pkt(2, true),  // audio keyframe (ignored)
            make_pkt(1, true),  // video kf #2 -> stop here (5 packets read)
            make_pkt(1, true),  // video kf #3 (not read)
        ]
        .into_iter();
        let packets = warmup_read(2, Some(1), || Ok(seq.next())).unwrap();
        assert_eq!(packets, 5);
        assert_eq!(seq.count(), 1);
    }

    #[test]
    fn fixture_id_is_base_name_and_other_files_are_hashed() {
        assert_eq!(input_id(&fixture()).unwrap(), "tiny_h264_aac.mp4");
        let dir = std::env::temp_dir().join(format!("huitzil-bench-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("Some Title.mp4");
        std::fs::write(&p, b"abc").unwrap();
        let id = input_id(&p).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(id, "ba7816bf8f01");
    }

    #[test]
    fn transport_records_open_tail() {
        let mut s = settings(Mode::Ranged);
        s.client = ClientKind::Transport;
        s.open_tail_bytes = 128 * 1024;
        let rec = Common::collect(&s).unwrap().record("engine", &s);
        assert_eq!(rec.get("open_tail_bytes"), Some(&Value::Int(131072)));
    }

    #[test]
    fn seek_records_open_plus_seek_without_an_implicit_probe() {
        let mut s = settings(Mode::Ranged);
        s.target_s = 0;
        s.settle = Duration::from_millis(1);
        let rec = seek(&s, &Common::collect(&s).unwrap()).unwrap();
        assert_eq!(rec.get("settle_ms"), Some(&Value::Float(1.0)));
        assert!(rec.get("ffprobe_open_seek_ms").is_none());
        let elapsed = |key| match rec.get(key) {
            Some(Value::Float(v)) => *v,
            _ => panic!("missing {key}"),
        };
        assert!((elapsed("open_seek_ms") - elapsed("open_ms") - elapsed("seek_ms")).abs() < 0.001);
        assert!(elapsed("open_first_video_ms") >= elapsed("open_ms"));
    }

    #[test]
    fn hls_resume_records_packet_clock_landing() {
        let mut s = settings(Mode::Ranged);
        s.file = "../huitzil-hls/tests/fixtures/ts_vod/index.m3u8".into();
        s.format = Some("hls".into());
        s.target_s = 3;
        s.immediate = true;
        let common = Common::collect(&s).unwrap();
        let ordinary = seek(&s, &common).unwrap();
        assert_eq!(ordinary.get("seek_tolerance_ms"), Some(&Value::Float(0.0)));
        s.seek_tolerance_us = Some(1_500_000);
        s.start_hint = true;
        let hinted = seek(&s, &common).unwrap();
        assert_eq!(hinted.get("seek_tolerance_ms"), Some(&Value::Float(1500.0)));
        assert_eq!(ordinary.get("landed_us"), hinted.get("landed_us"));
        assert_eq!(hinted.get("seek_requests"), Some(&Value::Int(0)));
        assert!(matches!(hinted.get("landed_us"),Some(Value::Int(t)) if *t > 3_000_000));
        s.immediate = false;
        assert_eq!(start_hint(&s), Some(0));
    }

    #[test]
    fn immediate_seek_reads_no_packet_first() {
        let mut s = settings(Mode::Ranged);
        s.target_s = 0;
        let common = Common::collect(&s).unwrap();
        let primed = seek(&s, &common).unwrap();
        assert!(primed.get("start_hint").is_some());
        s.seek_tolerance_us = Some(0);
        assert!(seek(&s, &common).is_err());
        s.seek_tolerance_us = None;
        s.immediate = true;
        let immediate = seek(&s, &common).unwrap();
        assert!(primed.get("open_first_video_ms").is_some());
        assert!(immediate.get("open_first_video_ms").is_none());
        assert_eq!(
            primed.get("first_video_pts"),
            immediate.get("first_video_pts")
        );
    }

    #[test]
    fn engine_reads_fixture_in_both_modes() {
        for mode in [Mode::Ranged, Mode::Forward] {
            let s = settings(mode);
            let c = Common::collect(&s).unwrap();
            let rec = engine(&s, &c).unwrap();
            assert_eq!(rec.get("error"), Some(&Value::Null), "{}", rec.to_line());
            assert_eq!(rec.get("tracks"), Some(&Value::Int(2)));
            let Some(Value::Int(p)) = rec.get("packets") else {
                panic!("no packets: {}", rec.to_line());
            };
            assert!(*p > 0);
            let Some(Value::Int(peak)) = rec.get("peak_packet_bytes") else {
                panic!()
            };
            assert!(*peak > 0);
            if mode == Mode::Forward {
                assert_eq!(rec.get("total_requests"), Some(&Value::Int(1)));
            }
        }
    }
}

#[cfg(feature = "capi")]
pub mod capi;
pub mod local;
pub mod parity;
