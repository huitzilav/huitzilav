// SPDX-License-Identifier: MPL-2.0
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use huitzil_core::IoError;

use crate::{
    AuthProvider, HttpClientConfig, HttpConfig, HttpErrorKind, RetryPolicy, TransportStats,
};

/// Internal error pairing a categorized [`HttpErrorKind`] with the [`IoError`] returned to callers.
#[derive(Debug, Clone)]
pub(crate) struct HttpFailure {
    pub kind: HttpErrorKind,
    pub io: IoError,
    unsatisfied_total: Option<u64>,
}

impl HttpFailure {
    pub(crate) fn from_kind(kind: HttpErrorKind) -> Self {
        let io = match kind {
            HttpErrorKind::Interrupted => IoError::Interrupted,
            HttpErrorKind::Aborted => IoError::Aborted,
            _ => IoError::Other(kind.to_string()),
        };
        Self {
            kind,
            io,
            unsatisfied_total: None,
        }
    }

    pub(crate) fn into_io_and_record(self, stats: &StatsInner) -> IoError {
        stats.set_error(self.kind);
        self.io
    }
}

/// Shared atomic counters and last error for transport monitoring (HTTP-D19).
#[derive(Default)]
pub(crate) struct StatsInner {
    download_ns: AtomicU64,
    waits: AtomicU64,
    wait_ns: AtomicU64,
    longest_ns: AtomicU64,
    pub delivered: AtomicBool,
    pub requests: AtomicU64,
    pub warmup_requests: AtomicU64,
    pub warmup_bytes: AtomicU64,
    pub bytes_received: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub retries: AtomicU64,
    pub reconnects: AtomicU64,
    pub cached_bytes: AtomicU64,
    pub buffered_bytes: AtomicU64,
    pub idle_closes: AtomicU64,
    pub interrupted_bytes: AtomicU64,
    #[cfg(feature = "http3")]
    pub http3_bytes: AtomicU64,
    #[cfg(feature = "http3")]
    pub udp_packets_received: AtomicU64,
    #[cfg(feature = "http3")]
    pub udp_packets_sent: AtomicU64,
    pub last_error: Mutex<Option<HttpErrorKind>>,
    /// How long this part took to answer, and the longer one of that and the same of the part in front of it (HTTP-D122).
    pub answered_us: AtomicU64,
    pub slowest_us: AtomicU64,
    /// Of the shared connection that brings it.
    pub line: Mutex<Option<Arc<crate::part::Line>>>,
}

// HTTP-D52: one sample across all wakeups of a demand read.
pub(crate) struct ReadWait<'a>(&'a StatsInner, Option<Instant>);
impl ReadWait<'_> {
    pub fn start(&mut self) {
        self.1.get_or_insert_with(Instant::now);
    }
}
impl Drop for ReadWait<'_> {
    fn drop(&mut self) {
        if let Some(t) = self.1 {
            let ns = t.elapsed().as_nanos() as u64;
            self.0.waits.fetch_add(1, Ordering::Relaxed);
            self.0.wait_ns.fetch_add(ns, Ordering::Relaxed);
            self.0.longest_ns.fetch_max(ns, Ordering::Relaxed);
        }
    }
}
impl StatsInner {
    pub fn read_wait(&self) -> ReadWait<'_> {
        ReadWait(self, None)
    }
    pub fn download<T>(&self, read: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let result = read();
        self.body_time(t.elapsed());
        result
    }
    pub fn body_time(&self, elapsed: Duration) {
        self.download_ns
            .fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }
    pub(crate) fn set_error(&self, kind: HttpErrorKind) {
        let mut g = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(kind);
    }

    pub(crate) fn last_error(&self) -> Option<HttpErrorKind> {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn snapshot(&self) -> TransportStats {
        TransportStats {
            download_time: Duration::from_nanos(self.download_ns.load(Ordering::Relaxed)),
            waited_reads: self.waits.load(Ordering::Relaxed),
            read_wait_time: Duration::from_nanos(self.wait_ns.load(Ordering::Relaxed)),
            longest_read_wait: Duration::from_nanos(self.longest_ns.load(Ordering::Relaxed)),
            warmup_requests: self.warmup_requests.load(Ordering::Relaxed),
            warmup_bytes: self.warmup_bytes.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            retries: self.retries.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
            buffered_bytes: self.buffered_bytes.load(Ordering::Relaxed),
            cached_bytes: self.cached_bytes.load(Ordering::Relaxed),
            idle_closes: self.idle_closes.load(Ordering::Relaxed),
            interrupted_bytes: self.interrupted_bytes.load(Ordering::Relaxed),
            #[cfg(feature = "http3")]
            http3_bytes: self.http3_bytes.load(Ordering::Relaxed),
            #[cfg(feature = "http3")]
            udp_packets_received: self.udp_packets_received.load(Ordering::Relaxed),
            #[cfg(feature = "http3")]
            udp_packets_sent: self.udp_packets_sent.load(Ordering::Relaxed),
        }
    }
}

// HTTP-D43: a failed or slow spare must never hold up open or trigger
// retries, auth refresh, validator changes, or a user-visible error.
pub(crate) fn warm_connection(
    agent: ureq::Agent,
    cfg: HttpConfig,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    interrupt: Arc<InterruptInner>,
    generation: u64,
) {
    use std::io::Read;
    let ticket = Arc::new(());
    if cfg.auto_sequential {
        let mut warming = cancel.warming.lock().unwrap_or_else(|e| e.into_inner());
        if warming.upgrade().is_some() {
            return;
        }
        *warming = Arc::downgrade(&ticket);
    }
    let _ = std::thread::Builder::new()
        .name("hz-http-warm".into())
        .spawn(move || {
            let _ticket = ticket;
            let stopped = || {
                cancel.is_cancelled()
                    || interrupt.generation() != generation
                    || interrupt.is_interrupted()
            };
            if stopped() {
                return;
            }
            stats.requests.fetch_add(1, Ordering::Relaxed);
            stats.warmup_requests.fetch_add(1, Ordering::Relaxed);
            let Ok((resp, _, _)) = crate::redirect::get(
                &agent,
                &cfg,
                Some("bytes=0-0"),
                None,
                &cancel,
                stopped,
                true,
            ) else {
                return;
            };
            if stopped()
                || resp.status().as_u16() != 206
                || !matches!(
                    resp.headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range),
                    Some((0, 0, _))
                )
            {
                return;
            }
            // Never drain an ignored range or an unbounded body. Read to EOF
            // for a conforming server so ureq can return the socket to the pool.
            let mut reader = resp.into_body().into_reader().take(2);
            let mut buf = [0; 2];
            let mut bytes = 0;
            while !stopped() {
                match stats.download(|| reader.read(&mut buf)) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => bytes += n as u64,
                }
            }
            drop(reader);
            stats.bytes_received.fetch_add(bytes, Ordering::Relaxed);
            stats.warmup_bytes.fetch_add(bytes, Ordering::Release);
        });
}

/// A wait that ends as soon as its download is cancelled or interrupted (HTTP-D114).
#[cfg(feature = "http2")]
pub(crate) trait Wait: Send + Sync {
    /// Runs after the flag is set. It has to take the lock under which the wait looks at the flag,
    /// or it could come between the look and the wait and be lost.
    fn wake(&self);
}

#[cfg(feature = "http2")]
#[derive(Default)]
pub(crate) struct Waits(Mutex<Vec<std::sync::Weak<dyn Wait>>>);

#[cfg(feature = "http2")]
impl Waits {
    pub fn add(&self, wait: std::sync::Weak<dyn Wait>) {
        let mut waits = self.0.lock().unwrap_or_else(|e| e.into_inner());
        waits.retain(|w| w.strong_count() > 0);
        waits.push(wait);
    }
    fn wake(&self) {
        let waits = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let live: Vec<_> = waits.iter().filter_map(std::sync::Weak::upgrade).collect();
        drop(waits);
        for wait in live {
            wait.wake();
        }
    }
}

/// Shared non-permanent sticky interrupt state (HTTP-D30).
pub(crate) struct InterruptInner {
    generation: AtomicU64,
    armed: AtomicU64,
    lock: Mutex<()>,
    cv: Condvar,
    #[cfg(feature = "http2")]
    pub waits: Waits,
}

impl InterruptInner {
    pub(crate) fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            armed: AtomicU64::new(0),
            lock: Mutex::new(()),
            cv: Condvar::new(),
            #[cfg(feature = "http2")]
            waits: Waits::default(),
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn interrupt(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        #[cfg(feature = "http2")]
        self.waits.wake();
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    pub(crate) fn rearm(&self) {
        let g = self.generation.load(Ordering::Acquire);
        self.armed.store(g, Ordering::Release);
    }

    pub(crate) fn is_interrupted(&self) -> bool {
        self.generation.load(Ordering::Acquire) != self.armed.load(Ordering::Acquire)
    }
}

/// Shared cancellation state.
pub(crate) struct CancelInner {
    pub shared: bool,
    pub part: Option<crate::part::Origin>,
    pub view: Mutex<Option<crate::shared::ViewRead>>,
    #[cfg(any(debug_assertions, feature = "outage"))]
    pub outage: Arc<AtomicU64>,
    pub login: crate::login::Login,
    pub release_cache: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub stream: crate::stream::StreamControl,
    pub warming: Mutex<std::sync::Weak<()>>,
    pub buffer: std::sync::atomic::AtomicUsize,
    pub cancelled: AtomicBool,
    pub lock: Mutex<()>,
    pub cv: Condvar,
    #[cfg(feature = "http2")]
    pub waits: Waits,
}

impl CancelInner {
    pub fn request_login(&self) -> &crate::login::Login {
        self.part
            .as_ref()
            .map_or(&self.login, |part| &part.parent.login)
    }
    // Only foreground waits check this. Workers keep filling the same buffers.
    pub fn view_interrupted(&self) -> bool {
        self.shared
            && self
                .view
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(crate::shared::ViewRead::interrupted)
    }
    pub fn resize(&self, bytes: u32) {
        let target = bytes.clamp(1, 256 << 20) as usize;
        self.buffer.store(target, Ordering::Release);
        self.stream.resize(target);
    }
    pub fn capacity(&self, initial: usize) -> usize {
        match self.buffer.load(Ordering::Acquire) {
            0 => initial,
            n => n,
        }
    }
    pub(crate) fn new() -> Self {
        Self {
            shared: false,
            part: None,
            view: Default::default(),
            #[cfg(any(debug_assertions, feature = "outage"))]
            outage: Default::default(),
            login: Default::default(),
            release_cache: Default::default(),
            stream: Default::default(),
            warming: Default::default(),
            buffer: Default::default(),
            cancelled: AtomicBool::new(false),
            lock: Mutex::new(()),
            cv: Condvar::new(),
            #[cfg(feature = "http2")]
            waits: Waits::default(),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        #[cfg(feature = "http2")]
        self.waits.wake();
        if self.shared {
            self.login.close();
            let release = self
                .release_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(release) = release {
                release();
            }
            self.stream.close();
        }
        self.wake();
    }

    /// Whoever sleeps here looks again whether it may stop.
    pub(crate) fn wake(&self) {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    /// Sleeps for `dur` or returns `false` early if cancelled or `abort` becomes true.
    pub(crate) fn sleep_or_stop(&self, dur: Duration, abort: Option<&AtomicBool>) -> bool {
        let is_aborted = || self.is_cancelled() || abort.is_some_and(|a| a.load(Ordering::Acquire));
        if is_aborted() {
            return false;
        }
        let deadline = Instant::now() + dur;
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while !is_aborted() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let step = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(25));
            let (new_guard, _) = self
                .cv
                .wait_timeout(guard, step)
                .unwrap_or_else(|e| e.into_inner());
            guard = new_guard;
        }
        !is_aborted()
    }
}

pub(crate) fn content_length(headers: &ureq::http::HeaderMap) -> Option<u64> {
    let value = headers.get("content-length")?;
    value.to_str().ok()?.trim().parse().ok()
}

/// Captured entity validators for `If-Range` and per-206 change detection (HTTP-D21).
#[derive(Debug, Clone, Default)]
pub(crate) struct Validator {
    /// Strong `ETag` from the first `206` response (weak `W/` tags are excluded).
    pub strong_etag: Option<String>,
    /// Opaque-tag of a weak `ETag` when no strong `ETag` was present at capture.
    pub weak_etag_opaque: Option<String>,
    /// Raw `Last-Modified` header from the first `206` response, if present.
    pub last_modified: Option<String>,
    /// Parsed Unix timestamp of `last_modified`, if parsable as an HTTP-date.
    pub last_modified_unix: Option<u64>,
    /// First known entity length, shared across cache workers and Sequential (HTTP-D34).
    pub total_size: OnceLock<u64>,
    /// Value to send in `If-Range`: strong `ETag`, else `Last-Modified` when `Date` is at least a
    /// minute later. RFC 9110 §8.8.2.2 asks for a second only, but the RFCs before it asked for a
    /// minute, and Apache answers a younger date with the whole file.
    pub if_range: Option<String>,
}

impl Validator {
    /// Extracts entity validators from the initial `206` response headers (HTTP-D21).
    pub(crate) fn from_headers(headers: &ureq::http::HeaderMap) -> Self {
        let raw_etag = headers
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (strong_etag, weak_etag_opaque) = match raw_etag {
            Some(et) if is_strong_etag(et) => (Some(et.to_string()), None),
            Some(et) => (None, Some(etag_opaque(et).to_string())),
            None => (None, None),
        };

        let last_modified = headers
            .get("last-modified")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let last_modified_unix = last_modified.as_deref().and_then(parse_http_date);
        let date_unix = headers
            .get("date")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_http_date);

        let total_size = headers
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .and_then(|(_, _, total)| total);

        let if_range = strong_etag.clone().or_else(|| {
            let lm = last_modified.as_deref()?;
            let lm_unix = last_modified_unix?;
            let d_unix = date_unix?;
            (d_unix >= lm_unix + 60).then(|| lm.to_string())
        });

        Self {
            strong_etag,
            weak_etag_opaque,
            last_modified,
            last_modified_unix,
            total_size: total_size.map(OnceLock::from).unwrap_or_default(),
            if_range,
        }
    }

    // HTTP-D34: a 416 cannot override a previously known length.
    pub(crate) fn eof_total(&self, failure: &HttpFailure, start: u64) -> Option<u64> {
        if failure.kind != HttpErrorKind::RangeNotSatisfiable {
            return None;
        }
        if let Some(total) = failure.unsatisfied_total {
            let _ = self.total_size.set(total);
        }
        self.total_size
            .get()
            .copied()
            .filter(|&total| start >= total)
    }

    /// Returns `false` if the response indicates the underlying resource changed (HTTP-D21).
    pub(crate) fn matches_range_response(
        &self,
        status: u16,
        headers: &ureq::http::HeaderMap,
    ) -> bool {
        // A Range request returning 200 OK instead of 206 means the validator failed or the
        // server sent a full replacement body.
        status != 200 && self.matches(headers)
    }

    /// Whether these headers may belong to the same file.
    pub(crate) fn matches(&self, headers: &ureq::http::HeaderMap) -> bool {
        if let Some(&expected_total) = self.total_size.get()
            && let Some(actual_total) = headers
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .and_then(|(_, _, total)| total)
            && actual_total != expected_total
        {
            return false;
        }
        let actual_etag = headers
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(expected) = self.strong_etag.as_deref() {
            if let Some(actual) = actual_etag
                && actual != expected
            {
                return false;
            }
        } else if let Some(expected_opaque) = self.weak_etag_opaque.as_deref()
            && let Some(actual) = actual_etag
            && etag_opaque(actual) != expected_opaque
        {
            return false;
        }
        if let Some(expected_lm) = self.last_modified.as_deref()
            && let Some(actual_lm) = headers
                .get("last-modified")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let changed = match (self.last_modified_unix, parse_http_date(actual_lm)) {
                (Some(exp_u), Some(act_u)) => act_u != exp_u,
                _ => actual_lm != expected_lm,
            };
            if changed {
                return false;
            }
        }
        true
    }
}

fn is_strong_etag(s: &str) -> bool {
    !s.is_empty() && !s.starts_with("W/") && !s.starts_with("w/")
}

fn etag_opaque(s: &str) -> &str {
    s.strip_prefix("W/")
        .or_else(|| s.strip_prefix("w/"))
        .unwrap_or(s)
}

/// Single-flight coordinator for [`AuthProvider::refresh`] across concurrent fetch threads (HTTP-D22).
pub(crate) struct AuthCoordinator {
    state: Mutex<AuthRefreshState>,
    cv: Condvar,
}

struct AuthRefreshState {
    generation: u64,
    refreshing: bool,
    last_refresh_ok: bool,
}

impl AuthCoordinator {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(AuthRefreshState {
                generation: 0,
                refreshing: false,
                last_refresh_ok: false,
            }),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Runs `auth.refresh()` at most once for a given `seen_generation`.
    /// Concurrent callers wait for the in-flight refresh and reuse its outcome.
    pub(crate) fn refresh_if_needed(&self, auth: &dyn AuthProvider, seen_generation: u64) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.generation > seen_generation {
                return st.last_refresh_ok;
            }
            if st.refreshing {
                st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            st.refreshing = true;
            drop(st);

            let ok = auth.refresh();

            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.refreshing = false;
            st.generation += 1;
            st.last_refresh_ok = ok;
            self.cv.notify_all();
            return ok;
        }
    }
}

#[cfg(feature = "tls")]
#[allow(deprecated)]
pub(crate) fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};

    // Keep ring to avoid C/CMake build dependencies. Send X25519 first to avoid a retry (HTTP-D63).
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = vec![X25519, SECP256R1, SECP384R1];
    Arc::new(provider)
}

/// Builds an owned `ureq::Agent` with no global state (HTTP-D17, HTTP-D27, HTTP-D29).
pub(crate) fn build_agent(
    cfg: &HttpClientConfig,
    proxy: Option<&str>,
) -> Result<ureq::Agent, IoError> {
    let idle = Arc::new(crate::idle::Store::new(cfg));
    agent_for(crate::Network::new(cfg), proxy, idle)
}
pub(crate) fn agent_for(
    network: Arc<crate::Network>,
    proxy: Option<&str>,
    idle: Arc<crate::idle::Store>,
) -> Result<ureq::Agent, IoError> {
    let cfg = &network.config;
    // HTTP-D27: stall_timeout_ms bounds each socket read (it restarts on every read), never the
    // whole body: a long streaming response that keeps delivering bytes must not be cut.
    // read_timeout_ms bounds the wait for response headers. ureq's `timeout_recv_body` is a
    // total budget for the body, so it stays unset.
    let per_read_ms = if cfg.stall_timeout_ms > 0 {
        cfg.stall_timeout_ms
    } else {
        cfg.read_timeout_ms
    };

    // HTTP-D35: override ureq's environment default even for direct connections.
    let proxy = proxy
        .map(ureq::Proxy::new)
        .transpose()
        .map_err(|_| IoError::Other("invalid HTTP proxy URL".into()))?;
    if proxy
        .as_ref()
        .is_some_and(|p| p.protocol() != ureq::ProxyProtocol::Http)
    {
        return Err(IoError::Other("expected an http:// CONNECT proxy".into()));
    }
    let connector = crate::probe::ProbeConnector::new(network.clone(), proxy.is_some(), idle);
    #[cfg_attr(not(feature = "tls"), allow(unused_mut))]
    let mut builder = ureq::Agent::config_builder()
        .proxy(proxy)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_millis(u64::from(
            cfg.connect_timeout_ms,
        ))))
        .timeout_per_read(Some(Duration::from_millis(u64::from(per_read_ms))))
        .timeout_recv_response(Some(Duration::from_millis(u64::from(cfg.read_timeout_ms))))
        .max_idle_connections(0)
        .max_idle_connections_per_host(cfg.max_idle_connections_per_host)
        .max_idle_age(Duration::from_millis(cfg.max_idle_age_ms))
        .http_status_as_error(false);

    #[cfg(feature = "tls")]
    {
        use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};

        let root_certs = match &cfg.tls_roots {
            crate::TlsRoots::WebPki => RootCerts::WebPki,
            crate::TlsRoots::Custom(der_certs) => {
                if der_certs.is_empty() {
                    return Err(IoError::Other(
                        "TLS custom root list must not be empty".into(),
                    ));
                }
                let certs: Vec<Certificate<'static>> = der_certs
                    .iter()
                    .map(|der| Certificate::from_der(der.as_slice()).to_owned())
                    .collect();
                RootCerts::new_with_certs(&certs)
            }
        };

        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(tls_provider())
            .root_certs(root_certs)
            .build();
        builder = builder.tls_config(tls);
    }

    Ok(ureq::Agent::with_parts(
        builder.build(),
        connector,
        ureq::unversioned::resolver::DefaultResolver::default(),
    ))
}

/// Parses `Content-Range: bytes <start>-<end>/<total|*>`. Rejects ranges that RFC 9110 §14.4 calls invalid:
/// `start > end`, or `end >= total` when the total is known.
pub(crate) fn parse_content_range(val: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = val.trim().strip_prefix("bytes ")?.trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start: u64 = start_s.trim().parse().ok()?;
    let end: u64 = end_s.trim().parse().ok()?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse().ok()?)
    };
    if start > end || total.is_some_and(|t| end >= t) {
        return None;
    }
    Some((start, end, total))
}

// HTTP-D34: unsatisfied ranges use a different form from successful 206s.
fn parse_unsatisfied_total(value: &str) -> Option<u64> {
    let (unit, range) = value.trim().split_once(' ')?;
    let total = range.trim().strip_prefix("*/")?;
    if !unit.eq_ignore_ascii_case("bytes") || !total.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    total.parse().ok()
}

/// Parses `Retry-After` as integer seconds or HTTP-date (IMF-fixdate), capped at `cap_ms` (HTTP-D23).
pub(crate) fn parse_retry_after(val: &str, cap_ms: u64) -> Option<Duration> {
    let trimmed = val.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        let ms = secs.saturating_mul(1000).min(cap_ms);
        return Some(Duration::from_millis(ms));
    }
    let target_unix = parse_http_date(trimmed)?;
    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let delta_secs = target_unix.saturating_sub(now_unix);
    let ms = delta_secs.saturating_mul(1000).min(cap_ms);
    Some(Duration::from_millis(ms))
}

/// Parses an HTTP-date (RFC 9110 §5.6.7: IMF-fixdate, RFC 850, or asctime) into Unix seconds.
pub(crate) fn parse_http_date(s: &str) -> Option<u64> {
    let s = s.trim();
    let (day, month, year, time_str) = if let Some((_, after_comma)) = s.split_once(',') {
        let mut parts = after_comma.split_whitespace();
        let first = parts.next()?;
        let (day, month, year) = if first.contains('-') {
            // Obsolete RFC 850: `Sunday, 06-Nov-94 08:49:37 GMT`
            let mut dparts = first.split('-');
            let day: u32 = dparts.next()?.parse().ok()?;
            let month = parse_month(dparts.next()?)?;
            let yy: i64 = dparts.next()?.parse().ok()?;
            if dparts.next().is_some() || !(0..100).contains(&yy) {
                return None;
            }
            let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
            (day, month, year)
        } else {
            // IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`
            let day: u32 = first.parse().ok()?;
            let month = parse_month(parts.next()?)?;
            let year: i64 = parts.next()?.parse().ok()?;
            (day, month, year)
        };
        let time_str = parts.next()?;
        let tz = parts.next()?;
        if (tz != "GMT" && tz != "UTC") || parts.next().is_some() {
            return None;
        }
        (day, month, year, time_str)
    } else {
        // Obsolete ANSI C asctime: `Sun Nov  6 08:49:37 1994`
        let mut parts = s.split_whitespace();
        let _dow = parts.next()?;
        let month = parse_month(parts.next()?)?;
        let day: u32 = parts.next()?.parse().ok()?;
        let time_str = parts.next()?;
        let year: i64 = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        (day, month, year, time_str)
    };

    let mut tparts = time_str.split(':');
    let hour: u64 = tparts.next()?.parse().ok()?;
    let min: u64 = tparts.next()?.parse().ok()?;
    let sec: u64 = tparts.next()?.parse().ok()?;
    if tparts.next().is_some()
        || !(1..=31).contains(&day)
        || hour > 23
        || min > 59
        || sec > 60
        || !(1970..=9999).contains(&year)
    {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn parse_month(m: &str) -> Option<u32> {
    match m {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Converts a proleptic Gregorian date to days since 1970-01-01 (Howard Hinnant algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

/// Returns `true` for HTTP status codes that should be retried (HTTP-D23).
pub(crate) fn is_retryable_status(code: u16) -> bool {
    matches!(code, 408 | 429 | 500 | 502 | 503 | 504)
}

/// What a final answer with this status means.
pub(crate) fn refusal(status: u16, shared: bool) -> HttpErrorKind {
    match status {
        403 => HttpErrorKind::Forbidden,
        404 => HttpErrorKind::NotFound,
        410 => HttpErrorKind::Gone,
        416 => HttpErrorKind::RangeNotSatisfiable,
        _ if shared && !is_retryable_status(status) => HttpErrorKind::Status(status),
        _ => HttpErrorKind::RetryExhausted {
            last_status: Some(status),
        },
    }
}

/// Computes exponential backoff with deterministic jitter (HTTP-D12, HTTP-D24).
pub(crate) fn backoff_delay(policy: &RetryPolicy, attempt: u32, jitter_seed: u64) -> Duration {
    let shift = attempt.min(20);
    let base = policy.backoff_base_ms.saturating_mul(1u64 << shift);
    let capped = base.min(policy.backoff_cap_ms);
    // Simple LCG jitter in [0.75, 1.0] of capped delay so retries don't thundering-herd.
    let hash = jitter_seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let quarter = capped / 4;
    let jitter = if quarter > 0 { hash % quarter } else { 0 };
    Duration::from_millis(capped.saturating_sub(quarter).saturating_add(jitter))
}

/// Returns `true` if a `ureq::Error` looks like a stale pooled keep-alive connection closing
/// before any response byte was received (HTTP-D23).
fn is_stale_keepalive_error(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::Io(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
        ),
        ureq::Error::ConnectionFailed => true,
        _ => false,
    }
}

/// Executes a GET request with optional `Range` and `If-Range` headers, auth refresh,
/// stale keep-alive retry, and backoff policy (HTTP-D12, HTTP-D13, HTTP-D22, HTTP-D23, HTTP-D24).
#[allow(clippy::too_many_arguments)]
pub(crate) fn get_with_retry(
    agent: &ureq::Agent,
    cfg: &HttpConfig,
    range_header: Option<&str>,
    if_range: Option<&str>,
    auth_coord: &AuthCoordinator,
    stats: &Arc<StatsInner>,
    cancel: &Arc<CancelInner>,
    abort: Option<&AtomicBool>,
    window: &mut crate::retry::RetryWindow,
    mut background: bool,
) -> Result<ureq::http::Response<ureq::Body>, HttpFailure> {
    let mut auth_retried = false;
    let mut stale_retried = false;
    let stopped = || cancel.is_cancelled() || abort.is_some_and(|a| a.load(Ordering::Acquire));
    loop {
        if stopped() {
            return Err(HttpFailure::from_kind(HttpErrorKind::Aborted));
        }

        let auth_gen = auth_coord.generation();
        stats.requests.fetch_add(1, Ordering::Relaxed);
        // HTTP-D61. Only the first attempt can borrow the least used connection.
        match crate::redirect::get(
            agent,
            cfg,
            range_header,
            if_range,
            cancel,
            stopped,
            std::mem::take(&mut background),
        ) {
            Ok((resp, trusted, generation)) => {
                let status = resp.status().as_u16();
                if (200..300).contains(&status) {
                    if let Some(part) = &cancel.part {
                        part.trusted.fetch_and(trusted, Ordering::AcqRel);
                    }
                    return Ok(resp);
                }
                if status == 401 {
                    // HTTP-D22: single-flight auth refresh and one retry.
                    if trusted
                        && !auth_retried
                        && (if cancel.shared {
                            cancel.request_login().refresh(generation, stopped)
                        } else {
                            cfg.auth.as_ref().is_some_and(|auth| {
                                auth_coord.refresh_if_needed(auth.as_ref(), auth_gen)
                            })
                        })
                    {
                        auth_retried = true;
                        continue;
                    }
                    return Err(HttpFailure::from_kind(HttpErrorKind::Unauthorized));
                }
                if !(is_retryable_status(status)
                    || (status == 404 && stats.delivered.load(Ordering::Acquire)))
                {
                    // HTTP-D13, HTTP-D23: map non-retryable statuses immediately.
                    let mut failure = HttpFailure::from_kind(refusal(status, cancel.shared));
                    if status == 416 {
                        failure.unsatisfied_total = resp
                            .headers()
                            .get("content-range")
                            .and_then(|value| value.to_str().ok())
                            .and_then(parse_unsatisfied_total);
                    }
                    return Err(failure);
                }

                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| parse_retry_after(s, 10_000));
                drop(resp);
                window.wait(&cfg.retry, stats, cancel, abort, Some(status), retry_after)?;
            }
            Err(e) => {
                if stopped() {
                    return Err(HttpFailure::from_kind(HttpErrorKind::Aborted));
                }
                if matches!(
                    e,
                    ureq::Error::RedirectFailed | ureq::Error::TooManyRedirects
                ) {
                    return Err(HttpFailure::from_kind(HttpErrorKind::RetryExhausted {
                        last_status: None,
                    }));
                }
                if matches!(e, ureq::Error::Tls(_)) {
                    return Err(HttpFailure::from_kind(HttpErrorKind::Tls));
                }
                // HTTP-D23: immediate single retry for a stale pooled keep-alive socket.
                if !stale_retried && is_stale_keepalive_error(&e) {
                    stale_retried = true;
                    continue;
                }
                window.wait(&cfg.retry, stats, cancel, abort, None, None)?;
            }
        }
    }
}

// HTTP-D33: bound request amplification while allowing sub-block CDN caps.
pub(crate) const CONTINUATIONS_PER_BLOCK: u64 = 64;

#[cfg(test)]
mod tests {
    use super::{
        HttpErrorKind, HttpFailure, Validator, parse_content_range, parse_http_date,
        parse_unsatisfied_total,
    };

    #[test]
    fn range_416_known_length_takes_precedence() {
        let validator = Validator::default();
        validator.total_size.set(10).unwrap();
        let mut failure = HttpFailure::from_kind(HttpErrorKind::RangeNotSatisfiable);
        assert_eq!(validator.eof_total(&failure, 10), Some(10));
        assert_eq!(validator.eof_total(&failure, 11), Some(10));
        failure.unsatisfied_total = Some(5);
        assert_eq!(validator.eof_total(&failure, 9), None);
        assert_eq!(validator.total_size.get(), Some(&10));
    }

    #[test]
    fn range_416_requires_unsatisfied_byte_range() {
        assert_eq!(parse_unsatisfied_total("Bytes */0"), Some(0));
        for value in [
            "bytes */*",
            "bytes 0-1/2",
            "items */3",
            "bytes */+1",
            "bytes */18446744073709551616",
        ] {
            assert_eq!(parse_unsatisfied_total(value), None);
        }
    }

    #[test]
    fn parse_content_range_rejects_invalid_ranges() {
        assert_eq!(parse_content_range("bytes 0-9/10"), Some((0, 9, Some(10))));
        assert_eq!(parse_content_range("bytes 5-5/*"), Some((5, 5, None)));
        // Found by the Kani trial: these were accepted and turned into 1-byte or past-end reads.
        assert_eq!(parse_content_range("bytes 9-0/1"), None);
        assert_eq!(parse_content_range("bytes 0-5/5"), None);
        assert_eq!(parse_content_range("bytes 9-0/*"), None);
    }

    #[test]
    fn parse_http_date_formats() {
        // RFC 9110 §5.6.7 examples all represent 1994-11-06 08:49:37 GMT (784111777).
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 1994"),
            Some(784_111_777)
        );
        // 2000+ two-digit year in RFC 850.
        assert_eq!(
            parse_http_date("Wednesday, 21-Oct-15 07:28:00 GMT"),
            parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT")
        );
        // Invalid inputs return None.
        assert_eq!(parse_http_date(""), None);
        assert_eq!(parse_http_date("not a date"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 PST"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 25:00:00 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT extra"), None);
        // Out-of-range years from a server must not overflow the day arithmetic.
        assert_eq!(
            parse_http_date("Sun, 06 Nov 99999999999999999 08:49:37 GMT"),
            None
        );
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 9223372036854775807"),
            None
        );
        assert_eq!(
            parse_http_date("Fri, 31 Dec 9999 23:59:59 GMT"),
            Some(253_402_300_799)
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves that `days_from_civil(year, month, day)` never panics or overflows for any
    /// `year in 1970..=9999`, `month in 1..=12`, `day in 1..=31` (the exact range validated
    /// by `parse_http_date`), always returns `Some(days)` with `0 <= days <= 2_932_896`
    /// (1970-01-01 through 9999-12-31), and that the final Unix-second calculation
    /// `(days as u64) * 86_400 + hour * 3_600 + min * 60 + sec` never overflows `u64` and
    /// stays `<= 253_402_300_800` (9999-12-31 23:59:60).
    ///
    /// Note: full string-level harnesses for `parse_content_range` and `parse_http_date`
    /// were skipped in the Kani trial because CBMC symbolic execution blows up unwinding
    /// `std::str` (`run_utf8_validation`, `str::trim`/`char::is_whitespace`, and
    /// `core::slice::memchr::memchr_aligned::runtime`).
    #[kani::proof]
    fn kani_days_from_civil() {
        let year: i64 = kani::any();
        let month: u32 = kani::any();
        let day: u32 = kani::any();
        let hour: u64 = kani::any();
        let min: u64 = kani::any();
        let sec: u64 = kani::any();

        kani::assume((1970..=9999).contains(&year));
        kani::assume((1..=12).contains(&month));
        kani::assume((1..=31).contains(&day));
        kani::assume(hour <= 23);
        kani::assume(min <= 59);
        kani::assume(sec <= 60);

        let days = days_from_civil(year, month, day).unwrap();
        assert!(days >= 0);
        assert!(days <= 2_932_896);
        let ts = (days as u64) * 86_400 + hour * 3_600 + min * 60 + sec;
        assert!(ts <= 253_402_300_800);
    }
}
