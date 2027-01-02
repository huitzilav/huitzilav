// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! Reference HTTP [`ByteSource`] transport.
//!
//! Supports ranged block caching with LRU eviction, coalesced misses, background
//! prefetch, `Sequential` streaming with reconnect and idle close, `IndexAt` pinning,
//! retry with backoff/jitter, auth refresh, `If-Range` validators, and forward-only
//! progressive streams.

// Fuzz builds only use the parser.
#[cfg(any(feature = "http3", feature = "fuzzing", test))]
#[cfg_attr(not(feature = "http3"), allow(dead_code))]
mod alternatives;
mod cache;
#[cfg(feature = "tls")]
mod certificates;
mod dial;
#[cfg(feature = "http2")]
mod flow;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz_api;
mod gather;
#[cfg(feature = "http2")]
mod h2;
#[cfg(feature = "http3")]
mod h3;
mod http;
mod idle;
mod login;
#[cfg(any(debug_assertions, feature = "outage"))]
mod outage;
mod own;
mod parking;
mod part;
mod probe;
mod redirect;
mod retry;
mod sequential;
mod shared;
pub use part::HttpPart;
mod stream;
#[cfg(feature = "tls")]
mod tls_record;
pub use shared::{ReaderView, SharedReader};
mod spare;
mod turn;
pub use spare::SpareConnections;
pub use turn::ConnectionTurn;

use std::fmt;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use huitzil_core::{ByteSource, IoError, TransportHint};

use crate::cache::BlockCache;
use crate::http::{
    AuthCoordinator, CancelInner, HttpFailure, InterruptInner, StatsInner, Validator, build_agent,
    get_with_retry, parse_content_range,
};
use crate::sequential::Handoff;
use crate::stream::StreamReader;

/// Categorised transport error observable through [`TransportMonitor::last_error`] (HTTP-D19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpErrorKind {
    /// HTTP 401 after the single auth refresh attempt (or with no [`AuthProvider`]).
    Unauthorized,
    /// Other non-retryable HTTP status returned by a shared file request.
    Status(u16),
    /// The response lacks a usable file length.
    NoLength,
    /// Invalid file configuration, reader state or buffer.
    InvalidInput,
    /// HTTP 403 Forbidden.
    Forbidden,
    /// HTTP 404 Not Found.
    NotFound,
    /// HTTP 410 Gone (session ended).
    Gone,
    /// HTTP 416 Range Not Satisfiable.
    RangeNotSatisfiable,
    /// Entity validator (`ETag` / `Last-Modified` via `If-Range`) indicated the source changed mid-play.
    SourceChanged,
    /// HTTP 206 `Content-Range` started at a different byte offset than requested (HTTP-D31).
    UnexpectedRange,
    /// Response body ended before `Content-Length`/`Content-Range` or without a terminating chunk.
    Truncated { at: u64 },
    /// A forward-only stream dropped and cannot resume; the host must reopen.
    StreamLost { at: u64 },
    /// Transient retries were exhausted.
    RetryExhausted { last_status: Option<u16> },
    /// TLS handshake or certificate verification error.
    Tls,
    /// Cancelled via [`CancelHandle::cancel`].
    Aborted,
    /// A shared cursor was interrupted.
    Interrupted,
}

impl std::fmt::Display for HttpErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("HTTP 401 unauthorized"),
            Self::Status(code) => write!(f, "HTTP {code}"),
            Self::NoLength => f.write_str("missing file length"),
            Self::InvalidInput => f.write_str("invalid input"),
            Self::Forbidden => f.write_str("HTTP 403 forbidden"),
            Self::NotFound => f.write_str("HTTP 404 not found"),
            Self::Gone => f.write_str("HTTP 410 gone"),
            Self::RangeNotSatisfiable => f.write_str("HTTP 416 range not satisfiable"),
            Self::SourceChanged => f.write_str("source changed"),
            Self::UnexpectedRange => f.write_str("unexpected range"),
            Self::Truncated { at } => write!(f, "response body truncated at byte {at}"),
            Self::StreamLost { at } => write!(f, "forward-only stream lost at byte {at}"),
            Self::RetryExhausted {
                last_status: Some(code),
            } => write!(f, "HTTP {code} retries exhausted"),
            Self::RetryExhausted { last_status: None } => f.write_str("HTTP retries exhausted"),
            Self::Tls => f.write_str("TLS error"),
            Self::Interrupted => f.write_str("interrupted"),
            Self::Aborted => f.write_str("aborted"),
        }
    }
}

impl std::error::Error for HttpErrorKind {}

/// Host-supplied authentication header provider with single-flight refresh on 401 (HTTP-D22).
pub trait AuthProvider: Send + Sync {
    /// Returns origin headers (HTTP-D50), merged after [`HttpConfig::headers`].
    /// Header values are never logged or included in errors.
    fn headers(&self) -> Vec<(String, String)>;
    /// Called once on an origin HTTP 401. Returns `true` if fresh credentials are now available.
    fn refresh(&self) -> bool;
}

/// Retry configuration for transient HTTP and network failures (HTTP-D12, HTTP-D24).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Attempts per failure window. Zero (default) means no attempt limit.
    pub max_attempts: u32,
    /// Initial exponential backoff delay in milliseconds. Default: 250 ms.
    pub backoff_base_ms: u64,
    /// Maximum backoff delay in milliseconds. Default: 4,000 ms.
    pub backoff_cap_ms: u64,
    /// Maximum total wall-clock time spent without progress in milliseconds. Default: 120,000 ms.
    /// The three windows below lie within it, and each counts from the first failure of its kind in
    /// a row (HTTP-D112).
    pub total_window_ms: u64,
    /// Bytes received across retries before resetting the retry window. Default: 64 KiB.
    pub progress_reset_bytes: u64,
    /// Optional tighter window (ms) for 5xx origin errors (other than 503) and initial-open
    /// transport failures before any bytes have been delivered. `None` uses `total_window_ms`.
    pub origin_error_window_ms: Option<u64>,
    /// Optional window (ms) for rate-limit / overload answers (HTTP 429, 503, 509).
    /// `None` uses `total_window_ms`.
    pub throttle_window_ms: Option<u64>,
    /// Optional window (ms) for mid-stream transport link-loss errors after bytes have already
    /// been delivered. `None` uses `total_window_ms`.
    pub mid_stream_window_ms: Option<u64>,
}

impl RetryPolicy {
    /// Preset for live streams: fast failover on dead origins (12 s), longer tolerance for
    /// mid-stream network handovers (28 s), and patient backoff on 429/503 throttling (60 s).
    #[must_use]
    pub const fn live() -> Self {
        Self {
            max_attempts: 0,
            backoff_base_ms: 250,
            backoff_cap_ms: 4_000,
            total_window_ms: 60_000,
            progress_reset_bytes: 64 * 1024,
            origin_error_window_ms: Some(12_000),
            throttle_window_ms: Some(60_000),
            mid_stream_window_ms: Some(28_000),
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 0,
            backoff_base_ms: 250,
            backoff_cap_ms: 4_000,
            total_window_ms: 120_000,
            progress_reset_bytes: 64 * 1024,
            origin_error_window_ms: None,
            throttle_window_ms: None,
            mid_stream_window_ms: None,
        }
    }
}

/// Root certificate source for HTTPS connections (used when the `tls` feature is enabled).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TlsRoots {
    /// Use the bundled Mozilla/WebPKI root certificates (`webpki-roots`).
    #[default]
    WebPki,
    /// Use host-supplied DER-encoded X.509 root certificates (e.g. a self-hosted CA).
    Custom(Vec<Vec<u8>>),
}

/// Asked only when the configured roots reject a server's certificates.
/// Runs on the connecting thread and may block.
pub trait CertificateCheck: Send + Sync {
    /// `chain` holds the DER certificates as the server sent them, its own first.
    fn accept(&self, host: &str, chain: &[&[u8]]) -> bool;
}
impl fmt::Debug for dyn CertificateCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CertificateCheck")
    }
}
impl PartialEq for dyn CertificateCheck {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for dyn CertificateCheck {}

/// Client-level configuration for [`HttpClient`] (HTTP-D29).
///
/// Settings here apply to the shared connection pool, TLS verification, and socket timeouts
/// for every [`HttpSource`] opened with [`HttpSource::open_with_client`]. Per-source settings
/// (URL, headers, auth, cache sizes, retry policy, idle close) live in [`HttpConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpClientConfig {
    /// Root certificates for HTTPS. Default: [`TlsRoots::WebPki`].
    pub tls_roots: TlsRoots,
    /// Optional fallback verification for direct HTTPS (HTTP-D67). The host
    /// must check the name and certificate chain. Shared clients use their own setting.
    pub certificate_check: Option<Arc<dyn CertificateCheck>>,
    /// TCP/TLS connect timeout in milliseconds. Default: 10,000 ms.
    pub connect_timeout_ms: u32,
    /// Response header timeout in milliseconds; also the per-read limit when `stall_timeout_ms` is 0. Default: 30,000 ms.
    pub read_timeout_ms: u32,
    /// Maximum duration in milliseconds one socket read may wait without data (HTTP-D27); it never limits a whole body. Default: 20,000 ms.
    pub stall_timeout_ms: u32,
    /// Maximum total idle connections kept in the pool across all hosts. Default: 16.
    pub max_idle_connections: usize,
    /// Maximum idle connections kept per host. Default: 4 (covers 2 fetch threads + 1 Sequential stream + 1 prefetched HLS segment).
    pub max_idle_connections_per_host: usize,
    /// Maximum time in milliseconds an idle connection may stay in the pool before being retired. Default: 45,000 ms (below 60 s proxy idle closes).
    pub max_idle_age_ms: u64,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            tls_roots: TlsRoots::WebPki,
            certificate_check: None,
            connect_timeout_ms: 10_000,
            read_timeout_ms: 30_000,
            stall_timeout_ms: 20_000,
            max_idle_connections: 16,
            max_idle_connections_per_host: 4,
            max_idle_age_ms: 45_000,
        }
    }
}

/// A server that offers HTTP/3 (HTTP-D84). An app can store these and hand them back at its next start.
#[derive(Clone, PartialEq, Eq)]
pub struct Http3Server {
    pub host: String,
    pub port: u16,
    pub http3_port: u16,
    pub until: std::time::SystemTime,
    pub persist: bool,
    /// How long the last successful handshake took.
    pub handshake: std::time::Duration,
    /// What films over TCP reached, or else the segments of a list, in bytes per second. HTTP/3 is compared with that.
    pub tcp_speed: Option<u64>,
    /// So many films in a row were clearly slower over HTTP/3. Also 1 if segments of a list were, or if
    /// HTTP/3 has rested.
    pub slower_films: u8,
    /// They were, so HTTP/3 isn't used there until then.
    pub rests_until: Option<std::time::SystemTime>,
}

impl fmt::Debug for Http3Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Http3Server")
            .field("until", &self.until)
            .field("persist", &self.persist)
            .field("handshake", &self.handshake)
            .field("tcp_speed", &self.tcp_speed)
            .field("slower_films", &self.slower_films)
            .field("rests_until", &self.rests_until)
            .finish_non_exhaustive()
    }
}

/// Host-owned, shareable HTTP client holding a connection pool (HTTP-D17, HTTP-D29).
///
/// Cloning is cheap and shares the underlying connection pool. Pass a reference to
/// [`HttpSource::open_with_client`] so multiple sources (such as HLS segments or remux
/// reopens) reuse keep-alive TCP/TLS connections while keeping per-source cancellation,
/// stats, headers, and authentication isolated.
#[derive(Clone)]
pub struct HttpClient {
    history: Arc<own::History>,
    network: Arc<Network>,
    idle: Arc<own::Idle>,
    #[cfg(feature = "http2")]
    sessions: Arc<own::Sessions>,
    #[cfg(feature = "http2")]
    mux: Arc<part::mux::MuxPool>,
    #[cfg(feature = "http3")]
    alternatives: Arc<alternatives::Alternatives>,
    config: Arc<HttpClientConfig>,
    agent: ureq::Agent,
    /// Where `agent` keeps its idle connections.
    #[cfg(feature = "http2")]
    http1: Arc<idle::Store>,
}

#[derive(Default)]
struct Network {
    config: Arc<HttpClientConfig>,
    dialer: dial::Dialer,
    #[cfg(feature = "tls")]
    accepted: certificates::Cache,
    #[cfg(feature = "tls")]
    own_tls: std::sync::OnceLock<Option<Arc<rustls::ClientConfig>>>,
    #[cfg(feature = "http2")]
    h2_tls: std::sync::OnceLock<Option<Arc<rustls::ClientConfig>>>,
    #[cfg(feature = "http3")]
    h3_tls: std::sync::OnceLock<Option<Arc<rustls::ClientConfig>>>,
}
impl Network {
    fn new(cfg: &HttpClientConfig) -> Arc<Self> {
        Arc::new(Self {
            config: Arc::new(cfg.clone()),
            ..Default::default()
        })
    }
}
impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient").finish_non_exhaustive()
    }
}

impl HttpClient {
    /// Confirmed HTTP/3 servers, most recently used first. Empty without the http3 feature.
    pub fn http3_servers(&self) -> Vec<Http3Server> {
        #[cfg(feature = "http3")]
        return self.alternatives.export(std::time::SystemTime::now());
        #[cfg(not(feature = "http3"))]
        Vec::new()
    }

    /// Restore saved servers at startup. Without the http3 feature this does nothing.
    pub fn restore_http3_servers(&self, servers: Vec<Http3Server>) {
        #[cfg(feature = "http3")]
        self.alternatives
            .restore(servers, std::time::SystemTime::now());
        #[cfg(not(feature = "http3"))]
        let _ = servers;
    }

    /// The device is on another network now. Connections kept for the next film are dead there, and
    /// what was found out about HTTP/3 may not hold any more (HTTP-D84). A film under way notices by
    /// itself (HTTP-D70).
    pub fn network_changed(&self) {
        self.idle.clear();
        #[cfg(feature = "http2")]
        {
            self.sessions.clear();
            self.mux.clear();
        }
        #[cfg(feature = "http3")]
        self.alternatives.network_changed();
    }

    /// Builds a new host-owned HTTP client with the given client-level configuration.
    pub fn new(cfg: &HttpClientConfig) -> Result<Self, IoError> {
        let network = Network::new(cfg);
        let http1 = Arc::new(idle::Store::new(cfg));
        let agent = http::agent_for(network.clone(), None, http1.clone())?;
        Ok(Self {
            agent,
            config: network.config.clone(),
            #[cfg(feature = "http2")]
            http1,
            network,
            history: Default::default(),
            idle: Arc::new(idle::Store::new(cfg)),
            #[cfg(feature = "http2")]
            sessions: Arc::new(idle::Store::new(cfg)),
            #[cfg(feature = "http2")]
            mux: Default::default(),
            #[cfg(feature = "http3")]
            alternatives: Default::default(),
        })
    }
}

/// Configuration for [`HttpSource`].
///
/// When opening via [`HttpSource::open`], all fields are used. When opening via
/// [`HttpSource::open_with_client`], client-level fields (`tls_roots`, `certificate_check`, `connect_timeout_ms`,
/// `read_timeout_ms`, `stall_timeout_ms`) are ignored in favour of the [`HttpClientConfig`]
/// used to build the [`HttpClient`].
#[derive(Clone)]
pub struct HttpConfig {
    /// Use dedicated adaptive range connections for SharedReader only.
    pub own_connections: bool,
    /// Offer HTTP/2 for direct HTTPS files with own_connections (HTTP-D64).
    /// Off by default. Without the http2 feature this has no effect.
    pub http2: bool,
    /// Use HTTP/3 on servers that offer it, if UDP gets through (HTTP-D83 to D85). Needs `http2`.
    /// Off by default. Without the http3 feature this has no effect.
    pub http3: bool,
    /// What the app knows about where the film will play from. With `own_connections`, this decides
    /// which parts of the file come first.
    pub plays_from: PlaysFrom,
    pub url: String,
    /// Extra origin headers (HTTP-D50). Only User-Agent follows cross-origin redirects.
    /// Never logged or included in errors or diagnostics.
    pub headers: Vec<(String, String)>,
    /// Optional dynamic authentication provider with single-flight 401 refresh (HTTP-D22).
    pub auth: Option<Arc<dyn AuthProvider>>,
    /// Root certificates for HTTPS. Default: [`TlsRoots::WebPki`].
    /// Ignored by [`HttpSource::open_with_client`] (taken from [`HttpClientConfig`]).
    pub tls_roots: TlsRoots,
    /// Optional fallback verification for direct HTTPS (HTTP-D67). The host
    /// must check the name and certificate chain. Shared clients use their own setting.
    pub certificate_check: Option<Arc<dyn CertificateCheck>>,
    /// Aligned block size for ranged mode. Default: 1 MiB.
    pub block_size: u32,
    /// Size of the initial `Mode::Auto` open probe read in bytes. Default: 64 KiB.
    pub open_probe_bytes: u32,
    /// Fetch a suffix alongside an extended Auto probe (HTTP-D46). Set to 128 KiB
    /// when a seek immediately follows open. Default 0 (off), capped at 1 MiB.
    pub open_tail_bytes: u32,
    /// Keep a bounded probe response for adjacent reads (HTTP-D41). On by default.
    pub reuse_open_response: bool,
    /// Infer Sequential from 256 KiB of forward reads or a distant resume (HTTP-D48). Off by default.
    pub auto_sequential: bool,
    /// Try to pool a spare beside an extended probe and after stream starts or jumps
    /// (HTTP-D43). With `own_connections`, ask for the end of the file together with its start.
    /// Enabled by default.
    pub warm_open_connection: bool,
    /// Target demand unit during ranged open (HTTP-D36). Default 64 KiB.
    /// Bounded urgent hints can use smaller cache granules (HTTP-D45).
    /// Rounded up to divide a block into at most 64 equal pieces.
    pub open_granule_bytes: u32,
    /// Number of blocks in the LRU cache. Default: 32 (32 MiB at 1 MiB blocks).
    pub cache_blocks: u32,
    /// Speculative prefetch blocks queued after a cache miss. Default: 4.
    pub prefetch_blocks: u32,
    /// Maximum blocks queued by `WillRead` or `SeekTarget`. Default: 16.
    pub max_prefetch_blocks: u32,
    /// Background fetch worker threads for ranged mode. Default: 2.
    pub fetch_threads: u32,
    /// Total workers for demand and urgent hints, including fetch_threads.
    /// Defaults to 6. Values below fetch_threads use the base worker count.
    pub urgent_fetch_threads: u32,
    /// Read-ahead buffer bound in `Sequential` and `Progressive` modes. Default: 16 MiB.
    pub stream_buffer: u32,
    /// With `own_connections`: how much of what was read already stays in memory for a skip back,
    /// beside the `stream_buffer`. From 1 to 16 MiB. Default: 16 MiB. Less saves memory on a small
    /// device, but a skip back beyond it loads the film again (HTTP-D115).
    pub history_bytes: u32,
    /// TCP/TLS connect timeout in milliseconds. Default: 10,000 ms.
    /// Ignored by [`HttpSource::open_with_client`] (taken from [`HttpClientConfig`]).
    pub connect_timeout_ms: u32,
    /// Response header timeout in milliseconds; also the per-read limit when `stall_timeout_ms` is 0. Default: 30,000 ms.
    /// Ignored by [`HttpSource::open_with_client`] (taken from [`HttpClientConfig`]).
    pub read_timeout_ms: u32,
    /// Idle duration in milliseconds before closing a paused `Sequential` or open response (HTTP-D25/D41). Default: 20,000 ms.
    pub idle_close_ms: u32,
    /// Maximum duration in milliseconds one socket read may wait without data (HTTP-D27); it never limits a whole body. Default: 20,000 ms.
    /// Ignored by [`HttpSource::open_with_client`] (taken from [`HttpClientConfig`]).
    pub stall_timeout_ms: u32,
    /// Retry policy for transient failures.
    pub retry: RetryPolicy,
    /// HTTP-D53: override retry limits during the initial GET.
    pub open_retry: Option<RetryPolicy>,
    /// Optional shared interrupter for cancelling obsolete in-flight reads without poisoning
    /// the source (HTTP-D30). When `None`, each [`HttpSource`] creates its own private one.
    pub interrupter: Option<Interrupter>,
    /// HTTP CONNECT proxy URL. Default: `None` (direct, ignoring the environment).
    /// A proxied source uses a separate pool even with [`HttpSource::open_with_client`].
    pub proxy: Option<String>,
    /// Whether this request or one that starts with it gets the open connection (HTTP-D105).
    /// Only for [`HttpSource`]. Default: `None`, the quicker thread gets it.
    pub turn: Option<ConnectionTurn>,
}

/// Where a film will play from, for [`HttpConfig::plays_from`]. The wrong one costs time, nothing else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaysFrom {
    /// From its start, or the app doesn't know.
    #[default]
    Start,
    /// From somewhere in the middle, and it is an MP4 (HTTP-D101).
    Middle,
    /// From somewhere in the middle, and its index is at the end of the file, as usual in Matroska
    /// (HTTP-D100).
    MiddleIndexAtEnd,
}

impl fmt::Debug for HttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // HTTP-D16: never print header values or auth credentials.
        f.debug_struct("HttpConfig")
            .field("headers_count", &self.headers.len())
            .field("has_auth", &self.auth.is_some())
            .field("tls_roots", &self.tls_roots)
            .field("block_size", &self.block_size)
            .field("plays_from", &self.plays_from)
            .field("warm_open_connection", &self.warm_open_connection)
            .field("reuse_open_response", &self.reuse_open_response)
            .field("open_tail_bytes", &self.open_tail_bytes)
            .field("open_probe_bytes", &self.open_probe_bytes)
            .field("open_granule_bytes", &self.open_granule_bytes)
            .field("cache_blocks", &self.cache_blocks)
            .field("prefetch_blocks", &self.prefetch_blocks)
            .field("max_prefetch_blocks", &self.max_prefetch_blocks)
            .field("fetch_threads", &self.fetch_threads)
            .field("urgent_fetch_threads", &self.urgent_fetch_threads)
            .field("stream_buffer", &self.stream_buffer)
            .field("history_bytes", &self.history_bytes)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("read_timeout_ms", &self.read_timeout_ms)
            .field("idle_close_ms", &self.idle_close_ms)
            .field("stall_timeout_ms", &self.stall_timeout_ms)
            .field("auto_sequential", &self.auto_sequential)
            .field("retry", &self.retry)
            .field("has_interrupter", &self.interrupter.is_some())
            .field("has_proxy", &self.proxy.is_some())
            .field("turn", &self.turn)
            .finish()
    }
}

impl HttpConfig {
    /// Creates an [`HttpConfig`] with default settings for `url`.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            own_connections: false,
            http2: false,
            http3: false,
            plays_from: PlaysFrom::Start,
            headers: Vec::new(),
            auth: None,
            tls_roots: TlsRoots::WebPki,
            certificate_check: None,
            block_size: 1024 * 1024,
            reuse_open_response: true,
            auto_sequential: false,
            warm_open_connection: true,
            open_tail_bytes: 0,
            open_probe_bytes: 64 * 1024,
            open_granule_bytes: 64 * 1024,
            cache_blocks: 32,
            prefetch_blocks: 4,
            max_prefetch_blocks: 16,
            fetch_threads: 2,
            urgent_fetch_threads: 6,
            stream_buffer: 16 * 1024 * 1024,
            history_bytes: 16 * 1024 * 1024,
            connect_timeout_ms: 10_000,
            read_timeout_ms: 30_000,
            idle_close_ms: 20_000,
            stall_timeout_ms: 20_000,
            retry: RetryPolicy::default(),
            open_retry: None,
            interrupter: None,
            proxy: None,
            turn: None,
        }
    }
}

/// Opening mode for [`HttpSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Use Range requests; fall back to Progressive if the server ignores Range.
    Auto,
    /// Forward-only: one GET, read in order (e.g. a live remux).
    Progressive,
}

/// Cheap clonable handle to interrupt reads on one or more [`HttpSource`]s without
/// poisoning them (HTTP-D30).
///
/// Unlike [`CancelHandle`], calling [`Interrupter::interrupt`] is non-permanent: it makes
/// every in-progress and subsequent `read_at` return [`IoError::Interrupted`] until the
/// demux thread acknowledges it with [`Interrupter::rearm`], after which reads run normally
/// and `aborted()` remains `false`. A single `Interrupter` can be passed via
/// [`HttpConfig::interrupter`] to share across multiple sources (such as HLS segments);
/// sources sharing an interrupter inherit its current pending-interrupt state.
#[derive(Clone)]
pub struct Interrupter {
    inner: Arc<InterruptInner>,
}

impl Default for Interrupter {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Interrupter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interrupter").finish_non_exhaustive()
    }
}

impl Interrupter {
    /// Creates a new `Interrupter` in the armed (non-interrupted) state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(InterruptInner::new()),
        }
    }

    /// Marks this interrupter as interrupted, waking any blocked `read_at` calls and causing
    /// all reads on every [`HttpSource`] sharing it to return [`IoError::Interrupted`] until
    /// [`Interrupter::rearm`] is called (HTTP-D30).
    pub fn interrupt(&self) {
        self.inner.interrupt();
    }

    /// Acknowledges all interrupts posted up to this point so subsequent `read_at` calls run
    /// normally (HTTP-D30). Call this on the demux thread right after `SeekSlot::take()`,
    /// before starting the new `seek`.
    pub fn rearm(&self) {
        self.inner.rearm();
    }
}

/// Cheap clonable handle to cancel an [`HttpSource`].
#[derive(Clone)]
pub struct CancelHandle {
    inner: Arc<CancelInner>,
}

impl CancelHandle {
    /// Cancels all in-flight and future reads on the associated [`HttpSource`] (HTTP-D15).
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// Returns `true` if [`CancelHandle::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

/// Cheap clonable handle to observe [`HttpSource`] stats and last error while the demuxer
/// owns the source (HTTP-D19).
#[derive(Clone)]
pub struct TransportMonitor {
    inner: Arc<StatsInner>,
}

impl TransportMonitor {
    /// Returns a snapshot of the transport's runtime statistics.
    #[must_use]
    pub fn stats(&self) -> TransportStats {
        self.inner.snapshot()
    }

    /// Returns the most recent categorised transport error, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<HttpErrorKind> {
        self.inner.last_error()
    }
}

/// Runtime counters for an [`HttpSource`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportStats {
    /// Sum of active response body reads across connections (HTTP-D52).
    pub download_time: std::time::Duration,
    /// Demand reads that waited for data.
    pub waited_reads: u64,
    /// Total time those reads spent waiting.
    pub read_wait_time: std::time::Duration,
    /// Longest individual demand wait.
    pub longest_read_wait: std::time::Duration,
    /// All requests, including spare connection attempts.
    pub requests: u64,
    /// Background warmup requests included in `requests`.
    pub warmup_requests: u64,
    /// Warmup body bytes included in `bytes_received`.
    pub warmup_bytes: u64,
    pub bytes_received: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub retries: u64,
    pub reconnects: u64,
    pub cached_bytes: u64,
    /// Bytes in stream storage, including retained file history.
    pub buffered_bytes: u64,
    pub idle_closes: u64,
    /// Bytes received by fetches or streams that were cancelled/discarded due to an interrupt (HTTP-D30).
    pub interrupted_bytes: u64,
    /// What of `bytes_received` came over HTTP/3.
    #[cfg(feature = "http3")]
    pub http3_bytes: u64,
    /// UDP datagrams received by HTTP/3 sockets.
    #[cfg(feature = "http3")]
    pub udp_packets_received: u64,
    /// UDP datagrams sent by HTTP/3 sockets.
    #[cfg(feature = "http3")]
    pub udp_packets_sent: u64,
}
/// Of two files or parts together. The longest wait stays the longest of them.
impl std::ops::AddAssign for TransportStats {
    fn add_assign(&mut self, other: Self) {
        self.download_time += other.download_time;
        self.waited_reads += other.waited_reads;
        self.read_wait_time += other.read_wait_time;
        self.longest_read_wait = self.longest_read_wait.max(other.longest_read_wait);
        self.requests += other.requests;
        self.warmup_requests += other.warmup_requests;
        self.warmup_bytes += other.warmup_bytes;
        self.bytes_received += other.bytes_received;
        self.cache_hits += other.cache_hits;
        self.cache_misses += other.cache_misses;
        self.retries += other.retries;
        self.reconnects += other.reconnects;
        self.cached_bytes += other.cached_bytes;
        self.buffered_bytes += other.buffered_bytes;
        self.idle_closes += other.idle_closes;
        self.interrupted_bytes += other.interrupted_bytes;
        #[cfg(feature = "http3")]
        {
            self.http3_bytes += other.http3_bytes;
            self.udp_packets_received += other.udp_packets_received;
            self.udp_packets_sent += other.udp_packets_sent;
        }
    }
}

const SIDE_LIMIT: u64 = 1024 * 1024;

struct SequentialStream {
    parking: parking::Parking,
    side_bytes: u64,
    side_end: Option<u64>,
    reader: StreamReader,
    /// Offset where `Sequential` was requested; reads in `[handoff_start, stream_start)`
    /// are served from already-cached blocks without dropping the stream (HTTP-D28).
    handoff_start: u64,
    /// First offset fetched by `reader` (end of contiguous cached prefix at `handoff_start`).
    stream_start: u64,
    /// Interrupter generation when this sequential stream was started.
    started_at_gen: u64,
}

impl SequentialStream {
    fn wants_hint(&self, offset: u64, len: u64) -> bool {
        let buffered = self.reader.buffered_range();
        len <= SIDE_LIMIT
            && (offset < buffered.start
                || (offset - buffered.start > SIDE_LIMIT && offset >= buffered.end))
    }

    fn read_at(
        &mut self,
        cache: &BlockCache,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, IoError> {
        let pos = self.reader.buffered_range().start;
        let n = if (self.handoff_start..self.stream_start).contains(&offset) {
            cache.read_at(offset, buf)?
        } else if offset >= pos && offset - pos <= SIDE_LIMIT {
            self.reader.read_at(offset, buf)?
        } else {
            let n = cache.read_side(offset, buf)?;
            self.side_bytes = self.side_bytes.saturating_add(n as u64);
            return Ok(n);
        };
        self.side_bytes = 0;
        self.side_end = None;
        Ok(n)
    }
}

enum Backend {
    Ranged {
        agent: ureq::Agent,
        cfg: Arc<HttpConfig>,
        validator: Arc<Validator>,
        auth_coord: Arc<AuthCoordinator>,
        cache: BlockCache,
        sequential: Option<Box<SequentialStream>>,
        last_read_end: u64,
        run: sequential::Run,
    },
    Progressive {
        stream: StreamReader,
    },
    #[cfg(feature = "http2")]
    Multiplexed(part::mux::MuxReader),
}

/// Reference HTTP [`ByteSource`].
pub struct HttpSource {
    final_url: String,
    size: Option<u64>,
    seekable: bool,
    backend: Backend,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    interrupter: Arc<InterruptInner>,
}

impl HttpSource {
    /// Address of the opening response after redirects (HTTP-D103). May contain secrets.
    #[must_use]
    pub fn final_url(&self) -> &str {
        &self.final_url
    }

    /// Opens an HTTP source according to `cfg` and `mode` using a private [`HttpClient`]
    /// (HTTP-D01, HTTP-D02, HTTP-D03).
    pub fn open(cfg: HttpConfig, mode: Mode) -> Result<Self, IoError> {
        let client_cfg = HttpClientConfig {
            tls_roots: cfg.tls_roots.clone(),
            certificate_check: cfg.certificate_check.clone(),
            connect_timeout_ms: cfg.connect_timeout_ms,
            read_timeout_ms: cfg.read_timeout_ms,
            stall_timeout_ms: cfg.stall_timeout_ms,
            ..HttpClientConfig::default()
        };
        let agent = build_agent(&client_cfg, cfg.proxy.as_deref())?;
        Self::open_with_agent(
            agent,
            cfg,
            mode,
            Default::default(),
            Arc::new(CancelInner::new()),
        )
    }

    /// Opens an HTTP source sharing `client`'s connection pool (HTTP-D29).
    ///
    /// Client-level settings (`tls_roots`, `certificate_check`, `connect_timeout_ms`, `read_timeout_ms`,
    /// `stall_timeout_ms`) come from `client`; per-source settings (URL, headers, auth,
    /// cache sizes, retry policy, idle close) come from `cfg`.
    pub fn open_with_client(
        client: &HttpClient,
        cfg: HttpConfig,
        mode: Mode,
    ) -> Result<Self, IoError> {
        let agent = match cfg.proxy.as_deref() {
            Some(url) => build_agent(&client.config, Some(url))?,
            None => client.agent.clone(),
        };
        Self::open_with_agent(
            agent,
            cfg,
            mode,
            Default::default(),
            Arc::new(CancelInner::new()),
        )
    }

    fn open_with_agent(
        agent: ureq::Agent,
        mut cfg: HttpConfig,
        mode: Mode,
        stats: Arc<StatsInner>,
        cancel: Arc<CancelInner>,
    ) -> Result<Self, IoError> {
        cfg.open_tail_bytes = cfg.open_tail_bytes.min(1024 * 1024);
        if cfg.block_size == 0 {
            return Err(IoError::Other("block_size must be > 0".into()));
        }
        if cfg.cache_blocks == 0 {
            return Err(IoError::Other("cache_blocks must be > 0".into()));
        }
        if cfg.stream_buffer == 0 {
            return Err(IoError::Other("stream_buffer must be > 0".into()));
        }

        let interrupter = cfg
            .interrupter
            .as_ref()
            .map_or_else(|| Arc::new(InterruptInner::new()), |i| Arc::clone(&i.inner));
        let auth_coord = Arc::new(AuthCoordinator::new());
        let playback = cfg.retry;
        cfg.retry = cfg.open_retry.unwrap_or(playback);

        match mode {
            Mode::Progressive => {
                // HTTP-D03: one GET, forward-only.
                let part = cancel.part.as_ref();
                let resp = get_with_retry(
                    &agent,
                    &cfg,
                    part.and_then(|p| p.range()).as_deref(),
                    None,
                    &auth_coord,
                    &stats,
                    &cancel,
                    None,
                    &mut retry::RetryWindow::default(),
                    false,
                )
                .map_err(|e| e.into_io_and_record(&stats))?;
                let status = resp.status().as_u16();
                if part.and_then(|p| p.has_piece(status, resp.headers())) == Some(false) {
                    return Err(HttpFailure::from_kind(HttpErrorKind::UnexpectedRange)
                        .into_io_and_record(&stats));
                }
                let final_url = ureq::ResponseExt::get_uri(&resp).to_string();
                let size = http::content_length(resp.headers());
                cfg.retry = playback;
                let resume = part::Resume::new(&agent, &cfg, resp.headers(), &stats, &cancel);
                let stream = StreamReader::from_progressive_response(
                    resp,
                    size,
                    resume,
                    &cfg,
                    Arc::clone(&stats),
                    Arc::clone(&cancel),
                    Arc::clone(&interrupter),
                )?;
                Ok(Self {
                    final_url,
                    size,
                    seekable: false,
                    backend: Backend::Progressive { stream },
                    stats,
                    cancel,
                    interrupter,
                })
            }
            Mode::Auto => {
                // HTTP-D01/D41: read only the probe even if the requested range is larger.
                let probe_size = cfg.open_probe_bytes.max(1).min(cfg.block_size);
                let generation = interrupter.generation();
                let range_size = if cfg.reuse_open_response {
                    probe_size.max(640 * 1024)
                } else {
                    probe_size
                };
                let tail = if range_size > probe_size && cfg.open_tail_bytes > 0 {
                    cache::tail::prepare(
                        agent.clone(),
                        cfg.clone(),
                        stats.clone(),
                        cancel.clone(),
                        interrupter.clone(),
                        generation,
                    )
                } else {
                    None
                };
                if tail.is_none() && range_size > probe_size && cfg.warm_open_connection {
                    http::warm_connection(
                        agent.clone(),
                        cfg.clone(),
                        stats.clone(),
                        cancel.clone(),
                        interrupter.clone(),
                        generation,
                    );
                }
                let probe_range = format!("bytes=0-{}", range_size - 1);
                let resp = get_with_retry(
                    &agent,
                    &cfg,
                    Some(&probe_range),
                    None,
                    &auth_coord,
                    &stats,
                    &cancel,
                    None,
                    &mut retry::RetryWindow::default(),
                    false,
                )
                .map_err(|e| e.into_io_and_record(&stats))?;
                let final_url = ureq::ResponseExt::get_uri(&resp).to_string();
                let tail = tail.map(|(guard, tail)| {
                    drop(guard);
                    tail
                });
                let status = resp.status().as_u16();
                if status == 206 {
                    let cr = resp
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range);
                    // HTTP-D31: reject a 206 whose Content-Range does not start at 0.
                    if let Some((start, _, _)) = cr
                        && start != 0
                    {
                        return Err(HttpFailure::from_kind(HttpErrorKind::UnexpectedRange)
                            .into_io_and_record(&stats));
                    }
                    // HTTP-D21: capture strong ETag (or Last-Modified) for If-Range on later requests.
                    let validator = Arc::new(Validator::from_headers(resp.headers()));
                    let size = cr.and_then(|(_, _, total)| total);

                    let want = match size {
                        Some(s) => s.min(u64::from(probe_size)) as usize,
                        None => probe_size as usize,
                    };
                    let mut probe_buf = Vec::with_capacity(want.min(1024 * 1024));
                    let mut reader = resp.into_body().into_reader();
                    let mut chunk = [0u8; 32 * 1024];
                    while probe_buf.len() < want {
                        if cancel.is_cancelled() {
                            stats.set_error(HttpErrorKind::Aborted);
                            return Err(IoError::Aborted);
                        }
                        let to_read = (want - probe_buf.len()).min(chunk.len());
                        match stats.download(|| reader.read(&mut chunk[..to_read])) {
                            Ok(0) => break,
                            Ok(n) => {
                                stats.delivered.store(true, Ordering::Release);
                                probe_buf.extend_from_slice(&chunk[..n]);
                                stats.bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                            }
                            Err(_) => break,
                        }
                    }
                    // HTTP-D41: only retain a validated, known-length continuation.
                    let opening = cr.and_then(|(_, last, total)| {
                        let end = last.checked_add(1)?;
                        (probe_buf.len() == want
                            && end > want as u64
                            && end <= u64::from(range_size)
                            && end <= total?)
                            .then(|| cache::Opening {
                                reader: Some(Box::new(reader)),
                                pos: want as u64,
                                end,
                                idle_since: std::time::Instant::now(),
                                generation,
                                interrupt: interrupter.clone(),
                            })
                    });

                    let initial_probe = if probe_buf.len() == want {
                        Some(probe_buf)
                    } else {
                        None
                    };
                    cfg.retry = playback;
                    let cfg_arc = Arc::new(cfg);
                    let cache = BlockCache::new(
                        agent.clone(),
                        Arc::clone(&cfg_arc),
                        size,
                        initial_probe,
                        opening,
                        Arc::clone(&validator),
                        Arc::clone(&auth_coord),
                        Arc::clone(&stats),
                        Arc::clone(&cancel),
                        Arc::clone(&interrupter),
                    )?;
                    if let (Some(tail), Some(total)) = (tail, size) {
                        cache.attach_tail(tail, validator.clone(), total, probe_size);
                    }
                    Ok(Self {
                        final_url,
                        size,
                        seekable: true,
                        backend: Backend::Ranged {
                            agent,
                            cfg: cfg_arc,
                            validator,
                            auth_coord,
                            cache,
                            sequential: None,
                            last_read_end: 0,
                            run: Default::default(),
                        },
                        stats,
                        cancel,
                        interrupter,
                    })
                } else {
                    // HTTP-D02: server returned 200 (ignores Range); reuse response as progressive.
                    let size = http::content_length(resp.headers());
                    cfg.retry = playback;
                    let resume = part::Resume::new(&agent, &cfg, resp.headers(), &stats, &cancel);
                    let stream = StreamReader::from_progressive_response(
                        resp,
                        size,
                        resume,
                        &cfg,
                        Arc::clone(&stats),
                        Arc::clone(&cancel),
                        Arc::clone(&interrupter),
                    )?;
                    Ok(Self {
                        final_url,
                        size,
                        seekable: false,
                        backend: Backend::Progressive { stream },
                        stats,
                        cancel,
                        interrupter,
                    })
                }
            }
        }
    }

    /// HTTP-D53: set the read-ahead target (1 byte through 256 MiB).
    /// Unread excess drains before downloading resumes.
    pub fn set_stream_buffer(&self, bytes: u32) {
        self.cancel.resize(bytes);
    }
    /// Returns a cheap clonable handle that can cancel this source from another thread.
    #[must_use]
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            inner: Arc::clone(&self.cancel),
        }
    }

    /// Returns the [`Interrupter`] in use by this source (either the one passed in
    /// [`HttpConfig::interrupter`] or the source's private one, HTTP-D30).
    #[must_use]
    pub fn interrupter(&self) -> Interrupter {
        Interrupter {
            inner: Arc::clone(&self.interrupter),
        }
    }

    /// Returns a cheap clonable handle to read stats and the last error from another thread (HTTP-D19).
    #[must_use]
    pub fn monitor(&self) -> TransportMonitor {
        TransportMonitor {
            inner: Arc::clone(&self.stats),
        }
    }

    /// Returns a snapshot of the transport's runtime statistics.
    #[must_use]
    pub fn stats(&self) -> TransportStats {
        self.stats.snapshot()
    }

    fn start_sequential(&mut self, handoff: Handoff) -> Result<(), IoError> {
        let Backend::Ranged {
            agent,
            cfg,
            validator,
            auth_coord,
            cache,
            sequential,
            last_read_end,
            run,
        } = &mut self.backend
        else {
            return Ok(());
        };

        if sequential.is_none() {
            *run = Default::default();
            let (handoff_start, stream_start) = match handoff {
                Handoff::Direct(offset) => (offset, offset),
                _ => (*last_read_end, cache.prepare_sequential(*last_read_end)),
            };
            let started_at_gen = self.interrupter.generation();
            let size = validator.total_size.get().copied();
            if size.is_none_or(|total| stream_start < total) {
                let reader = StreamReader::start_sequential(
                    agent.clone(),
                    Arc::clone(cfg),
                    stream_start,
                    cache.take_opening(stream_start),
                    size,
                    Arc::clone(validator),
                    Arc::clone(auth_coord),
                    Arc::clone(&self.stats),
                    Arc::clone(&self.cancel),
                    Arc::clone(&self.interrupter),
                    (!matches!(handoff, Handoff::SideReads) && cfg.warm_open_connection)
                        .then_some(started_at_gen),
                    cache.stream_signal(),
                    stream::Start::Initial,
                )?;
                *sequential = Some(Box::new(SequentialStream {
                    parking: Default::default(),
                    side_bytes: 0,
                    side_end: None,
                    reader,
                    handoff_start,
                    stream_start,
                    started_at_gen,
                }));
            }
        }
        Ok(())
    }
}

impl ByteSource for HttpSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if self.cancel.is_cancelled() {
            self.stats.set_error(HttpErrorKind::Aborted);
            return Err(IoError::Aborted);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let interrupt_gen = self.interrupter.generation();
        if self.interrupter.is_interrupted() {
            if let Backend::Ranged {
                cache, sequential, ..
            } = &mut self.backend
            {
                if let Some(seq) = sequential.as_mut() {
                    seq.reader.stop_and_detach();
                }
                *sequential = None;
                cache.cancel_obsolete_fetches();
            }
            return Err(IoError::Interrupted);
        }
        let size = self.size();
        let mut covered = None;
        // HTTP-D48. Leave likely index reads near EOF on reusable block connections.
        if let Backend::Ranged {
            cfg,
            cache,
            sequential: None,
            last_read_end,
            ..
        } = &self.backend
            && cfg.auto_sequential
            && offset.abs_diff(*last_read_end) > SIDE_LIMIT
            && size.is_some_and(|total| total.saturating_sub(offset) > 16 << 20)
        {
            covered = cache.read_or_start(offset, buf)?;
            if covered.is_none() {
                self.start_sequential(Handoff::Direct(offset))?;
            }
        }
        match &mut self.backend {
            Backend::Progressive { stream } => stream.read_at(offset, buf),
            #[cfg(feature = "http2")]
            Backend::Multiplexed(mux) => match mux.read_at(offset, buf) {
                Err(error) => {
                    let Some(stream) = mux.go_on() else {
                        return Err(error);
                    };
                    self.backend = Backend::Progressive { stream };
                    self.read_at(offset, buf)
                }
                read => read,
            },
            Backend::Ranged {
                cache,
                sequential,
                last_read_end,
                cfg,
                run,
                agent,
                validator,
                auth_coord,
            } => {
                if let Some(total) = size
                    && offset >= total
                {
                    return Ok(0);
                }
                // HTTP-D30: if an interrupt happened while the Sequential stream was active,
                // drop it before serving the next read.
                if let Some(seq) = sequential.as_mut()
                    && seq.started_at_gen != interrupt_gen
                {
                    seq.reader.stop_and_detach();
                    *sequential = None;
                }
                if let Some(seq) = sequential.as_mut() {
                    let result = if cfg.auto_sequential {
                        seq.parking.read_at(
                            &mut seq.reader,
                            cache,
                            offset,
                            buf,
                            &mut self.stats.read_wait(),
                            |start| {
                                let warm = cfg.warm_open_connection
                                    && matches!(start, stream::Start::Jump { .. });
                                StreamReader::start_sequential(
                                    agent.clone(),
                                    cfg.clone(),
                                    offset,
                                    None,
                                    size,
                                    validator.clone(),
                                    auth_coord.clone(),
                                    self.stats.clone(),
                                    self.cancel.clone(),
                                    self.interrupter.clone(),
                                    warm.then_some(seq.started_at_gen),
                                    cache.stream_signal(),
                                    start,
                                )
                            },
                        )
                    } else {
                        seq.read_at(cache, offset, buf)
                    };
                    let n = match result {
                        Ok(n) => n,
                        Err(IoError::Interrupted) if self.cancel.shared => {
                            return Err(IoError::Interrupted);
                        }
                        Err(IoError::Interrupted) => {
                            seq.reader.stop_and_detach();
                            *sequential = None;
                            cache.cancel_obsolete_fetches();
                            return Err(IoError::Interrupted);
                        }
                        Err(e) => {
                            if self.stats.last_error() == Some(HttpErrorKind::SourceChanged) {
                                if cfg.auto_sequential {
                                    seq.reader.discard();
                                    seq.parking.discard();
                                }
                                cache.clear();
                                *sequential = None;
                            }
                            return Err(e);
                        }
                    };
                    let end = offset + n as u64;
                    if seq.side_bytes == 0 {
                        *run = Default::default();
                        *last_read_end = end;
                    } else if seq.side_bytes > 4 * SIDE_LIMIT {
                        // HTTP-D47: only consecutive reads justify another stream.
                        let contiguous = seq.side_end == Some(offset);
                        *last_read_end = end;
                        *sequential = None;
                        if contiguous {
                            let _ = self.start_sequential(Handoff::SideReads);
                        }
                    } else {
                        seq.side_end = Some(end);
                    }
                    return Ok(n);
                }
                let n = match covered {
                    Some(n) => n,
                    None => cache.read_at(offset, buf)?,
                };
                *last_read_end = offset + n as u64;
                if cfg.auto_sequential && n > 0 {
                    run.record(offset, n);
                    if run.ready() && size.is_none_or(|total| !cache::in_tail(offset, total)) {
                        let _ = self.start_sequential(Handoff::Sequential);
                    }
                }
                Ok(n)
            }
        }
    }

    fn size(&self) -> Option<u64> {
        match &self.backend {
            Backend::Ranged { validator, .. } => validator.total_size.get().copied(),
            Backend::Progressive { .. } => self.size,
            #[cfg(feature = "http2")]
            Backend::Multiplexed(_) => self.size,
        }
    }

    fn seekable(&self) -> bool {
        self.seekable
    }

    fn aborted(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn hint(&mut self, hint: TransportHint) {
        if self.cancel.is_cancelled() {
            return;
        }
        let Backend::Ranged {
            cache,
            sequential,
            run,
            ..
        } = &mut self.backend
        else {
            return;
        };

        match hint {
            TransportHint::WillRead {
                offset,
                len,
                priority,
            } => {
                if sequential
                    .as_ref()
                    .is_none_or(|seq| seq.wants_hint(offset, len))
                {
                    cache.hint_will_read(offset, len, priority);
                }
            }
            TransportHint::IndexAt { offset, len } => {
                cache.hint_index_at(offset, len);
            }
            TransportHint::SeekTarget { offset, len } => {
                *run = Default::default();
                // HTTP-D08: stop any Sequential stream not positioned at the target.
                if let Some(seq) = sequential.as_ref()
                    && !seq.reader.in_window(offset)
                {
                    *sequential = None;
                }
                cache.hint_seek_target(offset, len);
            }
            TransportHint::Keep { .. } | TransportHint::Landing { .. } => {}
            TransportHint::Sequential => {
                let _ = self.start_sequential(Handoff::Sequential);
            }
        }
    }
}

impl Drop for HttpSource {
    fn drop(&mut self) {
        self.cancel.cancel();
        match &mut self.backend {
            Backend::Ranged {
                cache, sequential, ..
            } => {
                if let Some(seq) = sequential.as_ref() {
                    seq.reader.notify_all();
                }
                *sequential = None;
                cache.notify_all();
            }
            Backend::Progressive { stream } => {
                if self.interrupter.is_interrupted() {
                    stream.stop_and_detach();
                } else {
                    stream.notify_all();
                }
            }
            #[cfg(feature = "http2")]
            Backend::Multiplexed(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}
    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn http_source_and_handles_are_send_sync() {
        assert_send::<HttpSource>();
        assert_send_sync::<HttpClient>();
        assert_send_sync::<CancelHandle>();
        assert_send_sync::<Interrupter>();
        assert_send_sync::<TransportMonitor>();
    }
}
