// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use huitzil_container::isobmff::FragmentedMp4Demuxer;
use huitzil_container::matroska::MkvDemuxer;
use huitzil_container::mpegts::TsDemuxer;
use huitzil_core::{
    ByteSource, HeapAllocator, HintPriority, IoError, Limits, Packet, TransportHint,
};
use huitzil_transport_http::{
    AuthProvider, HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, HttpSource, Interrupter,
    Mode, RetryPolicy,
};

/// Configurable local HTTP/1.1 test server.
struct TestServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicU64>,
    connections: Arc<AtomicU64>,
    accept: Option<JoinHandle<()>>,
}

/// Range start offset and the flag that releases its body.
type Gate = (usize, Arc<AtomicBool>);

#[derive(Clone)]
struct ServerBehavior {
    behavior: own::Behavior,
    before_headers: Option<Gate>,
    gate_prefix: usize,
    connection_ranges: Arc<std::sync::Mutex<Vec<(u64, String)>>>,
    parking: Option<Arc<parking::Traffic>>,
    redirects: Option<redirects::Script>,
    // Keep the spare out of demand fault scripts, regardless of arrival order.
    isolate_spare: bool,
    demand_requests: Arc<AtomicU64>,
    warm_auth: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    await_spare: bool,
    await_second: bool,
    suffix_fault: Option<open_tail::Fault>,
    data: Arc<Vec<u8>>,
    range_supported: bool,
    rtt: Duration,
    /// Drop connection after sending this many body bytes (on the first `drop_times` requests).
    drop_after_bytes: Option<usize>,
    drop_times: Arc<AtomicUsize>,
    /// Return 503 with Retry-After for the first `fail_503_times` requests.
    fail_503_times: Arc<AtomicUsize>,
    retry_after_secs: u64,
    /// Always return 401 Unauthorized.
    always_401: bool,
    /// Send fewer bytes than Content-Length on the first `short_body_times` requests.
    short_body_bytes: Option<usize>,
    short_body_times: Arc<AtomicUsize>,
    /// Stall before responding (for cancel latency tests).
    stall_after_first: bool,
    /// Send chunked response and close mid-chunk (without terminating 0-chunk) on matching requests.
    chunked_cut_after_bytes: Option<usize>,
    chunked_cut_times: Arc<AtomicUsize>,
    /// Strong ETag sent on responses. If `etag_change_after` is Some(N), switches to `etag_v2` after N requests.
    etag: Option<String>,
    etag_v2: Option<String>,
    etag_change_after: Option<u64>,
    /// Last-Modified header sent on responses.
    last_modified: Option<String>,
    /// Alternate Last-Modified after `last_modified_change_after` requests.
    last_modified_v2: Option<String>,
    last_modified_change_after: Option<u64>,
    /// Date header sent on responses.
    date: Option<String>,
    /// Drop ETag and Last-Modified headers after `drop_validators_after` requests.
    drop_validators_after: Option<u64>,
    /// Alternate body data (possibly different length) served after `data_change_after` requests.
    data_v2: Option<Arc<Vec<u8>>>,
    data_change_after: Option<u64>,
    /// When true, a Range request with a stale `If-Range` date (not matching active Last-Modified)
    /// receives `200 OK` with the full body.
    honour_if_range_date: bool,
    /// Return 200 OK instead of 206 on Range requests after `force_200_after` requests.
    force_200_after: Option<u64>,
    /// Record the last `If-Range` header seen by the server.
    seen_if_range: Arc<std::sync::Mutex<Option<String>>>,
    /// Required `Authorization` header value; if set and mismatched, returns 401.
    required_auth: Arc<std::sync::Mutex<Option<String>>>,
    /// Fixed error status (e.g. 403/404/410/416) returned after `status_after` requests.
    fixed_status: Option<u16>,
    fixed_status_after: u64,
    /// Return 503 until this `Instant` is reached (time-based outage).
    outage_until: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Keep connections alive instead of sending `Connection: close`, and close idle sockets after this timeout.
    keep_alive_idle: Option<Duration>,
    /// Stall mid-body after sending `mid_body_stall_after` bytes, for `mid_body_stall_dur`, `mid_body_stall_times` times.
    mid_body_stall_after: Option<usize>,
    mid_body_stall_dur: Duration,
    warm_gate: Option<Arc<AtomicBool>>,
    completed_range_bytes: Arc<AtomicUsize>,
    release_body: Option<Arc<AtomicBool>>,
    clean_chunked_short: bool,
    mid_body_stall_times: Arc<AtomicUsize>,
    /// Send the body in 1 KiB pieces with this pause between them (a slow but steady link).
    body_piece_delay: Duration,
    /// Record every `Authorization` header seen on incoming requests.
    seen_auths: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    /// Record every `Range` header seen on incoming requests.
    seen_ranges: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    /// After `after` requests, serve 206 responses starting at `forced_start` instead of the requested start.
    wrong_range_start_after: Option<(u64, usize)>,
    /// Extend each 206 past the requested range end by this many bytes (with matching headers).
    overlong_extra: Arc<AtomicUsize>,
    /// Send `*` as the Content-Range total.
    unknown_total: bool,
    range_cap: Option<usize>,
    /// Send 206 responses without Content-Length or Content-Range; the close ends the body.
    no_length: bool,
    /// Pause the 206 body for a range starting at this byte offset after 123 bytes, until the flag is set (once per gate).
    gates: Arc<std::sync::Mutex<Vec<Gate>>>,
}

impl ServerBehavior {
    fn new(data: Vec<u8>) -> Self {
        Self {
            behavior: Default::default(),
            before_headers: None,
            gate_prefix: 123,
            connection_ranges: Default::default(),
            parking: None,
            redirects: None,
            isolate_spare: false,
            demand_requests: Arc::default(),
            warm_auth: Arc::default(),
            await_spare: false,
            await_second: false,
            suffix_fault: None,
            data: Arc::new(data),
            range_supported: true,
            rtt: Duration::ZERO,
            drop_after_bytes: None,
            drop_times: Arc::new(AtomicUsize::new(0)),
            fail_503_times: Arc::new(AtomicUsize::new(0)),
            retry_after_secs: 0,
            always_401: false,
            short_body_bytes: None,
            short_body_times: Arc::new(AtomicUsize::new(0)),
            stall_after_first: false,
            chunked_cut_after_bytes: None,
            chunked_cut_times: Arc::new(AtomicUsize::new(0)),
            etag: None,
            etag_v2: None,
            etag_change_after: None,
            last_modified: None,
            last_modified_v2: None,
            last_modified_change_after: None,
            date: None,
            drop_validators_after: None,
            data_v2: None,
            data_change_after: None,
            honour_if_range_date: false,
            force_200_after: None,
            seen_if_range: Arc::new(std::sync::Mutex::new(None)),
            required_auth: Arc::new(std::sync::Mutex::new(None)),
            fixed_status: None,
            fixed_status_after: 0,
            outage_until: Arc::new(std::sync::Mutex::new(None)),
            keep_alive_idle: None,
            mid_body_stall_after: None,
            mid_body_stall_dur: Duration::ZERO,
            warm_gate: None,
            completed_range_bytes: Arc::default(),
            release_body: None,
            clean_chunked_short: false,
            mid_body_stall_times: Arc::new(AtomicUsize::new(0)),
            body_piece_delay: Duration::ZERO,
            seen_auths: Arc::new(std::sync::Mutex::new(Vec::new())),
            seen_ranges: Arc::new(std::sync::Mutex::new(Vec::new())),
            wrong_range_start_after: None,
            overlong_extra: Arc::new(AtomicUsize::new(0)),
            unknown_total: false,
            range_cap: None,
            no_length: false,
            gates: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
}

impl TestServer {
    fn scripted(mut behavior: ServerBehavior) -> Self {
        behavior.isolate_spare = true;
        Self::start(behavior)
    }

    fn start(behavior: ServerBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicU64::new(0));
        let connections = Arc::new(AtomicU64::new(0));
        let stop_c = Arc::clone(&stop);
        let req_c = Arc::clone(&requests);
        let conn_c = Arc::clone(&connections);
        let accept = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_c.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let connection = conn_c.fetch_add(1, Ordering::SeqCst);
                let b = behavior.clone();
                let s = Arc::clone(&stop_c);
                let r = Arc::clone(&req_c);
                thread::spawn(move || {
                    let _ = handle_conn(stream, b, s, r, connection);
                });
            }
        });
        Self {
            addr,
            stop,
            requests,
            connections,
            accept: Some(accept),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/media", self.addr)
    }

    fn requests(&self) -> u64 {
        self.requests.load(Ordering::SeqCst)
    }

    fn connections(&self) -> u64 {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }
}

fn parse_range_header(val: &str, total: usize) -> Option<(usize, usize)> {
    let rest = val.trim().strip_prefix("bytes=")?;
    let (a, b) = rest.split_once('-')?;
    if a.is_empty() {
        return Some((total.saturating_sub(b.parse().ok()?), total));
    }
    let start: usize = a.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if b.trim().is_empty() {
        total
    } else {
        let e: usize = b.trim().parse().ok()?;
        (e + 1).min(total)
    };
    if start >= end {
        return None;
    }
    Some((start, end))
}

fn handle_conn(
    mut stream: TcpStream,
    b: ServerBehavior,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicU64>,
    connection: u64,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    if let Some(idle) = b.keep_alive_idle {
        // A new connection isn't idle yet, even if a busy machine holds its first request up.
        let _ = stream.set_read_timeout(Some(idle.max(Duration::from_secs(5))));
    }
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut answers = 0;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut first = String::new();
        match reader.read_line(&mut first) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(_) => {
                // Idle keep-alive timeout or peer closed.
                let _ = stream.shutdown(Shutdown::Both);
                return Ok(());
            }
        }
        let mut range_hdr = None;
        let mut hop = redirects::Hop::default();
        let mut auth_hdr = None;
        let mut if_range_hdr = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                hop.observe(k, v);
                if k.eq_ignore_ascii_case("range") {
                    range_hdr = Some(v.to_string());
                } else if k.eq_ignore_ascii_case("authorization") {
                    auth_hdr = Some(v.to_string());
                } else if k.eq_ignore_ascii_case("if-range") {
                    if_range_hdr = Some(v.to_string());
                }
            }
        }

        if let Some(limit) = b.behavior.limit
            && answers == 0
            && b.behavior.attempts.fetch_add(1, Ordering::Relaxed) >= 2
        {
            return limit.reject(&mut stream);
        }
        if let Some(ir) = &if_range_hdr {
            *b.seen_if_range.lock().expect("lock") = Some(ir.clone());
        }
        b.seen_auths.lock().expect("lock").push(auth_hdr.clone());
        if let Some(traffic) = &b.parking {
            traffic.observe(range_hdr.as_deref());
        }
        if let Some(range) = &range_hdr {
            b.connection_ranges
                .lock()
                .unwrap()
                .push((connection, range.clone()));
        }
        b.seen_ranges.lock().expect("lock").push(range_hdr.clone());

        requests.fetch_add(1, Ordering::SeqCst);
        if let Some(script) = &b.redirects
            && script.respond(&mut stream, &first, hop)?
        {
            return Ok(());
        }
        if b.await_second && range_hdr.as_deref() == Some("bytes=0-655359") {
            wait_for_cache(|| b.seen_ranges.lock().unwrap().len() >= 2);
        }
        if b.behavior.await_end && range_hdr.as_deref() == Some("bytes=0-655359") {
            let end = |r: &Option<String>| r.as_ref().is_some_and(|r| r.starts_with("bytes=-"));
            wait_for_cache(|| b.seen_ranges.lock().unwrap().iter().any(end));
        }
        if let Some(fault) = b.suffix_fault
            && range_hdr
                .as_deref()
                .is_some_and(|r| r.starts_with("bytes=-"))
            && !first.contains("/redirected")
        {
            return open_tail::fault_response(&mut stream, &b, fault);
        }
        let warm = range_hdr.as_deref() == Some("bytes=0-0") && b.isolate_spare;
        let req_num = if warm {
            b.warm_auth.lock().unwrap().push(auth_hdr.clone());
            0
        } else {
            if b.await_spare {
                wait_for_cache(|| !b.warm_auth.lock().unwrap().is_empty());
            }
            b.demand_requests.fetch_add(1, Ordering::SeqCst) + 1
        };
        if let Some(gate) = &b.warm_gate
            && range_hdr.as_deref() == Some("bytes=0-0")
        {
            wait_for_cache(|| gate.load(Ordering::SeqCst));
        }
        if !b.rtt.is_zero() {
            thread::sleep(b.rtt);
        }

        if b.stall_after_first && req_num > 1 {
            // Stall until server stops.
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(20));
            }
            return Ok(());
        }

        if b.always_401 {
            stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            return Ok(());
        }

        if let Some(req_auth) = b.required_auth.lock().expect("lock").clone()
            && auth_hdr.as_deref() != Some(req_auth.as_str())
        {
            stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            return Ok(());
        }

        if warm {
            // Deliberately distinct validator. Only the real probe may seed If-Range.
            write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nETag: \"spare\"\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
                b.data.len()
            )?;
            stream.write_all(&b.data[..1])?;
            return Ok(());
        }
        if let Some(status) = b.fixed_status
            && req_num > b.fixed_status_after
        {
            let resp = format!(
                "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes())?;
            return Ok(());
        }

        let in_outage = b
            .outage_until
            .lock()
            .expect("lock")
            .is_some_and(|until| Instant::now() < until);
        if in_outage {
            stream.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            return Ok(());
        }
        if b.fail_503_times
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                if v > 0 { Some(v - 1) } else { None }
            })
            .is_ok()
        {
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                b.retry_after_secs
            );
            stream.write_all(resp.as_bytes())?;
            return Ok(());
        }

        let mut extra_hdrs = String::new();
        let drop_validators = b.drop_validators_after.is_some_and(|n| req_num > n);
        let active_etag = if drop_validators {
            None
        } else {
            match (&b.etag, &b.etag_v2, b.etag_change_after) {
                (_, Some(v2), Some(n)) if req_num > n => Some(v2.as_str()),
                (Some(v1), _, _) => Some(v1.as_str()),
                _ => None,
            }
        };
        if let Some(et) = active_etag {
            extra_hdrs.push_str(&format!("ETag: {et}\r\n"));
        }
        let active_lm = if drop_validators {
            None
        } else {
            match (
                &b.last_modified,
                &b.last_modified_v2,
                b.last_modified_change_after,
            ) {
                (_, Some(v2), Some(n)) if req_num > n => Some(v2.as_str()),
                (Some(v1), _, _) => Some(v1.as_str()),
                _ => None,
            }
        };
        if let Some(lm) = active_lm {
            extra_hdrs.push_str(&format!("Last-Modified: {lm}\r\n"));
        }
        if let Some(d) = &b.date {
            extra_hdrs.push_str(&format!("Date: {d}\r\n"));
        }

        answers += 1;
        if let Some(idle) = b.keep_alive_idle {
            let _ = stream.set_read_timeout(Some(idle));
        }
        if b.behavior.silent && answers > 1 {
            std::io::copy(&mut reader, &mut std::io::sink())?;
            return Ok(());
        }
        let closing = b.behavior.announce == answers;

        if b.behavior.busy && req_num.is_multiple_of(5) {
            write!(
                stream,
                "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            return Ok(());
        }
        let conn_hdr = if b.keep_alive_idle.is_some() && !closing {
            "Connection: keep-alive"
        } else {
            "Connection: close"
        };

        let active_data: &[u8] = match (&b.data_v2, b.data_change_after) {
            (Some(v2), Some(n)) if req_num > n => v2.as_slice(),
            _ => b.data.as_slice(),
        };
        let total = active_data.len();

        // Chunked cut-off mode: send Transfer-Encoding: chunked and close mid-chunk without 0\r\n\r\n.
        if let Some(cut_at) = b.chunked_cut_after_bytes
            && b.chunked_cut_times
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                    if v > 0 { Some(v - 1) } else { None }
                })
                .is_ok()
        {
            let (start, end) = if b.range_supported {
                range_hdr
                    .as_deref()
                    .and_then(|r| parse_range_header(r, total))
                    .unwrap_or((0, total))
            } else {
                (0, total)
            };
            let status_line = if b.range_supported && range_hdr.is_some() {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\n",
                    end - 1
                )
            } else {
                "HTTP/1.1 200 OK\r\n".to_string()
            };
            let resp = format!(
                "{status_line}{extra_hdrs}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes())?;
            let avail = (end - start).min(cut_at);
            // Declare a chunk larger than what we actually write, then close mid-chunk.
            let declared = avail + 64;
            let chunk_hdr = format!("{declared:x}\r\n");
            stream.write_all(chunk_hdr.as_bytes())?;
            stream.write_all(&b.data[start..start + avail])?;
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }

        let stale_if_range_date = b.honour_if_range_date
            && if_range_hdr
                .as_deref()
                .is_some_and(|ir| active_lm.is_some_and(|lm| ir != lm))
            || b.behavior.doubts_dates && if_range_hdr.as_deref().is_some_and(|v| !v.contains('"'));
        let force_200 = b.force_200_after.is_some_and(|n| req_num > n) || stale_if_range_date;
        if !b.range_supported || range_hdr.is_none() || force_200 {
            let to_send = if let Some(limit) = b.drop_after_bytes
                && b.drop_times
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                        if v > 0 { Some(v - 1) } else { None }
                    })
                    .is_ok()
            {
                limit.min(total)
            } else {
                total
            };
            let keep_alive = b.keep_alive_idle.is_some() && to_send == total;
            let hdr_conn = if keep_alive {
                "Connection: keep-alive"
            } else {
                "Connection: close"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\n{extra_hdrs}Content-Length: {total}\r\n{hdr_conn}\r\n\r\n"
            );
            stream.write_all(resp.as_bytes())?;
            write_with_optional_stall(&mut stream, &active_data[..to_send], &b)?;
            if keep_alive {
                continue;
            }
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }

        let Some((mut start, mut end)) = range_hdr
            .as_deref()
            .and_then(|r| parse_range_header(r, total))
        else {
            let resp = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\n{conn_hdr}\r\n\r\n"
            );
            stream.write_all(resp.as_bytes())?;
            if b.keep_alive_idle.is_some() {
                continue;
            }
            return Ok(());
        };

        if let Some((at, release)) = &b.before_headers
            && start == *at
        {
            wait_for_cache(|| release.load(Ordering::Acquire));
        }
        if let Some((after, forced_start)) = b.wrong_range_start_after
            && req_num > after
            && forced_start < total
        {
            let req_len = end - start;
            start = forced_start;
            end = (forced_start + req_len).min(total);
        }
        end = (end + b.overlong_extra.load(Ordering::SeqCst)).min(total);

        if let Some(cap) = b.range_cap {
            end = end.min(start + cap);
        }
        if let Some(cap) = b.behavior.cap.filter(|_| start > 0) {
            end = end.min(start + cap);
        }
        let len = end - start;
        if b.clean_chunked_short && b.short_body_times.swap(0, Ordering::SeqCst) > 0 {
            let n = b.short_body_bytes.unwrap().min(len);
            write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{n:x}\r\n",
                end - 1
            )?;
            stream.write_all(&active_data[start..start + n])?;
            if b.behavior.unterminated.swap(false, Ordering::AcqRel) {
                return Ok(());
            }
            stream.write_all(b"\r\n0\r\n\r\n")?;
            return Ok(());
        }
        let total_hdr = if b.unknown_total {
            "*".to_string()
        } else {
            total.to_string()
        };
        if b.behavior.oversized && req_num > 1 {
            extra_hdrs.push_str(&format!("X-Pad: {}\r\n", "a".repeat(70 << 10)));
        }
        let resp = if b.no_length || (b.behavior.missing && req_num > 1) {
            format!("HTTP/1.1 206 Partial Content\r\n{extra_hdrs}Connection: close\r\n\r\n")
        } else {
            format!(
                "HTTP/1.1 206 Partial Content\r\n{extra_hdrs}Content-Range: bytes {start}-{}/{total_hdr}\r\nContent-Length: {len}\r\n{conn_hdr}\r\n\r\n",
                end - 1
            )
        };
        // Chosen before the header goes out. After that the client sends its next requests.
        let mut send_len = len;
        let mut force_close = false;
        if let Some(limit) = b.drop_after_bytes
            && b.drop_times
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                    if v > 0 { Some(v - 1) } else { None }
                })
                .is_ok()
        {
            send_len = limit.min(len);
            force_close = true;
        } else if let Some(limit) = b.short_body_bytes
            && b.short_body_times
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                    if v > 0 { Some(v - 1) } else { None }
                })
                .is_ok()
        {
            send_len = limit.min(len);
            force_close = true;
        }
        stream.write_all(resp.as_bytes())?;

        let gate = {
            let mut gates = b.gates.lock().expect("lock");
            gates
                .iter()
                .position(|(at, _)| *at == start)
                .map(|i| gates.remove(i).1)
        };
        let body = &active_data[start..start + send_len];
        if b.behavior.forget
            && start == 0
            && send_len == 640 << 10
            && !b.behavior.forgotten.load(Ordering::Acquire)
        {
            // Hold back one byte until a second GET arrives on this socket.
            stream.write_all(&body[..send_len - 1])?;
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    return Ok(());
                }
                if line == "\r\n" {
                    break;
                }
            }
            b.behavior.forgotten.store(true, Ordering::Release);
            stream.write_all(&body[send_len - 1..])?;
            let _ = std::io::copy(&mut reader, &mut std::io::sink());
            return Ok(());
        }
        if let Some(gate) = gate {
            if let Some(traffic) = &b.parking {
                *traffic.gated.lock().unwrap() = Some(stream.try_clone()?);
            }
            let first = body.len().min(b.gate_prefix);
            stream.write_all(&body[..first])?;
            let _ = stream.flush();
            wait_for_cache(|| gate.load(Ordering::SeqCst));
            let _ = stream.write_all(&body[first..]);
        } else {
            if let Some(traffic) = &b.parking {
                let mut pending = body;
                while !pending.is_empty() {
                    let n = stream.write(&pending[..pending.len().min(65536)])?;
                    if n == 0 {
                        break;
                    }
                    traffic.sent.fetch_add(n, Ordering::Relaxed);
                    pending = &pending[n..];
                }
            } else if b.behavior.uneven {
                own::limits::uneven(&mut stream, body, connection)?;
            } else {
                write_with_optional_stall(&mut stream, body, &b)?;
            }
            b.completed_range_bytes
                .fetch_add(body.len(), Ordering::SeqCst);
        }
        let _ = stream.flush();
        if closing
            || answers == b.behavior.unannounced
            || force_close
            || b.no_length
            || b.keep_alive_idle.is_none()
        {
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
    }
}

fn write_with_optional_stall(
    stream: &mut TcpStream,
    slice: &[u8],
    b: &ServerBehavior,
) -> std::io::Result<()> {
    if let Some(stall_at) = b.mid_body_stall_after
        && slice.len() > stall_at
        && b.mid_body_stall_times
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                if v > 0 { Some(v - 1) } else { None }
            })
            .is_ok()
    {
        stream.write_all(&slice[..stall_at])?;
        let _ = stream.flush();
        if let Some(release) = &b.release_body {
            wait_for_cache(|| release.load(Ordering::SeqCst));
        } else {
            thread::sleep(b.mid_body_stall_dur);
        }
        let _ = stream.write_all(&slice[stall_at..]);
        return Ok(());
    }
    if b.behavior.limit.is_some() {
        return own::limits::paced(stream, slice, 16 << 10);
    }
    if !b.body_piece_delay.is_zero() {
        for piece in slice.chunks(1024) {
            stream.write_all(piece)?;
            let _ = stream.flush();
            thread::sleep(b.body_piece_delay);
        }
        return Ok(());
    }
    stream.write_all(slice)
}

fn synthetic_data(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + 17) & 0xff) as u8).collect()
}

fn fast_retry() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 4,
        backoff_base_ms: 10,
        backoff_cap_ms: 50,
        total_window_ms: 2_000,
        progress_reset_bytes: 512 * 1024,
        ..Default::default()
    }
}

#[test]
fn ranged_random_offsets_byte_exact() {
    let data = synthetic_data(128 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data.clone()));
    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 8 * 1024;
    cfg.cache_blocks = 4;
    cfg.prefetch_blocks = 1;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    assert!(src.seekable());
    assert_eq!(src.size(), Some(data.len() as u64));

    let offsets = [0usize, 13, 8190, 40_000, 120_000, 500, 128 * 1024 - 17];
    for &off in &offsets {
        let mut buf = vec![0u8; 300];
        let n = src.read_at(off as u64, &mut buf).expect("read");
        assert!(n > 0);
        assert_eq!(&buf[..n], &data[off..off + n]);
    }
    // Past EOF returns 0.
    let mut buf = [0u8; 16];
    assert_eq!(src.read_at(data.len() as u64, &mut buf).expect("eof"), 0);
}

#[test]
fn coalesced_misses_and_will_read_prefetch() {
    let data = synthetic_data(64 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.rtt = Duration::from_millis(20);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.cache_blocks = 8;
    cfg.prefetch_blocks = 0;
    cfg.fetch_threads = 2;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    // Open fetched block 0.
    assert_eq!(srv.requests(), 1);

    // Send duplicate WillRead hints for block 2; should coalesce into 1 request.
    src.hint(TransportHint::WillRead {
        offset: 16 * 1024,
        len: 8 * 1024,
        priority: HintPriority::Now,
    });
    src.hint(TransportHint::WillRead {
        offset: 16 * 1024,
        len: 8 * 1024,
        priority: HintPriority::Soon,
    });

    // Wait for the actual prefetch even when the worker is slow to start.
    wait_for_cache(|| src.stats().cached_bytes == 16 * 1024);
    let mut buf = vec![0u8; 1024];
    let n = src.read_at(16 * 1024, &mut buf).expect("read");
    assert_eq!(&buf[..n], &data[16 * 1024..16 * 1024 + n]);
    assert!(src.stats().cache_hits >= 1);
    assert_eq!(srv.requests(), 2); // 1 for open + 1 coalesced for block 2
}

#[test]
fn pinned_index_at_survives_lru_eviction() {
    let data = synthetic_data(64 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data.clone()));
    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 4 * 1024;
    cfg.cache_blocks = 2; // Tiny LRU
    cfg.prefetch_blocks = 0;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");

    // Pin block 15 (the tail index).
    src.hint(TransportHint::IndexAt {
        offset: 15 * 4096,
        len: 4096,
    });
    thread::sleep(Duration::from_millis(50));

    // Read 4 other blocks to churn the 2-block LRU completely.
    let mut buf = [0u8; 64];
    for blk in 1..=4u64 {
        let _ = src.read_at(blk * 4096, &mut buf).expect("read");
    }

    let reqs_before = srv.requests();
    let n = src.read_at(15 * 4096, &mut buf).expect("read index");
    assert_eq!(&buf[..n], &data[15 * 4096..15 * 4096 + n]);
    // Must be served from pinned cache with zero new requests.
    assert_eq!(srv.requests(), reqs_before);

    // Two SeekTarget hints expire the pin.
    src.hint(TransportHint::SeekTarget {
        offset: 4096,
        len: 4096,
    });
    src.hint(TransportHint::SeekTarget {
        offset: 8192,
        len: 4096,
    });
}

#[test]
fn sequential_hint_switches_to_streaming_and_reconnects_on_drop() {
    let data = synthetic_data(128 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    // Drop the sequential stream once after 20 KiB.
    b.drop_after_bytes = Some(20 * 1024);
    b.drop_times = Arc::new(AtomicUsize::new(0)); // Enable after open
    let drop_times = Arc::clone(&b.drop_times);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.warm_open_connection = false;
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.cache_blocks = 4;
    cfg.prefetch_blocks = 0;
    cfg.stream_buffer = 32 * 1024;
    cfg.retry = fast_retry();

    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    // Read block 0 (already cached from open).
    let mut out = vec![0u8; 8 * 1024];
    let n = src.read_at(0, &mut out).expect("read 0");
    assert_eq!(n, 8 * 1024);

    // Arm one drop for the upcoming sequential stream, then emit Sequential.
    drop_times.store(1, Ordering::SeqCst);
    src.hint(TransportHint::Sequential);

    let mut pos = n;
    let mut chunk = [0u8; 4096];
    while pos < data.len() {
        let got = src.read_at(pos as u64, &mut chunk).expect("seq read");
        if got == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..got]);
        pos += got;
    }
    assert_eq!(out, data);
    // 1 open + 1 initial sequential + 1 reconnect = 3 requests (vs 16 block requests).
    assert_eq!(srv.requests(), 3);
    assert_eq!(src.stats().reconnects, 1);
}

#[test]
fn retry_on_503_with_retry_after() {
    for reuse in [false, true] {
        check_retry_on_503_with_retry_after(reuse);
    }
}

fn check_retry_on_503_with_retry_after(reuse: bool) {
    let data = synthetic_data(16 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.fail_503_times = Arc::new(AtomicUsize::new(2));
    b.retry_after_secs = 0;
    b.await_spare = reuse;
    let srv = TestServer::scripted(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.block_size = 16 * 1024;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open after 503 retries");
    assert_eq!(src.stats().retries, 2);
    assert_eq!(srv.requests(), 3 + u64::from(reuse));
    let mut buf = vec![0u8; 16 * 1024];
    let n = src.read_at(0, &mut buf).expect("read");
    assert_eq!(&buf[..n], &data[..]);
}

#[test]
fn no_retry_on_401_and_no_header_leak() {
    for reuse in [false, true] {
        check_no_retry_on_401_and_no_header_leak(reuse);
    }
}

fn check_no_retry_on_401_and_no_header_leak(reuse: bool) {
    let data = synthetic_data(4096);
    let mut b = ServerBehavior::new(data);
    b.always_401 = true;
    b.await_spare = reuse;
    let srv = TestServer::scripted(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.headers
        .push(("Authorization".into(), "Bearer super-secret-token".into()));
    cfg.retry = fast_retry();
    let err = match HttpSource::open(cfg, Mode::Auto) {
        Ok(_) => panic!("expected 401 error"),
        Err(e) => e,
    };
    assert_eq!(srv.requests(), 1 + u64::from(reuse));
    let msg = err.to_string();
    assert!(msg.contains("401"), "unexpected error: {msg}");
    assert!(!msg.contains("super-secret-token"), "leaked header: {msg}");
}

#[test]
fn short_body_is_retried_at_right_offset() {
    for reuse in [false, true] {
        check_short_body_is_retried_at_right_offset(reuse);
    }
}

fn check_short_body_is_retried_at_right_offset(reuse: bool) {
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.short_body_bytes = Some(if reuse { 8192 + 3000 } else { 3000 });
    let short_times = Arc::clone(&b.short_body_times);
    if reuse {
        short_times.store(1, Ordering::SeqCst);
    }
    let ranges = b.seen_ranges.clone();
    let srv = TestServer::scripted(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");

    if !reuse {
        short_times.store(1, Ordering::SeqCst);
    }
    let mut buf = vec![0u8; 8 * 1024];
    let mut pos = 0;
    while pos < buf.len() {
        let n = src
            .read_at(8192 + pos as u64, &mut buf[pos..])
            .expect("read");
        assert!(n > 0);
        pos += n;
    }
    assert_eq!(buf, data[8192..16384]);
    assert!(src.stats().retries >= 1);
    assert!(
        ranges
            .lock()
            .unwrap()
            .contains(&Some("bytes=11192-16383".into()))
    );
}

#[test]
fn cancel_returns_promptly() {
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data);
    b.stall_after_first = true;
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.read_timeout_ms = 5_000;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let handle = src.cancel_handle();

    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        let start = Instant::now();
        handle.cancel();
        start
    });

    let mut buf = [0u8; 64];
    let err = src.read_at(16 * 1024, &mut buf).unwrap_err();
    let end = Instant::now();
    let elapsed = end - t.join().unwrap();

    assert_eq!(err, IoError::Aborted);
    assert!(src.aborted());
    assert!(
        elapsed < Duration::from_millis(400),
        "cancel took too long: {elapsed:?}"
    );
}

#[test]
fn progressive_and_auto_fallback_and_backwards_error() {
    let data = synthetic_data(64 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.range_supported = false;
    let srv = TestServer::start(b);

    // Auto falls back to progressive on 200 OK without a second request.
    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.stream_buffer = 16 * 1024;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    assert!(!src.seekable());
    assert_eq!(src.size(), Some(data.len() as u64));
    assert_eq!(srv.requests(), 1);

    // Forward skip works.
    let mut buf = [0u8; 100];
    let n = src.read_at(500, &mut buf).expect("skip read");
    assert_eq!(&buf[..n], &data[500..500 + n]);

    // Backwards read returns an IoError, does not panic.
    let err = src.read_at(100, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(_)));

    // Read the rest to EOF.
    let mut pos = 500 + n;
    let mut rest = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let got = src.read_at(pos as u64, &mut chunk).expect("read");
        if got == 0 {
            break;
        }
        rest.extend_from_slice(&chunk[..got]);
        pos += got;
    }
    assert_eq!(rest, data[500 + n..]);
    assert_eq!(srv.requests(), 1);
}

#[test]
fn memory_bound_enforced() {
    let data = synthetic_data(128 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data));
    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 8 * 1024;
    cfg.cache_blocks = 3; // 24 KiB max
    cfg.prefetch_blocks = 0;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");

    let mut buf = [0u8; 64];
    for blk in 0..16u64 {
        let _ = src.read_at(blk * 8192, &mut buf).expect("read");
        assert!(
            src.stats().cached_bytes <= 3 * 8192,
            "cached_bytes {} exceeded bound {}",
            src.stats().cached_bytes,
            3 * 8192
        );
    }
}

/// Wrapper that drops all hints to verify hints are strictly advisory.
struct NoHintSource(HttpSource);

impl ByteSource for NoHintSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.0.read_at(offset, buf)
    }
    fn size(&self) -> Option<u64> {
        self.0.size()
    }
    fn seekable(&self) -> bool {
        self.0.seekable()
    }
    fn aborted(&self) -> bool {
        self.0.aborted()
    }
    fn hint(&mut self, _hint: TransportHint) {}
}

struct SliceSource {
    data: Vec<u8>,
    seekable: bool,
}

impl ByteSource for SliceSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let off = offset as usize;
        if off >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - off);
        buf[..n].copy_from_slice(&self.data[off..off + n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }
    fn seekable(&self) -> bool {
        self.seekable
    }
}

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../huitzil-container/tests/fixtures")
        .join(rel)
}

fn demux_mp4<S: ByteSource>(src: S) -> Vec<Packet> {
    let mut d =
        FragmentedMp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("mp4 open");
    let mut out = Vec::new();
    while let Some(p) = d.read_packet().expect("mp4 read") {
        out.push(p);
    }
    out
}

fn demux_ts<S: ByteSource>(src: S) -> Vec<Packet> {
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("ts open");
    let mut out = Vec::new();
    while let Some(p) = d.read_packet().expect("ts read") {
        out.push(p);
    }
    out
}

fn demux_mkv<S: ByteSource>(src: S) -> Vec<Packet> {
    let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).expect("mkv open");
    let mut out = Vec::new();
    while let Some(p) = d.read_packet().expect("mkv read") {
        out.push(p);
    }
    out
}

#[test]
fn end_to_end_demuxers_match_direct_reads() {
    let mp4_bytes = std::fs::read(fixture("tiny_h264_aac.mp4")).expect("read mp4");
    let ts_bytes = std::fs::read(fixture("ts/ts_h264_aac.ts")).expect("read ts");
    let mkv_bytes = std::fs::read(fixture("mkv/mkv_h264_aac.mkv")).expect("read mkv");

    // 1. MP4: ranged, progressive, and hints-ignored.
    let direct_mp4_ranged = demux_mp4(SliceSource {
        data: mp4_bytes.clone(),
        seekable: true,
    });
    let direct_mp4_prog = demux_mp4(SliceSource {
        data: mp4_bytes.clone(),
        seekable: false,
    });
    let srv = TestServer::start(ServerBehavior::new(mp4_bytes));
    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 4096;
    assert_eq!(
        demux_mp4(HttpSource::open(cfg.clone(), Mode::Auto).expect("open")),
        direct_mp4_ranged
    );
    assert_eq!(
        demux_mp4(NoHintSource(
            HttpSource::open(cfg.clone(), Mode::Auto).expect("open")
        )),
        direct_mp4_ranged
    );
    assert_eq!(
        demux_mp4(HttpSource::open(cfg, Mode::Progressive).expect("open")),
        direct_mp4_prog
    );

    // 2. MPEG-TS: ranged and progressive.
    let direct_ts_ranged = demux_ts(SliceSource {
        data: ts_bytes.clone(),
        seekable: true,
    });
    let direct_ts_prog = demux_ts(SliceSource {
        data: ts_bytes.clone(),
        seekable: false,
    });
    let srv = TestServer::start(ServerBehavior::new(ts_bytes));
    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 8192;
    assert_eq!(
        demux_ts(HttpSource::open(cfg.clone(), Mode::Auto).expect("open")),
        direct_ts_ranged
    );
    assert_eq!(
        demux_ts(HttpSource::open(cfg, Mode::Progressive).expect("open")),
        direct_ts_prog
    );

    // 3. Matroska: ranged and progressive.
    let direct_mkv_ranged = demux_mkv(SliceSource {
        data: mkv_bytes.clone(),
        seekable: true,
    });
    let direct_mkv_prog = demux_mkv(SliceSource {
        data: mkv_bytes.clone(),
        seekable: false,
    });
    let srv = TestServer::start(ServerBehavior::new(mkv_bytes));
    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 8192;
    assert_eq!(
        demux_mkv(HttpSource::open(cfg.clone(), Mode::Auto).expect("open")),
        direct_mkv_ranged
    );
    assert_eq!(
        demux_mkv(HttpSource::open(cfg, Mode::Progressive).expect("open")),
        direct_mkv_prog
    );
}

#[test]
fn no_speculative_prefetch_on_random_seeks() {
    let data = synthetic_data(256 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data.clone()));

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.cache_blocks = 16;
    cfg.prefetch_blocks = 4;
    cfg.fetch_threads = 2;

    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    assert_eq!(srv.requests(), 1);
    assert_eq!(src.stats().bytes_received, 4 * 1024);

    // Three non-adjacent random seeks: each should fetch ONLY its own 8 KiB block,
    // with zero speculative prefetch.
    let mut buf = [0u8; 64];
    for blk in [5u64, 15, 25] {
        src.hint(TransportHint::SeekTarget {
            offset: blk * 8192,
            len: 64,
        });
        let n = src.read_at(blk * 8192, &mut buf).expect("seek read");
        assert_eq!(
            &buf[..n],
            &data[blk as usize * 8192..blk as usize * 8192 + n]
        );
    }
    // Give workers a moment to ensure no speculative prefetches were queued.
    thread::sleep(Duration::from_millis(50));
    assert_eq!(srv.requests(), 4); // 1 open probe + 3 exact seek blocks
    assert_eq!(src.stats().bytes_received, 4 * 1024 + 3 * 8 * 1024);

    // Now read two consecutive blocks (25 was last, so 26 is consecutive):
    // block 26 triggers speculative prefetch of blocks 27..=30.
    let n = src.read_at(26 * 8192, &mut buf).expect("seq read");
    assert_eq!(&buf[..n], &data[26 * 8192..26 * 8192 + n]);
    thread::sleep(Duration::from_millis(80));
    assert!(
        srv.requests() > 5,
        "expected speculative prefetch after consecutive miss, got {} requests",
        srv.requests()
    );
}

#[test]
fn open_probe_is_small_and_block0_expands_on_demand() {
    let data = synthetic_data(128 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data.clone()));

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 64 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;

    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    assert_eq!(srv.requests(), 1);
    assert_eq!(src.stats().bytes_received, 4 * 1024);

    // Reading within the 4 KiB probe prefix costs 0 extra requests.
    let mut buf = [0u8; 128];
    let n = src.read_at(100, &mut buf).expect("probe hit");
    assert_eq!(&buf[..n], &data[100..100 + n]);
    assert_eq!(srv.requests(), 1);

    // Reading past the 4 KiB probe prefix inside block 0 fills only its missing suffix.
    let n = src.read_at(10_000, &mut buf).expect("block0 expand");
    assert_eq!(&buf[..n], &data[10_000..10_000 + n]);
    assert_eq!(srv.requests(), 2);
}

/// Regression: with the default `TlsRoots::WebPki`, every HTTPS open panicked inside ureq ("WebPki is
/// disabled") because the `tls` feature did not enable ureq's bundled roots. The peer here accepts
/// and closes without TLS, so the open must fail with an error, not panic.
#[cfg(feature = "tls")]
#[test]
fn https_default_webpki_roots_fail_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let accept = thread::spawn(move || {
        if let Ok((tcp, _)) = listener.accept() {
            let _ = tcp.shutdown(Shutdown::Both);
        }
    });

    let mut cfg = HttpConfig::new(format!("https://{addr}/media"));
    cfg.reuse_open_response = false;
    cfg.retry = RetryPolicy {
        max_attempts: 1,
        ..RetryPolicy::default()
    };
    let res = HttpSource::open(cfg, Mode::Auto);
    assert!(res.is_err(), "peer closed without TLS; open must fail");
    let _ = accept.join();
}

#[cfg(feature = "tls")]
#[test]
fn https_custom_root_ranged_and_sequential() {
    for reuse in [false, true] {
        check_https_custom_root_ranged_and_sequential(reuse, false);
    }
}

#[cfg(feature = "tls")]
#[test]
fn https_handshake_avoids_retry_and_resumes_across_files() {
    use rustls::HandshakeKind::{FullWithHelloRetryRequest, Resumed};

    for (first_own, own) in [(false, false), (true, true), (false, true)] {
        with_https_server(4096, |mut cfg, data, log| {
            let client = HttpClient::new(&HttpClientConfig {
                tls_roots: cfg.tls_roots.clone(),
                // Force a new handshake for the second file (HTTP-D63).
                max_idle_connections: 0,
                ..Default::default()
            })
            .unwrap();
            cfg.own_connections = own;
            cfg.warm_open_connection = false;
            let mut first = cfg.clone();
            first.own_connections = first_own;
            first.url.push_str("/first");
            let open = |file| {
                let r = huitzil_transport_http::SharedReader::new(&client, file);
                assert_eq!(r.open(), Ok(data.len() as u64));
                r.close();
            };
            open(first);
            let first_count = log.handshakes.lock().unwrap().len();
            assert!(first_count > 0);
            open(cfg);
            // A file opens several connections, and one without a ticket can be the first.
            let until = Instant::now() + Duration::from_secs(5);
            while own && !log.handshakes.lock().unwrap()[first_count..].contains(&Resumed) {
                let kinds = log.handshakes.lock().unwrap();
                assert!(Instant::now() < until, "second file {kinds:?}");
                drop(kinds);
                thread::sleep(Duration::from_millis(5));
            }
            let kinds = log.handshakes.lock().unwrap();
            assert!(
                !kinds.contains(&FullWithHelloRetryRequest),
                "own {own}, {kinds:?}"
            );
        });
    }
}

#[cfg(feature = "tls")]
#[derive(Default)]
struct HttpsLog {
    accepted: AtomicUsize,
    reqs: AtomicU64,
    ranges: std::sync::Mutex<Vec<String>>,
    handshakes: std::sync::Mutex<Vec<rustls::HandshakeKind>>,
}

#[cfg(feature = "tls")]
fn with_https_server(size: usize, check: impl FnOnce(HttpConfig, &[u8], &HttpsLog)) {
    use huitzil_transport_http::TlsRoots;
    use rustls::crypto::ring::kx_group::{SECP256R1, X25519};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])
        .expect("generate self-signed cert");
    let cert_der = cert.cert.der().to_vec();
    let key_der = cert.key_pair.serialize_der();

    #[allow(deprecated)]
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = vec![X25519, SECP256R1];
    let server_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
            )
            .expect("server config"),
    );

    let data = Arc::new(synthetic_data(size));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind https");
    let addr = listener.local_addr().expect("local_addr");
    let stop = Arc::new(AtomicBool::new(false));
    let log = Arc::new(HttpsLog::default());
    let stop_c = Arc::clone(&stop);
    let data_c = Arc::clone(&data);
    let recorded = log.clone();
    let accept = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_c.load(Ordering::SeqCst) {
                break;
            }
            let Ok(tcp) = stream else { continue };
            let log = recorded.clone();
            log.accepted.fetch_add(1, Ordering::Relaxed);
            let scfg = Arc::clone(&server_cfg);
            let d = Arc::clone(&data_c);
            thread::spawn(move || {
                let Ok(conn) = rustls::ServerConnection::new(scfg) else {
                    return;
                };
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                if tls.conn.complete_io(&mut tls.sock).is_err() {
                    return;
                }
                log.handshakes
                    .lock()
                    .unwrap()
                    .push(tls.conn.handshake_kind().unwrap());
                loop {
                    let mut req_buf = Vec::new();
                    let mut byte = [0u8; 1];
                    while std::io::Read::read(&mut tls, &mut byte).unwrap_or(0) == 1 {
                        req_buf.push(byte[0]);
                        if req_buf.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req_str = String::from_utf8_lossy(&req_buf);
                    if req_str.is_empty() {
                        return;
                    }
                    log.reqs.fetch_add(1, Ordering::SeqCst);
                    let range_hdr = req_str.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("range").then(|| v.trim())
                    });
                    log.ranges
                        .lock()
                        .unwrap()
                        .push(range_hdr.unwrap_or("(none)").to_string());
                    let total = d.len();
                    let (start, end) = range_hdr
                        .and_then(|rv| parse_range_header(rv, total))
                        .unwrap_or((0, total));
                    let len = end - start;
                    let resp = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\nContent-Length: {len}\r\nConnection: keep-alive\r\n\r\n",
                        end - 1
                    );
                    let _ = tls.write_all(resp.as_bytes());
                    let _ = tls.write_all(&d[start..end]);
                    let _ = tls.flush();
                }
            });
        }
    });

    let mut cfg = HttpConfig::new(format!("https://{addr}/media"));
    cfg.tls_roots = TlsRoots::Custom(vec![cert_der]);
    cfg.block_size = 8 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;

    check(cfg, &data, &log);
    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
    let _ = accept.join();
}

#[cfg(feature = "tls")]
fn check_https_custom_root_ranged_and_sequential(reuse: bool, own: bool) {
    let size = if own { 4 << 20 } else { 96 * 1024 };
    with_https_server(size, |mut cfg, data, log| {
        cfg.reuse_open_response = reuse;
        if own {
            let client = HttpClient::new(&HttpClientConfig {
                tls_roots: cfg.tls_roots.clone(),
                ..Default::default()
            })
            .unwrap();
            cfg.own_connections = true;
            let mut first = cfg.clone();
            first.stream_buffer = 1;
            first.url.push_str("/first");
            let r = huitzil_transport_http::SharedReader::new(&client, first);
            assert_eq!(r.open(), Ok(data.len() as u64));
            wait_for_cache(|| r.stats().bytes_received == (896 << 10) + 1);
            r.close();
            // The receivers hand their connections back after that, which takes longer on a busy machine.
            thread::sleep(Duration::from_millis(300));
            let ahead = cfg.stream_buffer;
            cfg.stream_buffer = 1;
            let r = huitzil_transport_http::SharedReader::new(&client, cfg);
            assert_eq!(r.open(), Ok(data.len() as u64));
            // Check reuse before playback can ask for more connections.
            wait_for_cache(|| r.stats().warmup_bytes == 1 && log.ranges.lock().unwrap().len() >= 6);
            assert_eq!(log.accepted.load(Ordering::Relaxed), 3);
            r.set_stream_buffer(ahead);
            own::compare(&r, data);
            r.close();
        } else {
            let mut src = HttpSource::open(cfg, Mode::Auto).expect("open https");
            assert!(src.seekable());
            assert_eq!(src.size(), Some(data.len() as u64));

            // Ranged read over HTTPS.
            let mut buf = [0u8; 256];
            let n = src.read_at(40_000, &mut buf).expect("https ranged read");
            assert_eq!(&buf[..n], &data[40_000..40_000 + n]);

            // Sequential read over HTTPS from the current position to EOF.
            src.hint(TransportHint::Sequential);
            let mut pos = 40_000 + n;
            let mut rest = Vec::new();
            let mut chunk = [0u8; 4096];
            while pos < data.len() {
                let got = src.read_at(pos as u64, &mut chunk).expect("https seq read");
                if got == 0 {
                    break;
                }
                rest.extend_from_slice(&chunk[..got]);
                pos += got;
            }
            assert_eq!(rest, data[40_000 + n..]);
            wait_for_cache(|| src.stats().warmup_bytes == 1 + u64::from(reuse));
            // Probe, ranged block, stream, stream spare and optional probe spare.
            // On failure, print the requested ranges to show which requests were extra.
            assert_eq!(
                log.reqs.load(Ordering::SeqCst),
                4 + u64::from(reuse),
                "requests: {:?}",
                log.ranges.lock().unwrap()
            );

            assert!(
                log.accepted.load(Ordering::Relaxed) < log.reqs.load(Ordering::SeqCst) as usize
            );
        }
    });
}

#[test]
fn monitor_reports_status_error_kinds() {
    for (status, expected_kind) in [
        (403u16, HttpErrorKind::Forbidden),
        (
            418,
            HttpErrorKind::RetryExhausted {
                last_status: Some(418),
            },
        ),
        (404u16, HttpErrorKind::NotFound),
        (410u16, HttpErrorKind::Gone),
        (416u16, HttpErrorKind::RangeNotSatisfiable),
    ] {
        let data = synthetic_data(32 * 1024);
        let mut b = ServerBehavior::new(data);
        b.fixed_status = Some(status);
        b.fixed_status_after = 1; // Allow open probe (req 1), fail block 1 (req 2).
        let srv = TestServer::start(b);

        let mut cfg = HttpConfig::new(srv.url());
        cfg.reuse_open_response = false;
        cfg.block_size = 8 * 1024;
        cfg.prefetch_blocks = 0;
        cfg.retry = fast_retry();

        let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
        let mon = src.monitor();
        assert_eq!(mon.last_error(), None);

        let mut buf = [0u8; 64];
        let err = src.read_at(8 * 1024, &mut buf).unwrap_err();
        assert_eq!(mon.last_error(), Some(expected_kind));
        let s = mon.stats();
        assert!(s.download_time > Duration::ZERO);
        assert_eq!(s.waited_reads, 1);
        assert_eq!(s.read_wait_time, s.longest_read_wait);
        assert!(s.read_wait_time > Duration::ZERO);
        assert_eq!(srv.requests(), if status == 404 { 5 } else { 2 });
        let msg = err.to_string();
        assert!(!msg.contains("127.0.0.1"), "error leaked URL: {msg}");
    }
}

#[test]
fn chunked_cut_off_is_never_eof() {
    // 1. Ranged: one mid-chunk cut-off is retried and succeeds byte-exact.
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.chunked_cut_after_bytes = Some(2000);
    let cut_times = Arc::clone(&b.chunked_cut_times);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");

    cut_times.store(1, Ordering::SeqCst);
    let mut out = vec![0u8; 8 * 1024];
    let mut pos = 0;
    while pos < out.len() {
        let n = src
            .read_at(8192 + pos as u64, &mut out[pos..])
            .expect("retry after cut-off chunk");
        assert!(n > 0);
        pos += n;
    }
    assert_eq!(out, data[8192..16384]);

    // 2. Ranged: persistent mid-chunk cut-off exhausts retries and reports RetryExhausted, never EOF.
    cut_times.store(100, Ordering::SeqCst);
    let mon = src.monitor();
    let mut buf = [0u8; 64];
    let err = src.read_at(16 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(_)));
    assert!(matches!(
        mon.last_error(),
        Some(HttpErrorKind::RetryExhausted { last_status: None })
    ));

    // 3. Progressive: mid-chunk cut-off reports StreamLost, never EOF.
    let mut b_prog = ServerBehavior::new(data);
    b_prog.range_supported = false;
    b_prog.chunked_cut_after_bytes = Some(3000);
    b_prog.chunked_cut_times = Arc::new(AtomicUsize::new(1));
    let srv_prog = TestServer::start(b_prog);

    let mut cfg_prog = HttpConfig::new(srv_prog.url());
    cfg_prog.stream_buffer = 16 * 1024;
    let mut src_prog = HttpSource::open(cfg_prog, Mode::Progressive).expect("open prog");
    let mon_prog = src_prog.monitor();
    let mut total = 0usize;
    let mut chunk = [0u8; 1024];
    let err = loop {
        match src_prog.read_at(total as u64, &mut chunk) {
            Ok(0) => panic!("cut-off chunked progressive stream returned EOF!"),
            Ok(n) => total += n,
            Err(e) => break e,
        }
    };
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(
        mon_prog.last_error(),
        Some(HttpErrorKind::StreamLost { at: total as u64 })
    );
}

#[test]
fn if_range_validator_and_source_changed() {
    for reuse in [false, true] {
        check_if_range_validator_and_source_changed(reuse);
    }
}

fn check_if_range_validator_and_source_changed(reuse: bool) {
    // 1. Strong ETag sent in If-Range; ETag change mid-play => SourceChanged + cache cleared.
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.etag = Some("\"v1\"".into());
    b.etag_v2 = Some("\"v2\"".into());
    b.etag_change_after = Some(1);
    let ranges = b.seen_ranges.clone();
    let seen_if_range = Arc::clone(&b.seen_if_range);
    // Change validators after 123 bytes of the next granule in the retained body.
    b.range_cap = Some(8192 + 123);
    let srv = TestServer::scripted(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();
    assert!(mon.stats().cached_bytes > 0);

    let mut buf = [0u8; 64];
    let err = src.read_at(8 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(_)));
    let start = if reuse { 8192 + 123 } else { 8192 };
    assert!(
        ranges
            .lock()
            .unwrap()
            .contains(&Some(format!("bytes={start}-16383")))
    );
    assert_eq!(mon.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(
        seen_if_range.lock().expect("lock").as_deref(),
        Some("\"v1\"")
    );
    assert_eq!(
        mon.stats().cached_bytes,
        0,
        "old cached blocks must be dropped"
    );

    // 2. 200 OK on a Range request => SourceChanged.
    let mut b2 = ServerBehavior::new(data.clone());
    b2.etag = Some("\"v1\"".into());
    b2.force_200_after = Some(1);
    b2.range_cap = Some(8192);
    let srv2 = TestServer::scripted(b2);
    let mut cfg2 = HttpConfig::new(srv2.url());
    cfg2.reuse_open_response = reuse;
    cfg2.block_size = 8 * 1024;
    cfg2.prefetch_blocks = 0;
    let mut src2 = HttpSource::open(cfg2, Mode::Auto).expect("open 2");
    let mon2 = src2.monitor();
    let _ = src2.read_at(8 * 1024, &mut buf).unwrap_err();
    assert_eq!(mon2.last_error(), Some(HttpErrorKind::SourceChanged));

    // 3. Weak ETag W/"..." is ignored for If-Range; strong Last-Modified is sent instead.
    let mut b3 = ServerBehavior::new(data);
    b3.etag = Some("W/\"weak\"".into());
    b3.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    b3.date = Some("Wed, 21 Oct 2015 07:29:00 GMT".into());
    let seen3 = Arc::clone(&b3.seen_if_range);
    b3.range_cap = Some(8192);
    let srv3 = TestServer::scripted(b3);
    let mut cfg3 = HttpConfig::new(srv3.url());
    cfg3.reuse_open_response = reuse;
    cfg3.block_size = 8 * 1024;
    cfg3.prefetch_blocks = 0;
    let mut src3 = HttpSource::open(cfg3, Mode::Auto).expect("open 3");
    let _ = src3.read_at(8 * 1024, &mut buf).expect("read");
    assert_eq!(
        seen3.lock().expect("lock").as_deref(),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );
}

#[test]
fn if_range_strong_last_modified_sends_date_and_200_detects_change() {
    // No ETag, strong Last-Modified (Date >= a minute later): If-Range carries the date;
    // server swaps the file and answers stale-date If-Range with 200 => SourceChanged.
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data);
    b.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    b.last_modified_v2 = Some("Wed, 21 Oct 2015 07:29:00 GMT".into());
    b.last_modified_change_after = Some(1);
    b.date = Some("Wed, 21 Oct 2015 07:29:00 GMT".into());
    b.honour_if_range_date = true;
    let seen_if_range = Arc::clone(&b.seen_if_range);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();
    assert!(mon.stats().cached_bytes > 0);

    let mut buf = [0u8; 64];
    let err = src.read_at(8 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(mon.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(
        seen_if_range.lock().expect("lock").as_deref(),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );
    assert_eq!(mon.stats().cached_bytes, 0);
}

#[test]
fn weak_last_modified_omits_if_range_and_detects_change_per_206() {
    let data = synthetic_data(32 * 1024);
    let mut buf = [0u8; 64];

    // Case A: Date less than a minute after Last-Modified (weak) => no If-Range sent,
    // but per-206 Last-Modified comparison still detects the swap.
    let mut b = ServerBehavior::new(data.clone());
    b.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    b.last_modified_v2 = Some("Wed, 21 Oct 2015 07:29:00 GMT".into());
    b.last_modified_change_after = Some(1);
    b.date = Some("Wed, 21 Oct 2015 07:28:59 GMT".into());
    let seen = Arc::clone(&b.seen_if_range);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();
    let err = src.read_at(8 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(mon.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(seen.lock().expect("lock").as_deref(), None);
    assert_eq!(mon.stats().cached_bytes, 0);

    // Case B: No Date header => Last-Modified is weak, no If-Range sent, per-206 detects swap.
    let mut b2 = ServerBehavior::new(data);
    b2.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    b2.last_modified_v2 = Some("Wed, 21 Oct 2015 07:29:00 GMT".into());
    b2.last_modified_change_after = Some(1);
    let seen2 = Arc::clone(&b2.seen_if_range);
    let srv2 = TestServer::start(b2);

    let mut cfg2 = HttpConfig::new(srv2.url());
    cfg2.reuse_open_response = false;
    cfg2.block_size = 8 * 1024;
    cfg2.prefetch_blocks = 0;
    cfg2.retry = fast_retry();
    let mut src2 = HttpSource::open(cfg2, Mode::Auto).expect("open 2");
    let mon2 = src2.monitor();
    let err2 = src2.read_at(8 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err2, IoError::Other(_)));
    assert_eq!(mon2.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(seen2.lock().expect("lock").as_deref(), None);
}

#[test]
fn ignored_if_range_strong_etag_and_length_change_detected_per_206() {
    let data = synthetic_data(32 * 1024);
    let mut buf = [0u8; 64];

    // 1. Plex case: server ignores If-Range (always 206), strong ETag changes => SourceChanged.
    let mut b = ServerBehavior::new(data.clone());
    b.etag = Some("\"plex-v1\"".into());
    b.etag_v2 = Some("\"plex-v2\"".into());
    b.etag_change_after = Some(1);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();
    let _ = src.read_at(8 * 1024, &mut buf).unwrap_err();
    assert_eq!(mon.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(mon.stats().cached_bytes, 0);

    // 2. No validators at all, file swapped to a different length => SourceChanged via Content-Range total.
    let mut b2 = ServerBehavior::new(data);
    b2.data_v2 = Some(Arc::new(synthetic_data(40 * 1024)));
    b2.data_change_after = Some(1);
    let seen2 = Arc::clone(&b2.seen_if_range);
    let srv2 = TestServer::start(b2);

    let mut cfg2 = HttpConfig::new(srv2.url());
    cfg2.reuse_open_response = false;
    cfg2.block_size = 8 * 1024;
    cfg2.prefetch_blocks = 0;
    cfg2.retry = fast_retry();
    let mut src2 = HttpSource::open(cfg2, Mode::Auto).expect("open 2");
    let mon2 = src2.monitor();
    let _ = src2.read_at(8 * 1024, &mut buf).unwrap_err();
    assert_eq!(mon2.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(seen2.lock().expect("lock").as_deref(), None);
    assert_eq!(mon2.stats().cached_bytes, 0);
}

#[test]
fn weak_etag_omits_if_range_and_detects_change_per_206() {
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data);
    b.etag = Some("W/\"weak-v1\"".into());
    b.etag_v2 = Some("W/\"weak-v2\"".into());
    b.etag_change_after = Some(1);
    let seen = Arc::clone(&b.seen_if_range);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();

    let mut buf = [0u8; 64];
    let err = src.read_at(8 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(mon.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(
        seen.lock().expect("lock").as_deref(),
        None,
        "weak ETag must never be sent in If-Range"
    );
    assert_eq!(mon.stats().cached_bytes, 0);
}

#[test]
fn missing_validator_on_later_206_continues_normally() {
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.etag = Some("\"v1\"".into());
    b.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    b.date = Some("Wed, 21 Oct 2015 07:28:05 GMT".into());
    b.drop_validators_after = Some(1);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();

    let mut buf = [0u8; 64];
    let n = src
        .read_at(8 * 1024, &mut buf)
        .expect("read should succeed");
    assert_eq!(n, 64);
    assert_eq!(&buf[..], &data[8 * 1024..8 * 1024 + 64]);
    assert_eq!(mon.last_error(), None);
}

#[test]
fn source_changed_detected_in_sequential_and_reconnect() {
    for reuse in [false, true] {
        check_source_changed_detected_in_sequential_and_reconnect(reuse);
    }
}

fn check_source_changed_detected_in_sequential_and_reconnect(reuse: bool) {
    let data = synthetic_data(64 * 1024);

    // 1. Change detected right after switching to TransportHint::Sequential.
    let mut b = ServerBehavior::new(data.clone());
    b.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    b.last_modified_v2 = Some("Wed, 21 Oct 2015 07:29:00 GMT".into());
    b.last_modified_change_after = Some(1);
    b.range_cap = Some(8192);
    let srv = TestServer::scripted(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.block_size = 8 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();

    // Read inside the open probe prefix, then switch to Sequential.
    let mut buf = [0u8; 4 * 1024];
    let n = src.read_at(0, &mut buf).expect("read probe");
    assert_eq!(n, 4 * 1024);
    src.hint(TransportHint::Sequential);

    // With reuse, drain the remaining bytes of the original 206 before
    // checking Last-Modified on the first open-ended continuation.
    if reuse {
        let mut got = 0;
        while got < buf.len() {
            let n = src.read_at(4096 + got as u64, &mut buf[got..]).unwrap();
            assert!(n > 0);
            got += n;
        }
        assert_eq!(buf[..], data[4096..8192]);
    }
    let mut next_buf = [0u8; 64];
    let err = src
        .read_at(if reuse { 8192 } else { 4096 }, &mut next_buf)
        .unwrap_err();
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(mon.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(mon.stats().cached_bytes, 0);

    // 2. Change detected on reconnect of a Sequential stream after mid-body drop at an offset.
    let mut b2 = ServerBehavior::new(data.clone());
    b2.etag = Some("\"seq-v1\"".into());
    b2.etag_v2 = Some("\"seq-v2\"".into());
    // Demand #1: deliver 4 KiB (truncates the extended probe);
    // Request #2: Sequential stream (drops after 4 KiB);
    // Request #3: reconnect at offset 8 KiB with new ETag => SourceChanged.
    b2.etag_change_after = Some(2);
    b2.drop_after_bytes = Some(4 * 1024);
    b2.drop_times = Arc::new(AtomicUsize::new(2));
    let srv2 = TestServer::scripted(b2);

    let mut cfg2 = HttpConfig::new(srv2.url());
    cfg2.reuse_open_response = reuse;
    cfg2.block_size = 8 * 1024;
    cfg2.open_probe_bytes = 4 * 1024;
    cfg2.prefetch_blocks = 0;
    cfg2.retry = fast_retry();
    let mut src2 = HttpSource::open(cfg2, Mode::Auto).expect("open 2");
    let mon2 = src2.monitor();

    let n = src2.read_at(0, &mut buf).expect("read probe 2");
    assert_eq!(n, 4 * 1024);
    src2.hint(TransportHint::Sequential);

    // Drain the 4 KiB delivered before the drop.
    let mut got = 0usize;
    while got < 4 * 1024 {
        let r = src2
            .read_at(4 * 1024 + got as u64, &mut buf[got..])
            .expect("read before drop");
        assert!(r > 0);
        got += r;
    }
    assert_eq!(&buf[..], &data[4 * 1024..8 * 1024]);

    // Reading past the drop triggers reconnect (request #3), which sees the new ETag.
    let err2 = src2.read_at(8 * 1024, &mut next_buf).unwrap_err();
    assert!(matches!(err2, IoError::Other(_)));
    assert_eq!(mon2.last_error(), Some(HttpErrorKind::SourceChanged));
    assert_eq!(mon2.stats().cached_bytes, 0);
}

struct TestAuth {
    token: std::sync::Mutex<String>,
    refresh_calls: AtomicUsize,
    allow_refresh: AtomicBool,
    refresh_delay: Duration,
}

impl AuthProvider for TestAuth {
    fn headers(&self) -> Vec<(String, String)> {
        let tok = self.token.lock().expect("lock").clone();
        vec![("Authorization".into(), tok)]
    }

    fn refresh(&self) -> bool {
        let n = self.refresh_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if !self.refresh_delay.is_zero() {
            thread::sleep(self.refresh_delay);
        }
        if !self.allow_refresh.load(Ordering::SeqCst) {
            return false;
        }
        *self.token.lock().expect("lock") = format!("Bearer fresh-{n}");
        true
    }
}

#[test]
fn auth_refresh_single_flight_and_unauthorized() {
    for reuse in [false, true] {
        check_auth_refresh_single_flight_and_unauthorized(reuse);
    }
}

fn check_auth_refresh_single_flight_and_unauthorized(reuse: bool) {
    let data = synthetic_data(64 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.await_spare = reuse;
    b.range_cap = Some(8192);
    let warm_auth = b.warm_auth.clone();
    let required_auth = Arc::clone(&b.required_auth);
    *required_auth.lock().expect("lock") = Some("Bearer fresh-1".into());
    let srv = TestServer::scripted(b);

    let auth = Arc::new(TestAuth {
        token: std::sync::Mutex::new("Bearer expired-secret".into()),
        refresh_calls: AtomicUsize::new(0),
        allow_refresh: AtomicBool::new(true),
        refresh_delay: Duration::from_millis(30),
    });

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.auth = Some(Arc::clone(&auth) as Arc<dyn AuthProvider>);
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.fetch_threads = 2;
    cfg.retry = fast_retry();

    // Open triggers 401 -> single refresh -> succeeds with Bearer fresh-1.
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open after refresh");
    assert_eq!(auth.refresh_calls.load(Ordering::SeqCst), 1);

    if reuse {
        assert_eq!(src.stats().warmup_requests, 1);
        let seen = warm_auth.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].as_deref() == Some("Bearer expired-secret"));
    }
    // Expire token again and trigger two concurrent fetches (WillRead for blocks 1 & 2).
    *required_auth.lock().expect("lock") = Some("Bearer fresh-2".into());
    src.hint(TransportHint::WillRead {
        offset: 8 * 1024,
        len: 16 * 1024,
        priority: HintPriority::Now,
    });
    let mut buf = [0u8; 64];
    let n1 = src.read_at(8 * 1024, &mut buf).expect("read block 1");
    assert_eq!(&buf[..n1], &data[8 * 1024..8 * 1024 + n1]);
    let n2 = src.read_at(16 * 1024, &mut buf).expect("read block 2");
    assert_eq!(&buf[..n2], &data[16 * 1024..16 * 1024 + n2]);
    // Single-flight: only ONE refresh for the concurrent 401s (total 2 refreshes).
    assert_eq!(auth.refresh_calls.load(Ordering::SeqCst), 2);

    // Now expire token and make refresh fail -> Unauthorized, no secret leaked.
    auth.allow_refresh.store(false, Ordering::SeqCst);
    *required_auth.lock().expect("lock") = Some("Bearer fresh-99".into());
    let mon = src.monitor();
    let err = src.read_at(24 * 1024, &mut buf).unwrap_err();
    assert_eq!(mon.last_error(), Some(HttpErrorKind::Unauthorized));
    assert!(!err.to_string().contains("fresh-"));
}

#[test]
fn stale_keepalive_retried_immediately_without_backoff() {
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.keep_alive_idle = Some(Duration::from_millis(40));
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();

    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    // Wait longer than server's idle keep-alive timeout so the pooled socket is closed.
    thread::sleep(Duration::from_millis(90));

    let mut buf = [0u8; 128];
    let n = src
        .read_at(8 * 1024, &mut buf)
        .expect("read after idle close");
    assert_eq!(&buf[..n], &data[8 * 1024..8 * 1024 + n]);
    assert_eq!(
        src.stats().retries,
        0,
        "stale keep-alive retry must not count toward backoff retries"
    );
}

#[test]
fn outage_window_recovers_and_exhausts_cleanly() {
    // Check new RetryPolicy defaults (HTTP-D24).
    let def = RetryPolicy::default();
    assert_eq!(def.backoff_base_ms, 250);
    assert_eq!(def.backoff_cap_ms, 4_000);
    assert_eq!(def.total_window_ms, 120_000);
    assert_eq!(def.max_attempts, 0);
    assert_eq!(def.progress_reset_bytes, 64 * 1024);

    let data = synthetic_data(32 * 1024);
    let b = ServerBehavior::new(data.clone());
    let outage_until = Arc::clone(&b.outage_until);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = RetryPolicy {
        max_attempts: 12,
        backoff_base_ms: 20,
        backoff_cap_ms: 50,
        total_window_ms: 500,
        progress_reset_bytes: 512 * 1024,
        ..Default::default()
    };

    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();

    // 1. An outage that ends 100 ms after the first retry (< 500 ms window) recovers cleanly. With
    // a fixed end it could be over before a busy machine gets to the read.
    *outage_until.lock().expect("lock") = Some(Instant::now() + Duration::from_secs(5));
    let (retries, until) = (src.monitor(), Arc::clone(&outage_until));
    let end = thread::spawn(move || {
        while retries.stats().retries == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        *until.lock().expect("lock") = Some(Instant::now() + Duration::from_millis(100));
    });
    let mut buf = [0u8; 64];
    let n = src.read_at(8 * 1024, &mut buf).expect("survive outage");
    end.join().expect("end of the outage");
    assert_eq!(&buf[..n], &data[8 * 1024..8 * 1024 + n]);

    // 2. Outage longer than window exhausts retries with RetryExhausted { last_status: Some(503) }.
    *outage_until.lock().expect("lock") = Some(Instant::now() + Duration::from_secs(5));
    let err = src.read_at(16 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(
        mon.last_error(),
        Some(HttpErrorKind::RetryExhausted {
            last_status: Some(503)
        })
    );
}

#[test]
fn idle_close_in_sequential_reopens_transparently() {
    let data = synthetic_data(128 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.etag = Some("\"seq-v1\"".into());
    let seen_if_range = Arc::clone(&b.seen_if_range);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.warm_open_connection = false;
    cfg.reuse_open_response = false;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.stream_buffer = 16 * 1024;
    cfg.idle_close_ms = 60;
    cfg.retry = fast_retry();

    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();

    // Read first 8 KiB, then switch to Sequential.
    let mut out = vec![0u8; 8 * 1024];
    let n = src.read_at(0, &mut out).expect("read 0");
    assert_eq!(n, 8 * 1024);
    src.hint(TransportHint::Sequential);

    // Pause until the buffer is full and the stream closes on purpose.
    wait_for_cache(|| mon.stats().idle_closes >= 1);

    // Resume reading to EOF: must be completely transparent and byte-exact.
    let mut pos = n;
    let mut chunk = [0u8; 4096];
    while pos < data.len() {
        let got = src.read_at(pos as u64, &mut chunk).expect("seq read");
        if got == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..got]);
        pos += got;
    }
    assert_eq!(out, data);
    assert_eq!(mon.last_error(), None);
    assert_eq!(
        seen_if_range.lock().expect("lock").as_deref(),
        Some("\"seq-v1\"")
    );
}

#[test]
fn paused_progressive_delivers_buffered_bytes_then_stream_lost() {
    let data = synthetic_data(64 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.range_supported = false;
    b.drop_after_bytes = Some(20 * 1024);
    b.drop_times = Arc::new(AtomicUsize::new(1));
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.stream_buffer = 32 * 1024;
    let mut src = HttpSource::open(cfg, Mode::Progressive).expect("open prog");
    let mon = src.monitor();

    // Pause so the background reader buffers all 20 KiB and observes the server drop.
    thread::sleep(Duration::from_millis(60));

    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    let err = loop {
        match src.read_at(out.len() as u64, &mut chunk) {
            Ok(0) => panic!("dropped progressive stream must not return EOF"),
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) => break e,
        }
    };
    assert_eq!(out, data[..20 * 1024]);
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(
        mon.last_error(),
        Some(HttpErrorKind::StreamLost { at: 20 * 1024 })
    );

    // It stays lost. This read has nothing left to wait for.
    let interrupt = src.interrupter();
    let stop = Arc::new(AtomicBool::new(false));
    let seen = stop.clone();
    let watch = thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(5);
        while !seen.load(Ordering::Acquire) && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        interrupt.interrupt();
    });
    let again = src.read_at(out.len() as u64, &mut chunk);
    stop.store(true, Ordering::Release);
    watch.join().unwrap();
    assert_eq!(again, Err(err));
}

#[test]
fn stall_detection_retries_ranged_and_loses_progressive() {
    for reuse in [false, true] {
        check_stall_detection_retries_ranged_and_loses_progressive(reuse);
    }
}

fn check_stall_detection_retries_ranged_and_loses_progressive(reuse: bool) {
    let data = synthetic_data(32 * 1024);

    // 1. Ranged: mid-body stall triggers stall_timeout_ms, retries at exact offset, succeeds.
    let mut b = ServerBehavior::new(data.clone());
    b.mid_body_stall_after = Some(if reuse { 8192 + 2000 } else { 2000 });
    b.mid_body_stall_dur = Duration::from_millis(250);
    let stall_times = Arc::clone(&b.mid_body_stall_times);
    if reuse {
        stall_times.store(1, Ordering::SeqCst);
    }
    let ranges = b.seen_ranges.clone();
    let srv = TestServer::scripted(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.block_size = 8 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.stall_timeout_ms = 80;
    cfg.read_timeout_ms = 2_000;
    cfg.retry = fast_retry();

    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    if !reuse {
        stall_times.store(1, Ordering::SeqCst);
    }

    let mut out = vec![0u8; 8 * 1024];
    let mut pos = 0;
    while pos < out.len() {
        let n = src
            .read_at(8192 + pos as u64, &mut out[pos..])
            .expect("read after stall retry");
        assert!(n > 0);
        pos += n;
    }
    assert_eq!(out, data[8192..16384]);
    assert!(src.stats().retries >= 1);
    assert!(
        ranges
            .lock()
            .unwrap()
            .contains(&Some("bytes=10192-16383".into()))
    );

    // 2. Progressive: mid-body stall delivers pre-stall bytes then StreamLost.
    let mut b2 = ServerBehavior::new(data);
    b2.range_supported = false;
    b2.mid_body_stall_after = Some(2000);
    b2.mid_body_stall_dur = Duration::from_millis(250);
    b2.mid_body_stall_times = Arc::new(AtomicUsize::new(1));
    let srv2 = TestServer::scripted(b2);

    let mut cfg2 = HttpConfig::new(srv2.url());
    cfg2.stream_buffer = 16 * 1024;
    cfg2.stall_timeout_ms = 80;
    cfg2.read_timeout_ms = 2_000;

    let mut src2 = HttpSource::open(cfg2, Mode::Progressive).expect("open prog");
    let mon2 = src2.monitor();
    let mut got_total = 0usize;
    let mut chunk = [0u8; 1024];
    let err = loop {
        match src2.read_at(got_total as u64, &mut chunk) {
            Ok(0) => panic!("stalled progressive stream must not return EOF"),
            Ok(n) => got_total += n,
            Err(e) => break e,
        }
    };
    assert_eq!(got_total, 2000);
    assert!(matches!(err, IoError::Other(_)));
    assert_eq!(
        mon2.last_error(),
        Some(HttpErrorKind::StreamLost { at: 2000 })
    );
}

/// A response that keeps delivering bytes is never cut, however long it takes in total: the
/// stall limit applies per read, not to the whole body (HTTP-D27). Regression test: the limit
/// was once given to ureq as a total body budget, so every stream was cut after 20 s.
#[test]
fn steady_body_longer_than_stall_timeout_is_not_cut() {
    let data = synthetic_data(256 * 1024);

    for mode in [Mode::Auto, Mode::Progressive] {
        let mut b = ServerBehavior::new(data.clone());
        // 256 pieces x 4 ms = ~1 s per full response, against a 150 ms stall limit.
        b.body_piece_delay = Duration::from_millis(4);
        if mode == Mode::Progressive {
            b.range_supported = false;
        }
        let srv = TestServer::start(b);

        let mut cfg = HttpConfig::new(srv.url());
        cfg.block_size = 64 * 1024;
        cfg.open_probe_bytes = 16 * 1024;
        cfg.prefetch_blocks = 0;
        cfg.stall_timeout_ms = 150;
        cfg.read_timeout_ms = 300;
        cfg.retry = fast_retry();

        let mut src = HttpSource::open(cfg, mode).expect("open");
        if mode == Mode::Auto {
            src.hint(TransportHint::Sequential);
        }
        let mon = src.monitor();
        let mut out = vec![0u8; data.len()];
        let mut pos = 0;
        while pos < out.len() {
            let n = src
                .read_at(pos as u64, &mut out[pos..])
                .expect("steady body must not fail");
            assert!(n > 0, "unexpected EOF at {pos}");
            pos += n;
        }
        assert_eq!(out, data);
        let st = mon.stats();
        assert_eq!(st.reconnects, 0, "{mode:?}: steady stream was cut: {st:?}");
        assert_eq!(st.retries, 0, "{mode:?}: steady stream was retried: {st:?}");
        assert_eq!(mon.last_error(), None);
    }
}

/// Demuxes MP4, TS, and MKV through `HttpSource` while injecting a 503 outage,
/// an idle pause > `idle_close_ms`, and a 401 token refresh mid-read.
#[test]
fn end_to_end_demuxers_survive_mid_read_faults() {
    let mp4_bytes = std::fs::read(fixture("tiny_h264_aac.mp4")).expect("read mp4");
    let ts_bytes = std::fs::read(fixture("ts/ts_h264_aac.ts")).expect("read ts");
    let mkv_bytes = std::fs::read(fixture("mkv/mkv_h264_aac.mkv")).expect("read mkv");

    let direct_mp4 = demux_mp4(SliceSource {
        data: mp4_bytes.clone(),
        seekable: true,
    });
    let direct_ts = demux_ts(SliceSource {
        data: ts_bytes.clone(),
        seekable: true,
    });
    let direct_mkv = demux_mkv(SliceSource {
        data: mkv_bytes.clone(),
        seekable: true,
    });

    struct FaultyFixture {
        _srv: TestServer,
        src: HttpSource,
        auth: Arc<TestAuth>,
        req_auth: Arc<std::sync::Mutex<Option<String>>>,
        outage_until: Arc<std::sync::Mutex<Option<Instant>>>,
    }

    fn make_faulty_source(bytes: Vec<u8>, block_size: u32) -> FaultyFixture {
        let mut b = ServerBehavior::new(bytes);
        b.etag = Some("\"e2e-v1\"".into());
        let req_auth = Arc::clone(&b.required_auth);
        let outage_until = Arc::clone(&b.outage_until);
        *req_auth.lock().expect("lock") = Some("Bearer initial".into());
        let srv = TestServer::start(b);

        let auth = Arc::new(TestAuth {
            token: std::sync::Mutex::new("Bearer initial".into()),
            refresh_calls: AtomicUsize::new(0),
            allow_refresh: AtomicBool::new(true),
            refresh_delay: Duration::ZERO,
        });

        let mut cfg = HttpConfig::new(srv.url());
        cfg.reuse_open_response = false;
        cfg.auth = Some(Arc::clone(&auth) as Arc<dyn AuthProvider>);
        cfg.block_size = block_size;
        cfg.open_probe_bytes = block_size;
        cfg.prefetch_blocks = 0;
        cfg.stream_buffer = block_size * 2;
        cfg.idle_close_ms = 40;
        cfg.retry = RetryPolicy {
            max_attempts: 12,
            backoff_base_ms: 15,
            backoff_cap_ms: 40,
            total_window_ms: 1_000,
            progress_reset_bytes: 512 * 1024,
            ..Default::default()
        };
        let src = HttpSource::open(cfg, Mode::Auto).expect("open");
        FaultyFixture {
            _srv: srv,
            src,
            auth,
            req_auth,
            outage_until,
        }
    }

    // 1. MP4 with mid-read outage, idle pause, and token refresh.
    {
        let f = make_faulty_source(mp4_bytes, 4096);
        let mut d =
            FragmentedMp4Demuxer::open(f.src, HeapAllocator, Limits::default()).expect("mp4 open");
        let mut out = Vec::new();
        while let Some(p) = d.read_packet().expect("mp4 read") {
            if out.len() == 2 {
                // Inject 503 outage + token expiry + idle pause mid-demux.
                *f.outage_until.lock().expect("lock") =
                    Some(Instant::now() + Duration::from_millis(60));
                *f.req_auth.lock().expect("lock") = Some("Bearer fresh-1".into());
                thread::sleep(Duration::from_millis(80));
            }
            out.push(p);
        }
        assert_eq!(out, direct_mp4);
        assert!(f.auth.refresh_calls.load(Ordering::SeqCst) <= 1);
    }

    // 2. MPEG-TS with mid-read outage, idle pause, and token refresh.
    {
        let f = make_faulty_source(ts_bytes, 4096);
        let mut d = TsDemuxer::open(f.src, HeapAllocator, Limits::default()).expect("ts open");
        let mut out = Vec::new();
        while let Some(p) = d.read_packet().expect("ts read") {
            if out.len() == 3 {
                *f.outage_until.lock().expect("lock") =
                    Some(Instant::now() + Duration::from_millis(60));
                *f.req_auth.lock().expect("lock") = Some("Bearer fresh-1".into());
                thread::sleep(Duration::from_millis(80));
            }
            out.push(p);
        }
        assert_eq!(out, direct_ts);
    }

    // 3. Matroska with mid-read outage, idle pause, and token refresh.
    {
        let f = make_faulty_source(mkv_bytes, 4096);
        let mut d = MkvDemuxer::open(f.src, HeapAllocator, Limits::default()).expect("mkv open");
        let mut out = Vec::new();
        while let Some(p) = d.read_packet().expect("mkv read") {
            if out.len() == 3 {
                *f.outage_until.lock().expect("lock") =
                    Some(Instant::now() + Duration::from_millis(60));
                *f.req_auth.lock().expect("lock") = Some("Bearer fresh-1".into());
                thread::sleep(Duration::from_millis(80));
            }
            out.push(p);
        }
        assert_eq!(out, direct_mkv);
    }
}

#[test]
fn sequential_handoff_skips_cached_blocks_and_cancels_prefetch() {
    // 1. After reading into block 1 with blocks 2..3 already cached (and more queued),
    //    hinting Sequential must not re-download the cached blocks or keep fetching queued ones (HTTP-D28).
    let data = synthetic_data(256 * 1024);
    let b = ServerBehavior::new(data.clone());
    let release = Arc::new(AtomicBool::new(false));
    b.gates
        .lock()
        .unwrap()
        .push((4 * 16 * 1024, release.clone()));
    let srv = TestServer::start(b.clone());

    let mut cfg = HttpConfig::new(srv.url());
    cfg.warm_open_connection = false;
    cfg.reuse_open_response = false;
    cfg.block_size = 16 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 4;
    // One worker leaves block 5 queued while block 4 is held mid-body.
    cfg.fetch_threads = 1;

    let mut src = HttpSource::open(cfg.clone(), Mode::Auto).expect("open");
    let mut out = Vec::with_capacity(data.len());
    let mut chunk = [0u8; 4096];

    // Read 20 KiB (all of block 0 + 4 KiB of block 1). This triggers block 0 + block 1 demand
    // misses and queues speculative prefetch for blocks 2..5.
    let mut pos = 0usize;
    while pos < 20 * 1024 {
        let n = src.read_at(pos as u64, &mut chunk).expect("prefix read");
        assert!(n > 0);
        out.extend_from_slice(&chunk[..n]);
        pos += n;
    }

    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    assert_eq!(src.stats().cached_bytes, 4 * 16 * 1024);
    src.hint(TransportHint::Sequential);
    release.store(true, Ordering::SeqCst);
    while pos < data.len() {
        let n = src.read_at(pos as u64, &mut chunk).expect("seq read");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
        pos += n;
    }

    assert_eq!(out, data);
    let stats = src.stats();
    // At most the 4 KiB open probe + one in-flight 16 KiB block aborted mid-transfer.
    let max_expected =
        data.len() as u64 + u64::from(cfg.open_probe_bytes) + u64::from(cfg.block_size);
    assert!(
        stats.bytes_received <= max_expected,
        "expected bytes_received ({}) <= {} (file {} + probe {} + 1 block)",
        stats.bytes_received,
        max_expected,
        data.len(),
        cfg.open_probe_bytes
    );

    // 2. Hinting Sequential while still inside the open probe prefix starts the stream at
    //    `open_probe_bytes` and downloads the file with zero extra bytes.
    let srv2 = TestServer::start(ServerBehavior::new(data.clone()));
    let mut cfg2 = HttpConfig::new(srv2.url());
    cfg2.reuse_open_response = false;
    cfg2.warm_open_connection = false;
    cfg2.block_size = 16 * 1024;
    cfg2.open_probe_bytes = 4 * 1024;

    let mut src2 = HttpSource::open(cfg2, Mode::Auto).expect("open 2");
    let mut out2 = Vec::with_capacity(data.len());
    let mut pos2 = 0usize;
    let n = src2.read_at(0, &mut chunk[..1024]).expect("probe read");
    out2.extend_from_slice(&chunk[..n]);
    pos2 += n;

    src2.hint(TransportHint::Sequential);
    while pos2 < data.len() {
        let n = src2.read_at(pos2 as u64, &mut chunk).expect("seq read 2");
        if n == 0 {
            break;
        }
        out2.extend_from_slice(&chunk[..n]);
        pos2 += n;
    }

    assert_eq!(out2, data);
    assert_eq!(
        src2.stats().bytes_received,
        data.len() as u64,
        "sequential handoff from probe prefix should download zero extra bytes"
    );
}

#[test]
fn shared_client_reuses_connections_across_sources() {
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.keep_alive_idle = Some(Duration::from_secs(5));
    let srv = TestServer::start(b);

    let client = HttpClient::new(&HttpClientConfig::default()).expect("client");
    let n_sources = 10u64;
    for _ in 0..n_sources {
        let mut src =
            HttpSource::open_with_client(&client, HttpConfig::new(srv.url()), Mode::Progressive)
                .expect("open_with_client");
        let mut out = Vec::with_capacity(data.len());
        let mut buf = [0u8; 8192];
        let mut pos = 0u64;
        loop {
            let n = src.read_at(pos, &mut buf).expect("read");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            pos += n as u64;
        }
        assert_eq!(out, data);
    }
    let shared_conns = srv.connections();
    assert!(
        shared_conns <= 2,
        "expected shared client to reuse connections (<= 2), got {shared_conns} for {n_sources} sources"
    );

    // Without a shared client, each HttpSource::open creates its own pool and TCP connection.
    let mut b2 = ServerBehavior::new(data.clone());
    b2.keep_alive_idle = Some(Duration::from_secs(5));
    let srv2 = TestServer::start(b2);
    for _ in 0..n_sources {
        let mut src =
            HttpSource::open(HttpConfig::new(srv2.url()), Mode::Progressive).expect("open private");
        let mut out = Vec::with_capacity(data.len());
        let mut buf = [0u8; 8192];
        let mut pos = 0u64;
        loop {
            let n = src.read_at(pos, &mut buf).expect("read");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            pos += n as u64;
        }
        assert_eq!(out, data);
    }
    let private_conns = srv2.connections();
    assert!(
        private_conns >= n_sources,
        "expected private clients to open ~{n_sources} connections, got {private_conns}"
    );
}

#[test]
fn shared_client_cancel_isolation() {
    let data = synthetic_data(32 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.keep_alive_idle = Some(Duration::from_secs(5));
    let srv = TestServer::start(b);

    let client = HttpClient::new(&HttpClientConfig::default()).expect("client");
    let mut src1 = HttpSource::open_with_client(&client, HttpConfig::new(srv.url()), Mode::Auto)
        .expect("open 1");
    let mut src2 = HttpSource::open_with_client(&client, HttpConfig::new(srv.url()), Mode::Auto)
        .expect("open 2");

    let cancel1 = src1.cancel_handle();
    cancel1.cancel();

    let mut buf = [0u8; 1024];
    assert!(matches!(src1.read_at(0, &mut buf), Err(IoError::Aborted)));
    assert!(src1.aborted());
    assert!(!src2.aborted());

    // Second source on the same client keeps reading normally.
    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0u64;
    loop {
        let n = src2.read_at(pos, &mut buf).expect("src2 read");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        pos += n as u64;
    }
    assert_eq!(out, data);
}

#[test]
fn shared_client_auth_isolation() {
    let data = synthetic_data(16 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.keep_alive_idle = Some(Duration::from_secs(5));
    let seen_auths = Arc::clone(&b.seen_auths);
    let srv = TestServer::start(b);

    let client = HttpClient::new(&HttpClientConfig::default()).expect("client");

    let mut cfg1 = HttpConfig::new(srv.url());
    cfg1.headers
        .push(("Authorization".into(), "Bearer token-alpha".into()));
    let mut src1 = HttpSource::open_with_client(&client, cfg1, Mode::Progressive).expect("open 1");
    let mut buf = [0u8; 4096];
    let mut pos = 0u64;
    while src1.read_at(pos, &mut buf).expect("read 1") > 0 {
        pos += 4096;
    }
    drop(src1);

    let mut cfg2 = HttpConfig::new(srv.url());
    cfg2.headers
        .push(("Authorization".into(), "Bearer token-beta".into()));
    let mut src2 = HttpSource::open_with_client(&client, cfg2, Mode::Progressive).expect("open 2");
    pos = 0;
    while src2.read_at(pos, &mut buf).expect("read 2") > 0 {
        pos += 4096;
    }
    drop(src2);

    // Third source with no auth header at all must not inherit either previous token.
    let mut src3 =
        HttpSource::open_with_client(&client, HttpConfig::new(srv.url()), Mode::Progressive)
            .expect("open 3");
    pos = 0;
    while src3.read_at(pos, &mut buf).expect("read 3") > 0 {
        pos += 4096;
    }
    drop(src3);

    let seen = seen_auths.lock().expect("lock").clone();
    assert_eq!(
        seen,
        vec![
            Some("Bearer token-alpha".to_string()),
            Some("Bearer token-beta".to_string()),
            None,
        ]
    );
    assert!(
        srv.connections() <= 2,
        "auth-isolated sources should still reuse the pooled connection, got {}",
        srv.connections()
    );
}

#[test]
fn shared_client_stale_pooled_connection_retried() {
    let data = synthetic_data(16 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.keep_alive_idle = Some(Duration::from_millis(80));
    let srv = TestServer::start(b);

    let client = HttpClient::new(&HttpClientConfig::default()).expect("client");

    // First source uses a connection and returns it to the pool cleanly.
    let mut src1 =
        HttpSource::open_with_client(&client, HttpConfig::new(srv.url()), Mode::Progressive)
            .expect("open 1");
    let mut out1 = Vec::new();
    let mut buf = [0u8; 4096];
    let mut pos = 0u64;
    loop {
        let n = src1.read_at(pos, &mut buf).expect("read 1");
        if n == 0 {
            break;
        }
        out1.extend_from_slice(&buf[..n]);
        pos += n as u64;
    }
    assert_eq!(out1, data);
    drop(src1);

    // Wait longer than the server's keep-alive idle timeout so the pooled socket goes stale.
    thread::sleep(Duration::from_millis(180));

    // Second source on the same client should transparently retry the stale socket with 0 retries counted.
    let mut cfg2 = HttpConfig::new(srv.url());
    cfg2.retry.backoff_base_ms = 5_000;
    let t0 = Instant::now();
    let mut src2 = HttpSource::open_with_client(&client, cfg2, Mode::Progressive).expect("open 2");
    let mut out2 = Vec::new();
    pos = 0;
    loop {
        let n = src2.read_at(pos, &mut buf).expect("read 2");
        if n == 0 {
            break;
        }
        out2.extend_from_slice(&buf[..n]);
        pos += n as u64;
    }
    assert_eq!(out2, data);
    assert_eq!(
        src2.stats().retries,
        0,
        "stale pooled connection retry must not count toward stats().retries"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "stale pooled connection retry must not sleep for backoff, took {:?}",
        t0.elapsed()
    );
}

#[test]
fn interrupt_during_stalled_body_recovers() {
    let data = synthetic_data(128 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.mid_body_stall_after = Some(4096);
    b.mid_body_stall_dur = Duration::from_secs(2);
    let stall_times = Arc::clone(&b.mid_body_stall_times);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.fetch_threads = 2;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let intr = src.interrupter();

    // Arm the mid-body stall after the open probe has completed.
    stall_times.store(1, Ordering::SeqCst);

    let intr_thread = intr.clone();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        intr_thread.interrupt();
    });

    let mut buf = [0u8; 4096];
    let t0 = Instant::now();
    // Block 1 (offset 32 KiB) triggers the stalled fetch.
    let err = src
        .read_at(32 * 1024, &mut buf)
        .expect_err("stalled read should be interrupted");
    let elapsed = t0.elapsed();
    trigger.join().expect("trigger");

    assert_eq!(err, IoError::Interrupted);
    assert!(
        elapsed < Duration::from_millis(300),
        "interrupt took too long: {elapsed:?}"
    );
    assert!(!src.aborted());

    // Sticky until rearm; after rearm, next read on the same source succeeds with exact bytes.
    intr.rearm();
    let n = src
        .read_at(64 * 1024, &mut buf)
        .expect("read after interrupt and rearm must succeed");
    assert_eq!(n, buf.len());
    assert_eq!(&buf[..], &data[64 * 1024..64 * 1024 + 4096]);
}

#[test]
fn interrupt_during_retry_backoff_recovers() {
    let data = synthetic_data(128 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    let fail_503 = Arc::clone(&b.fail_503_times);
    b.retry_after_secs = 10;
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.fetch_threads = 2;
    cfg.retry.backoff_cap_ms = 10_000;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let intr = src.interrupter();

    // Make the next block fetch hit 503 with Retry-After: 10.
    fail_503.store(1, Ordering::SeqCst);

    let intr_thread = intr.clone();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        intr_thread.interrupt();
    });

    let mut buf = [0u8; 4096];
    let t0 = Instant::now();
    let err = src
        .read_at(32 * 1024, &mut buf)
        .expect_err("retry backoff should be interrupted");
    let elapsed = t0.elapsed();
    trigger.join().expect("trigger");

    assert_eq!(err, IoError::Interrupted);
    assert!(
        elapsed < Duration::from_millis(300),
        "interrupt during retry backoff took too long: {elapsed:?}"
    );
    assert!(!src.aborted());

    // After rearm, next read succeeds immediately now that the single 503 was consumed.
    intr.rearm();
    let n = src
        .read_at(64 * 1024, &mut buf)
        .expect("read after backoff interrupt and rearm must succeed");
    assert_eq!(n, buf.len());
    assert_eq!(&buf[..], &data[64 * 1024..64 * 1024 + 4096]);
}

#[test]
fn interrupt_drops_active_sequential_stream() {
    let data = synthetic_data(256 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.body_piece_delay = Duration::from_millis(15);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.stream_buffer = 64 * 1024;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let intr = src.interrupter();

    // Start Sequential streaming from offset 4 KiB.
    let mut buf = [0u8; 4096];
    let n = src.read_at(0, &mut buf).expect("initial read");
    assert_eq!(n, 4096);
    src.hint(TransportHint::Sequential);

    // Trigger interrupt while reading from the slow sequential stream.
    let intr_thread = intr.clone();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        intr_thread.interrupt();
    });

    let mut pos = 4096u64;
    let mut interrupted = false;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(2) {
        match src.read_at(pos, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                assert_eq!(&buf[..n], &data[pos as usize..pos as usize + n]);
                pos += n as u64;
            }
            Err(IoError::Interrupted) => {
                interrupted = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    trigger.join().expect("trigger");
    assert!(interrupted, "expected Sequential read to be interrupted");
    assert!(!src.aborted());

    // After rearm, subsequent read at a new offset (backwards or far ahead) works cleanly.
    intr.rearm();
    let target = 160 * 1024;
    let n = src
        .read_at(target, &mut buf)
        .expect("read at new offset after sequential interrupt must succeed");
    assert_eq!(n, buf.len());
    assert_eq!(&buf[..], &data[target as usize..target as usize + 4096]);
}

#[test]
fn interrupt_cancels_speculative_fetches() {
    let b = ServerBehavior::new(synthetic_data(512 * 1024));
    // Hold all possible responses until the reader observes the interrupt.
    let release = Arc::new(AtomicBool::new(false));
    let gates = b.gates.clone();
    gates
        .lock()
        .unwrap()
        .extend((1..=11).map(|i| (i * 32 * 1024, release.clone())));
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 8;
    cfg.fetch_threads = 2;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let intr = src.interrupter();

    // Queue a big WillRead speculative range (10 blocks = 320 KiB), then demand-read block 1
    // and interrupt it quickly so queued speculative blocks are dropped.
    src.hint(TransportHint::WillRead {
        offset: 64 * 1024,
        len: 320 * 1024,
        priority: HintPriority::Soon,
    });

    let trigger = thread::spawn(move || {
        // Demand may suppress Soon work or wait behind two speculative reads.
        wait_for_cache(|| {
            let pending = gates.lock().unwrap();
            pending.len() <= 9 || !pending.iter().any(|(offset, _)| *offset == 32 * 1024)
        });
        intr.interrupt();
    });

    let mut buf = [0u8; 4096];
    let result = src.read_at(32 * 1024, &mut buf);
    release.store(true, Ordering::SeqCst);
    trigger.join().expect("trigger");
    assert_eq!(result, Err(IoError::Interrupted));

    // Wait briefly for any already-dispatched worker to settle, then verify we did NOT
    // fetch all 10 speculative blocks.
    thread::sleep(Duration::from_millis(120));
    let reqs = srv.requests();
    assert!(
        reqs < 8,
        "expected interrupt to cancel queued speculative fetches, got {reqs} requests"
    );
}

#[test]
fn interrupt_rapid_reversals_stay_consistent() {
    let data = synthetic_data(256 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    b.rtt = Duration::from_millis(15);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.fetch_threads = 2;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let intr = src.interrupter();

    let offsets = [192 * 1024u64, 32 * 1024, 224 * 1024, 64 * 1024, 128 * 1024];
    let mut buf = [0u8; 4096];
    for &off in &offsets {
        intr.interrupt();
        assert_eq!(src.read_at(off, &mut buf), Err(IoError::Interrupted));
        intr.rearm();
        let n = src.read_at(off, &mut buf).expect("read after rearm");
        assert_eq!(n, buf.len());
        assert_eq!(&buf[..], &data[off as usize..off as usize + 4096]);
    }
    assert!(!src.aborted());
}

#[test]
fn cancel_wins_over_interrupt() {
    let data = synthetic_data(128 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data.clone()));

    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let intr = src.interrupter();
    let cancel = src.cancel_handle();

    // Interrupt first: sticky until rearm, source stays usable.
    intr.interrupt();
    let mut buf = [0u8; 1024];
    assert_eq!(src.read_at(0, &mut buf), Err(IoError::Interrupted));
    intr.rearm();
    assert_eq!(src.read_at(0, &mut buf).expect("read after rearm"), 1024);
    assert!(!src.aborted());

    // Now cancel permanently: source is poisoned even if interrupt is called afterwards.
    cancel.cancel();
    intr.interrupt();
    assert!(src.aborted());
    assert_eq!(src.read_at(0, &mut buf), Err(IoError::Aborted));
    assert_eq!(src.read_at(32 * 1024, &mut buf), Err(IoError::Aborted));
}

#[test]
fn shared_interrupter_interrupts_multiple_sources() {
    for reuse in [false, true] {
        check_shared_interrupter_interrupts_multiple_sources(reuse);
    }
}

fn check_shared_interrupter_interrupts_multiple_sources(reuse: bool) {
    let data = synthetic_data(128 * 1024);
    let mut b1 = ServerBehavior::new(data.clone());
    b1.stall_after_first = true;
    let srv1 = TestServer::scripted(b1);

    let mut b2 = ServerBehavior::new(data.clone());
    b2.stall_after_first = true;
    let srv2 = TestServer::scripted(b2);

    let shared = Interrupter::new();

    let mut cfg1 = HttpConfig::new(srv1.url());
    cfg1.reuse_open_response = reuse;
    cfg1.block_size = 32 * 1024;
    cfg1.open_probe_bytes = 4 * 1024;
    cfg1.read_timeout_ms = 500;
    cfg1.stall_timeout_ms = 500;
    cfg1.interrupter = Some(shared.clone());
    let mut src1 = HttpSource::open(cfg1, Mode::Auto).expect("open 1");

    let mut cfg2 = HttpConfig::new(srv2.url());
    cfg2.reuse_open_response = reuse;
    cfg2.block_size = 32 * 1024;
    cfg2.open_probe_bytes = 4 * 1024;
    cfg2.read_timeout_ms = 500;
    cfg2.stall_timeout_ms = 500;
    cfg2.interrupter = Some(shared.clone());
    let mut src2 = HttpSource::open(cfg2, Mode::Auto).expect("open 2");

    let t1 = thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let result = src1.read_at(32 * 1024, &mut buf);
        (src1, result)
    });
    let t2 = thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let result = src2.read_at(32 * 1024, &mut buf);
        (src2, result)
    });

    wait_for_cache(|| {
        srv1.requests() == 2 + u64::from(reuse) && srv2.requests() == 2 + u64::from(reuse)
    });
    shared.interrupt();

    let (mut one, r1) = t1.join().unwrap();
    let (mut two, r2) = t2.join().unwrap();
    assert_eq!(r1, Err(IoError::Interrupted));
    assert_eq!(r2, Err(IoError::Interrupted));
    shared.rearm();
    for src in [&mut one, &mut two] {
        let mut buf = [0; 64];
        assert_eq!(src.read_at(0, &mut buf).unwrap(), 64);
        assert_eq!(buf, data[..64]);
    }
}

#[test]
fn interrupt_between_reads_is_sticky_until_rearm() {
    let data = synthetic_data(128 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data.clone()));

    // 1. Ranged source: interrupt between two reads stays sticky until rearm().
    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open ranged");
    let intr = src.interrupter();

    let mut buf = [0u8; 4096];
    assert_eq!(src.read_at(0, &mut buf).expect("first read"), 4096);
    assert_eq!(&buf[..], &data[0..4096]);

    intr.interrupt();
    assert_eq!(src.read_at(32 * 1024, &mut buf), Err(IoError::Interrupted));
    assert_eq!(src.read_at(64 * 1024, &mut buf), Err(IoError::Interrupted));
    assert!(!src.aborted());

    intr.rearm();
    assert_eq!(src.read_at(64 * 1024, &mut buf).expect("after rearm"), 4096);
    assert_eq!(&buf[..], &data[64 * 1024..64 * 1024 + 4096]);

    // 2. Active Sequential stream: interrupt between reads stays sticky until rearm().
    src.hint(TransportHint::Sequential);
    assert_eq!(
        src.read_at(64 * 1024 + 4096, &mut buf).expect("seq read"),
        4096
    );
    intr.interrupt();
    assert_eq!(
        src.read_at(64 * 1024 + 8192, &mut buf),
        Err(IoError::Interrupted)
    );
    assert_eq!(
        src.read_at(64 * 1024 + 8192, &mut buf),
        Err(IoError::Interrupted)
    );
    intr.rearm();
    assert_eq!(
        src.read_at(96 * 1024, &mut buf).expect("after seq rearm"),
        4096
    );
    assert_eq!(&buf[..], &data[96 * 1024..96 * 1024 + 4096]);

    // 3. Progressive source: interrupt between reads stays sticky until rearm().
    let mut prog =
        HttpSource::open(HttpConfig::new(srv.url()), Mode::Progressive).expect("open prog");
    let prog_intr = prog.interrupter();
    let n1 = prog.read_at(0, &mut buf).expect("prog read 1");
    assert!(n1 > 0);
    assert_eq!(&buf[..n1], &data[..n1]);

    prog_intr.interrupt();
    assert_eq!(prog.read_at(n1 as u64, &mut buf), Err(IoError::Interrupted));
    assert_eq!(prog.read_at(n1 as u64, &mut buf), Err(IoError::Interrupted));
    assert!(!prog.aborted());

    prog_intr.rearm();
    let n2 = prog
        .read_at(n1 as u64, &mut buf)
        .expect("prog read after rearm");
    assert!(n2 > 0);
    assert_eq!(&buf[..n2], &data[n1..n1 + n2]);
}

#[test]
fn shared_interrupter_new_source_inherits_pending_interrupt() {
    let data = synthetic_data(64 * 1024);
    let srv = TestServer::start(ServerBehavior::new(data.clone()));

    let shared = Interrupter::new();
    shared.interrupt();

    // A source opened while a shared interrupter is pending fails reads until rearm().
    let mut cfg = HttpConfig::new(srv.url());
    cfg.block_size = 32 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.interrupter = Some(shared.clone());
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");

    let mut buf = [0u8; 4096];
    assert_eq!(src.read_at(0, &mut buf), Err(IoError::Interrupted));
    assert_eq!(src.read_at(32 * 1024, &mut buf), Err(IoError::Interrupted));
    assert!(!src.aborted());

    shared.rearm();
    let n = src.read_at(32 * 1024, &mut buf).expect("read after rearm");
    assert_eq!(n, 4096);
    assert_eq!(&buf[..], &data[32 * 1024..32 * 1024 + 4096]);
}

#[test]
fn unexpected_range_in_block_fetch() {
    let data = synthetic_data(64 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    // Open probe (req 1) succeeds; mid-file block fetch (req 2) gets 206 starting at 0.
    b.wrong_range_start_after = Some((1, 0));
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 16 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();

    // Probe prefix at 0 is cached.
    let mut buf = [0xAAu8; 4096];
    assert_eq!(src.read_at(0, &mut buf).expect("cached probe"), 4096);
    assert_eq!(&buf[..], &data[..4096]);

    // Mid-file block fetch receives Content-Range starting at 0 instead of 16 KiB.
    buf.fill(0xAA);
    let err = src.read_at(16 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(ref m) if m == "unexpected range"));
    assert_eq!(mon.last_error(), Some(HttpErrorKind::UnexpectedRange));
    assert_eq!(mon.stats().retries, 0);
    assert_eq!(&buf[..], &[0xAAu8; 4096]);

    // Earlier cached prefix was not cleared.
    let reqs_before = srv.requests();
    assert_eq!(src.read_at(0, &mut buf).expect("still cached"), 4096);
    assert_eq!(&buf[..], &data[..4096]);
    assert_eq!(srv.requests(), reqs_before);
}

#[test]
fn unexpected_range_in_sequential_stream() {
    let data = synthetic_data(64 * 1024);
    let mut b = ServerBehavior::new(data.clone());
    // Open probe (req 1) succeeds; sequential stream at 16 KiB (req 2) gets 206 starting at 0.
    b.wrong_range_start_after = Some((1, 0));
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = 16 * 1024;
    cfg.open_probe_bytes = 16 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let mon = src.monitor();

    let mut head = vec![0u8; 16 * 1024];
    assert_eq!(src.read_at(0, &mut head).expect("head"), 16 * 1024);
    assert_eq!(&head[..], &data[..16 * 1024]);

    src.hint(TransportHint::Sequential);
    let mut buf = [0xAAu8; 4096];
    let err = src.read_at(16 * 1024, &mut buf).unwrap_err();
    assert!(matches!(err, IoError::Other(ref m) if m == "unexpected range"));
    assert_eq!(mon.last_error(), Some(HttpErrorKind::UnexpectedRange));
    assert_eq!(mon.stats().retries, 0);
    assert_eq!(&buf[..], &[0xAAu8; 4096]);
}

#[test]
fn unexpected_range_in_open_probe() {
    for reuse in [false, true] {
        check_unexpected_range_in_open_probe(reuse);
    }
}

fn check_unexpected_range_in_open_probe(reuse: bool) {
    let data = synthetic_data(64 * 1024);
    let mut b = ServerBehavior::new(data);
    // For either probe size the server responds with 206 starting at 4096.
    b.wrong_range_start_after = Some((0, 4096));
    b.await_spare = reuse;
    let srv = TestServer::scripted(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = reuse;
    cfg.block_size = 16 * 1024;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.retry = fast_retry();
    let err = match HttpSource::open(cfg, Mode::Auto) {
        Ok(_) => panic!("open should fail on unexpected range"),
        Err(e) => e,
    };
    assert!(matches!(err, IoError::Other(ref m) if m == "unexpected range"));
    assert_eq!(srv.requests(), 1 + u64::from(reuse));
}

#[test]
fn demand_span_fetches_multi_block_read_in_one_request() {
    let block_size = 64 * 1024;
    let data = synthetic_data(10 * block_size);
    let b = ServerBehavior::new(data.clone());
    let seen_ranges = Arc::clone(&b.seen_ranges);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = block_size as u32;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.cache_blocks = 32;
    cfg.max_prefetch_blocks = 16;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let reqs_after_open = srv.requests();
    assert_eq!(reqs_after_open, 1);

    // Read 5 blocks' worth of bytes starting mid-file (offset 2.5 blocks),
    // looping read_at into one big buffer the way read_exact_at does.
    let start = 2 * block_size + block_size / 2;
    let len = 5 * block_size;
    let mut buf = vec![0u8; len];
    let mut pos = 0;
    while pos < buf.len() {
        let n = src
            .read_at((start + pos) as u64, &mut buf[pos..])
            .expect("read");
        assert!(n > 0);
        pos += n;
    }

    assert_eq!(buf, data[start..start + len]);
    assert_eq!(
        srv.requests() - reqs_after_open,
        1,
        "5-block demand read must issue exactly 1 HTTP request after open; ranges={:?}",
        seen_ranges.lock().expect("lock")
    );
}

#[test]
fn demand_span_splits_around_cached_blocks() {
    let block_size = 64 * 1024;
    let data = synthetic_data(10 * block_size);
    let b = ServerBehavior::new(data.clone());
    let seen_ranges = Arc::clone(&b.seen_ranges);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = block_size as u32;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.cache_blocks = 32;
    cfg.max_prefetch_blocks = 16;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");

    // Pre-cache block 4 alone.
    let mut one = vec![0u8; 1024];
    let n = src
        .read_at((4 * block_size) as u64, &mut one)
        .expect("read block 4");
    assert_eq!(n, 1024);
    assert_eq!(one, data[4 * block_size..4 * block_size + 1024]);
    let reqs_before = srv.requests();

    // Now read blocks 2..7 (5 blocks) across already-cached block 4.
    // Should split into span [2, 3] and span [5, 6] without re-fetching block 4.
    let start = 2 * block_size;
    let len = 5 * block_size;
    let mut buf = vec![0u8; len];
    let mut pos = 0;
    while pos < buf.len() {
        let n = src
            .read_at((start + pos) as u64, &mut buf[pos..])
            .expect("read");
        assert!(n > 0);
        pos += n;
    }

    assert_eq!(buf, data[start..start + len]);
    assert_eq!(srv.requests() - reqs_before, 2);

    let ranges = seen_ranges.lock().expect("lock").clone();
    let after_ranges = &ranges[reqs_before as usize..];
    assert_eq!(after_ranges.len(), 2);
    let b4_start = 4 * block_size;
    let b4_end = 5 * block_size;
    for r in after_ranges {
        let hdr = r.as_deref().expect("Range header");
        let (s, e) = parse_range_header(hdr, data.len()).expect("parse range");
        assert!(
            e <= b4_start || s >= b4_end,
            "cached block 4 must not be fetched again; got {hdr}"
        );
    }
}

#[test]
fn demand_span_short_body_retries_at_right_offset() {
    let block_size = 16 * 1024;
    let data = synthetic_data(8 * block_size);
    let mut b = ServerBehavior::new(data.clone());
    // Truncate in the middle of the second block of the span (20 KiB into a 64 KiB span).
    b.short_body_bytes = Some(20 * 1024);
    let short_times = Arc::clone(&b.short_body_times);
    let seen_ranges = Arc::clone(&b.seen_ranges);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = block_size as u32;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");

    // Arm short body on the span request.
    short_times.store(1, Ordering::SeqCst);
    let start = 2 * block_size;
    let len = 4 * block_size;
    let mut buf = vec![0u8; len];
    let mut pos = 0;
    while pos < buf.len() {
        let n = src
            .read_at((start + pos) as u64, &mut buf[pos..])
            .expect("read");
        assert!(n > 0);
        pos += n;
    }

    assert_eq!(buf, data[start..start + len]);
    assert!(src.stats().retries >= 1);

    // Verify the retry resumed at start + 20 KiB, not at start.
    let ranges = seen_ranges.lock().expect("lock").clone();
    let resume_expected = format!("bytes={}-{}", start + 20 * 1024, start + len - 1);
    assert!(
        ranges
            .iter()
            .any(|r| r.as_deref() == Some(resume_expected.as_str())),
        "expected retry range {resume_expected}, got {ranges:?}"
    );
}

#[test]
fn demand_span_interrupt_during_stalled_body_recovers() {
    let block_size = 32 * 1024;
    let data = synthetic_data(8 * block_size);
    let mut b = ServerBehavior::new(data.clone());
    b.mid_body_stall_after = Some(4096);
    b.mid_body_stall_dur = Duration::from_secs(2);
    let stall_times = Arc::clone(&b.mid_body_stall_times);
    let srv = TestServer::start(b);

    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = block_size as u32;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.fetch_threads = 2;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let intr = src.interrupter();

    // Arm the mid-body stall after open probe.
    stall_times.store(1, Ordering::SeqCst);

    let intr_thread = intr.clone();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        intr_thread.interrupt();
    });

    let start = 2 * block_size;
    let len = 4 * block_size;
    let mut buf = vec![0u8; len];
    let t0 = Instant::now();
    let err = src
        .read_at(start as u64, &mut buf)
        .expect_err("stalled span read should be interrupted");
    let elapsed = t0.elapsed();
    trigger.join().expect("trigger");

    assert_eq!(err, IoError::Interrupted);
    assert!(
        elapsed < Duration::from_millis(300),
        "interrupt took too long: {elapsed:?}"
    );
    assert!(!src.aborted());

    // After rearm, the same 4-block read succeeds with exact bytes.
    intr.rearm();
    let mut pos = 0;
    while pos < buf.len() {
        let n = src
            .read_at((start + pos) as u64, &mut buf[pos..])
            .expect("read after rearm must succeed");
        assert!(n > 0);
        pos += n;
    }
    assert_eq!(buf, data[start..start + len]);
}

#[test]
fn demand_span_respects_cap() {
    let block_size = 16 * 1024;
    let data = synthetic_data(12 * block_size);
    let b = ServerBehavior::new(data.clone());
    let seen_ranges = Arc::clone(&b.seen_ranges);
    let srv = TestServer::start(b);

    // cap = min(max_prefetch_blocks=3, cache_blocks/2=4) = 3 blocks.
    let mut cfg = HttpConfig::new(srv.url());
    cfg.reuse_open_response = false;
    cfg.block_size = block_size as u32;
    cfg.open_probe_bytes = 4 * 1024;
    cfg.prefetch_blocks = 0;
    cfg.cache_blocks = 8;
    cfg.max_prefetch_blocks = 3;
    let mut src = HttpSource::open(cfg, Mode::Auto).expect("open");
    let reqs_after_open = srv.requests();

    // Read 7 blocks starting at block 2 (exceeds cap of 3 blocks).
    let start = 2 * block_size;
    let len = 7 * block_size;
    let mut buf = vec![0u8; len];
    let mut pos = 0;
    while pos < buf.len() {
        let n = src
            .read_at((start + pos) as u64, &mut buf[pos..])
            .expect("read");
        assert!(n > 0);
        pos += n;
    }

    assert_eq!(buf, data[start..start + len]);
    let data_reqs = srv.requests() - reqs_after_open;
    assert!(
        data_reqs > 1,
        "read larger than cap must make more than one request; got {data_reqs}"
    );

    let max_bytes = 3 * block_size;
    let ranges = seen_ranges.lock().expect("lock").clone();
    for r in &ranges[reqs_after_open as usize..] {
        let hdr = r.as_deref().expect("Range header");
        let (s, e) = parse_range_header(hdr, data.len()).expect("parse range");
        let req_len = e - s;
        assert!(
            req_len <= max_bytes,
            "request {hdr} ({req_len} bytes) exceeded cap ({max_bytes} bytes)"
        );
    }
}

const BLOCK: u64 = 8192;

#[track_caller]
fn wait_for_cache(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "cache condition timed out");
        thread::sleep(Duration::from_millis(2));
    }
}

fn cache_source(
    b: &ServerBehavior,
    configure: impl FnOnce(&mut HttpConfig),
) -> (TestServer, HttpSource) {
    let server = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(server.url());
    cfg.warm_open_connection = false;
    cfg.reuse_open_response = false;
    cfg.fetch_threads = 1;
    cfg.urgent_fetch_threads = 1;
    cfg.open_probe_bytes = 512;
    cfg.block_size = BLOCK as u32;
    cfg.prefetch_blocks = 0;
    cfg.retry = fast_retry();
    configure(&mut cfg);
    let src = HttpSource::open(cfg, Mode::Auto).unwrap();
    (server, src)
}

// Half-open byte intervals, excluding the open probe.
fn check_ranges(b: &ServerBehavior, expected: &[(u64, u64)]) {
    let ranges = b.seen_ranges.lock().unwrap().clone();
    assert_eq!(
        &ranges[1..],
        expected
            .iter()
            .map(|(a, z)| Some(format!("bytes={a}-{}", z - 1)))
            .collect::<Vec<_>>()
    );
}

fn will_read(src: &mut HttpSource, block: u64, priority: HintPriority) {
    src.hint(TransportHint::WillRead {
        offset: block * BLOCK,
        len: 1,
        priority,
    });
}

// Keep the only worker occupied while the caller queues more work.
fn gated_cache(block: u64) -> (ServerBehavior, TestServer, HttpSource, Arc<AtomicBool>) {
    gated_cache_with(block, |_| {})
}

fn gated_cache_with(
    block: u64,
    configure: impl FnOnce(&mut HttpConfig),
) -> (ServerBehavior, TestServer, HttpSource, Arc<AtomicBool>) {
    let release = Arc::new(AtomicBool::new(false));
    let mut b = ServerBehavior::new(synthetic_data(16 * BLOCK as usize));
    b.release_body = Some(release.clone());
    b.mid_body_stall_after = Some(123);
    let (server, mut src) = cache_source(&b, |cfg| {
        cfg.max_prefetch_blocks = 3;
        configure(cfg);
    });
    b.mid_body_stall_times.store(1, Ordering::SeqCst);
    let before = src.stats().bytes_received;
    will_read(&mut src, block, HintPriority::Soon);
    wait_for_cache(|| src.stats().bytes_received == before + 123);
    (b, server, src, release)
}

// HTTP-D14/D32: even a correctly terminated chunked body can be short of Content-Range.
#[test]
fn cache_retry_last_byte_and_block_boundary() {
    for cut in [BLOCK, 2 * BLOCK - 1] {
        let mut b = ServerBehavior::new(synthetic_data(5 * BLOCK as usize));
        b.short_body_bytes = Some(cut as usize);
        b.clean_chunked_short = true;
        let (_server, mut src) = cache_source(&b, |_| {});
        b.short_body_times.store(1, Ordering::SeqCst);
        let mut buf = vec![0; 2 * BLOCK as usize];
        let mut pos = 0;
        while pos < buf.len() {
            let n = src.read_at(BLOCK + pos as u64, &mut buf[pos..]).unwrap();
            assert!(n > 0);
            pos += n;
        }
        assert_eq!(buf, b.data[BLOCK as usize..3 * BLOCK as usize]);
        check_ranges(&b, &[(BLOCK, 3 * BLOCK), (BLOCK + cut, 3 * BLOCK)]);
        assert_eq!(src.stats().retries, 1);
    }
}

// HTTP-D14/D32: retain completed blocks when the next block exhausts retries.
#[test]
fn cache_retry_exhaustion_preserves_prefix() {
    let mut b = ServerBehavior::new(synthetic_data(6 * BLOCK as usize));
    b.drop_after_bytes = Some(BLOCK as usize + 7);
    b.short_body_bytes = Some(13);
    let (_server, mut src) = cache_source(&b, |cfg| cfg.retry.max_attempts = 2);
    b.drop_times.store(1, Ordering::SeqCst);
    b.short_body_times.store(2, Ordering::SeqCst);
    let mut buf = vec![0; 3 * BLOCK as usize];
    assert_eq!(src.read_at(BLOCK, &mut buf).unwrap(), BLOCK as usize);
    // Drain the worker before checking the retry budget.
    assert_eq!(src.read_at(5 * BLOCK, &mut buf[..1]).unwrap(), 1);
    assert_eq!(src.read_at(BLOCK, &mut buf[..1]).unwrap(), 1);
    check_ranges(
        &b,
        &[
            (BLOCK, 4 * BLOCK),
            (2 * BLOCK + 7, 4 * BLOCK),
            (5 * BLOCK, 6 * BLOCK),
            (5 * BLOCK + 13, 6 * BLOCK),
        ],
    );
    assert_eq!(src.stats().retries, 2);
}

// HTTP-D30: interrupt a partial block during short-body backoff.
#[test]
fn cache_interrupt_short_retry() {
    let mut b = ServerBehavior::new(synthetic_data(6 * BLOCK as usize));
    b.short_body_bytes = Some(317);
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.retry.backoff_base_ms = 10000;
        cfg.retry.backoff_cap_ms = 10000;
        cfg.retry.total_window_ms = 30000;
    });
    b.short_body_times.store(1, Ordering::SeqCst);
    let interrupt = src.interrupter();
    let monitor = src.monitor();
    thread::scope(|s| {
        let read = s.spawn(|| src.read_at(BLOCK, &mut vec![0; 2 * BLOCK as usize]));
        wait_for_cache(|| monitor.stats().retries == 1);
        interrupt.interrupt();
        assert!(matches!(read.join().unwrap(), Err(IoError::Interrupted)));
    });
    wait_for_cache(|| src.stats().interrupted_bytes == 317);
    interrupt.rearm();
    assert_eq!(src.read_at(BLOCK, &mut [0]).unwrap(), 1);
    check_ranges(&b, &[(BLOCK, 3 * BLOCK), (BLOCK, 2 * BLOCK)]);
}

// HTTP-D08/D18: both edges survive, outside speculation is discarded.
#[test]
fn cache_seek_in_flight_edges() {
    for block in [2, 3, 4, 5] {
        let (b, _server, mut src, release) = gated_cache(block);
        will_read(&mut src, 9, HintPriority::Now);
        will_read(&mut src, 10, HintPriority::Soon);
        src.hint(TransportHint::SeekTarget {
            offset: 3 * BLOCK,
            len: 2 * BLOCK,
        });
        will_read(&mut src, 12, HintPriority::Soon);
        release.store(true, Ordering::SeqCst);
        wait_for_cache(|| src.stats().cached_bytes >= 512 + 3 * BLOCK);
        let mut expected = vec![(block * BLOCK, (block + 1) * BLOCK)];
        for idx in [3, 4] {
            if idx != block {
                expected.push((idx * BLOCK, (idx + 1) * BLOCK));
            }
        }
        expected.push((12 * BLOCK, 13 * BLOCK));
        check_ranges(&b, &expected);
        assert_eq!(src.stats().cached_bytes, 512 + 3 * BLOCK);
        if (3..=4).contains(&block) {
            assert_eq!(src.stats().interrupted_bytes, 0);
        } else {
            // The worker may see the abort before or after reading the suffix.
            assert!([123, BLOCK].contains(&src.stats().interrupted_bytes));
        }
    }
}

// HTTP-D07/D08: a used pin moves to LRU, an untouched pin expires on seek two.
#[test]
fn cache_seek_pin_lifetime() {
    let b = ServerBehavior::new(synthetic_data(10 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| cfg.cache_blocks = 1);
    src.hint(TransportHint::IndexAt {
        offset: 2 * BLOCK + 1,
        len: 3 * BLOCK - 1,
    });
    wait_for_cache(|| src.stats().cached_bytes == 512 + 3 * BLOCK);
    let read =
        |src: &mut HttpSource, i: u64| assert_eq!(src.read_at(i * BLOCK, &mut [0]).unwrap(), 1);
    read(&mut src, 2);
    read(&mut src, 7);
    src.hint(TransportHint::SeekTarget { offset: 0, len: 0 });
    assert_eq!(src.stats().cached_bytes, 512 + 4 * BLOCK);
    read(&mut src, 2);
    read(&mut src, 3);
    src.hint(TransportHint::SeekTarget { offset: 0, len: 0 });
    assert_eq!(src.stats().cached_bytes, 512 + BLOCK);
    read(&mut src, 3);
    read(&mut src, 4);
    check_ranges(
        &b,
        &[
            (2 * BLOCK, 3 * BLOCK),
            (3 * BLOCK, 4 * BLOCK),
            (4 * BLOCK, 5 * BLOCK),
            (7 * BLOCK, 8 * BLOCK),
            (4 * BLOCK, 5 * BLOCK),
        ],
    );
}

// HTTP-D06/D07: promote queued work, cap coverage and respect Now before Soon.
#[test]
fn cache_hint_priority_and_cap() {
    let (b, _server, mut src, release) = gated_cache(1);
    will_read(&mut src, 8, HintPriority::Soon);
    src.hint(TransportHint::WillRead {
        offset: 2 * BLOCK,
        len: 6 * BLOCK,
        priority: HintPriority::Now,
    });
    will_read(&mut src, 6, HintPriority::Soon);
    src.hint(TransportHint::IndexAt {
        offset: 6 * BLOCK,
        len: 1,
    });
    will_read(&mut src, 9, HintPriority::Soon);
    release.store(true, Ordering::SeqCst);
    wait_for_cache(|| src.stats().cached_bytes >= 512 + 7 * BLOCK);
    check_ranges(
        &b,
        &[1, 2, 6, 8, 3, 4, 9].map(|i| (i * BLOCK, (i + 1) * BLOCK)),
    );
}

// HTTP-D07/D18: promotion to a pin protects queued work across a seek.
#[test]
fn cache_seek_keeps_promoted_pins() {
    let (b, _server, mut src, release) = gated_cache(1);
    for (i, p) in [(7, HintPriority::Soon), (8, HintPriority::Now)] {
        will_read(&mut src, i, p);
        src.hint(TransportHint::IndexAt {
            offset: i * BLOCK,
            len: 1,
        });
    }
    src.hint(TransportHint::SeekTarget {
        offset: 14 * BLOCK,
        len: 5 * BLOCK,
    });
    will_read(&mut src, 10, HintPriority::Soon);
    release.store(true, Ordering::SeqCst);
    wait_for_cache(|| src.stats().cached_bytes >= 512 + 5 * BLOCK);
    check_ranges(
        &b,
        &[1, 7, 8, 14, 15, 10].map(|i| (i * BLOCK, (i + 1) * BLOCK)),
    );
    src.hint(TransportHint::SeekTarget { offset: 0, len: 0 });
    src.hint(TransportHint::SeekTarget { offset: 0, len: 0 });
    assert_eq!(src.stats().cached_bytes, 512 + 3 * BLOCK);
}

// HTTP-D32: bound a span by half the LRU and round down the inclusive EOF.
#[test]
fn cache_span_half_budget_and_eof() {
    let b = ServerBehavior::new(synthetic_data(9 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| cfg.cache_blocks = 6);
    let mut buf = vec![0; 8 * BLOCK as usize];
    for i in [1, 4, 7] {
        assert_eq!(src.read_at(i * BLOCK, &mut buf).unwrap(), BLOCK as usize);
    }
    check_ranges(
        &b,
        &[
            (BLOCK, 4 * BLOCK),
            (4 * BLOCK, 7 * BLOCK),
            (7 * BLOCK, 9 * BLOCK),
        ],
    );
}

// HTTP-D32: queued pins split spans, unrelated hints survive on either side.
#[test]
fn cache_span_queued_pins() {
    for pin in [2, 4] {
        let (b, _server, mut src, release) = gated_cache(1);
        will_read(&mut src, 0, HintPriority::Soon);
        will_read(&mut src, 3, HintPriority::Soon);
        will_read(&mut src, 9, HintPriority::Soon);
        src.hint(TransportHint::IndexAt {
            offset: pin * BLOCK,
            len: 1,
        });
        let monitor = src.monitor();
        thread::scope(|s| {
            let read = s.spawn(|| src.read_at(2 * BLOCK, &mut vec![0; 5 * BLOCK as usize]));
            wait_for_cache(|| monitor.stats().cache_misses == 1);
            release.store(true, Ordering::SeqCst);
            assert_eq!(read.join().unwrap().unwrap(), BLOCK as usize);
        });
        wait_for_cache(|| src.stats().cached_bytes >= (if pin == 2 { 5 } else { 6 }) * BLOCK);
        let mut ranges = vec![(BLOCK, 2 * BLOCK), (2 * BLOCK, pin.max(3) * BLOCK)];
        if pin == 4 {
            ranges.push((4 * BLOCK, 5 * BLOCK));
        }
        ranges.push((512, BLOCK));
        if pin == 2 {
            ranges.push((3 * BLOCK, 4 * BLOCK));
        }
        ranges.push((9 * BLOCK, 10 * BLOCK));
        check_ranges(&b, &ranges);
    }
}

// HTTP-D07: cap each hint and fall back to LRU when earlier pins fill the budget.
#[test]
fn cache_index_budget() {
    const MIB: u64 = 1024 * 1024;
    let b = ServerBehavior::new(vec![42; 9 * MIB as usize]);
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = MIB as u32;
        cfg.cache_blocks = 1;
    });
    src.hint(TransportHint::IndexAt {
        offset: MIB,
        len: 6 * MIB,
    });
    src.hint(TransportHint::IndexAt {
        offset: 7 * MIB,
        len: MIB,
    });
    src.hint(TransportHint::WillRead {
        offset: 8 * MIB,
        len: MIB,
        priority: HintPriority::Soon,
    });
    wait_for_cache(|| b.seen_ranges.lock().unwrap().len() >= 7);
    assert_eq!(src.read_at(8 * MIB, &mut [0]).unwrap(), 1);
    assert_eq!(src.stats().cached_bytes, 512 + 5 * MIB);
    assert_eq!(src.read_at(7 * MIB, &mut [0]).unwrap(), 1);
    let mut expected = [1, 2, 3, 4, 7, 8]
        .map(|i| (i * MIB, (i + 1) * MIB))
        .to_vec();
    expected.push((7 * MIB, 7 * MIB + 65536));
    check_ranges(&b, &expected);
    assert_eq!(src.stats().cached_bytes, 512 + 5 * MIB);
}

// HTTP-D30: acknowledge an interrupt between reads while a pin is in flight.
#[test]
fn cache_interrupt_retains_pin() {
    let (b, _server, mut src, release) = gated_cache(2);
    src.hint(TransportHint::IndexAt {
        offset: 2 * BLOCK,
        len: 1,
    });
    will_read(&mut src, 6, HintPriority::Now);
    let interrupt = src.interrupter();
    interrupt.interrupt();
    assert!(matches!(
        src.read_at(BLOCK, &mut [0]),
        Err(IoError::Interrupted)
    ));
    interrupt.rearm();
    will_read(&mut src, 9, HintPriority::Soon);
    release.store(true, Ordering::SeqCst);
    wait_for_cache(|| b.seen_ranges.lock().unwrap().len() >= 3);
    assert_eq!(src.read_at(9 * BLOCK, &mut [0]).unwrap(), 1);
    assert_eq!(src.read_at(2 * BLOCK, &mut [0]).unwrap(), 1);
    check_ranges(&b, &[(2 * BLOCK, 3 * BLOCK), (9 * BLOCK, 10 * BLOCK)]);
}

// HTTP-D32: an in-flight hint splits a span, including at its first block.
#[test]
fn cache_span_in_flight() {
    for block in [2, 4] {
        let (b, _server, mut src, release) = gated_cache(block);
        let monitor = src.monitor();
        thread::scope(|s| {
            let read = s.spawn(|| src.read_at(2 * BLOCK, &mut vec![0; 5 * BLOCK as usize]));
            wait_for_cache(|| monitor.stats().cache_misses == 1);
            release.store(true, Ordering::SeqCst);
            assert_eq!(read.join().unwrap().unwrap(), BLOCK as usize);
        });
        // A second demand drains any span left behind the in-flight fetch.
        assert_eq!(src.read_at(9 * BLOCK, &mut [0]).unwrap(), 1);
        let mut expected = vec![(block * BLOCK, (block + 1) * BLOCK)];
        if block == 4 {
            expected.push((2 * BLOCK, 4 * BLOCK));
        }
        expected.push((9 * BLOCK, 10 * BLOCK));
        check_ranges(&b, &expected);
    }
}

// Absence check: give a wrongly queued fetch time to reach the server or the cache.
fn settle() {
    thread::sleep(Duration::from_millis(200));
}

fn read_byte(src: &mut HttpSource, block: u64) {
    assert_eq!(src.read_at(block * BLOCK, &mut [0]).unwrap(), 1);
}

// Serve `release` gated bodies that pause after `stall_after` bytes, armed after the open probe.
fn stalled_cache(
    data: Vec<u8>,
    stall_after: usize,
    configure: impl FnOnce(&mut ServerBehavior),
) -> (ServerBehavior, TestServer, HttpSource, Arc<AtomicBool>) {
    let release = Arc::new(AtomicBool::new(false));
    let mut b = ServerBehavior::new(data);
    b.release_body = Some(release.clone());
    b.mid_body_stall_after = Some(stall_after);
    configure(&mut b);
    let (server, src) = cache_source(&b, |_| {});
    b.mid_body_stall_times.store(1, Ordering::SeqCst);
    (b, server, src, release)
}

// HTTP-D32: read no further than the requested range when the server sends more, and assemble
// a block split across reads.
#[test]
fn cache_overlong_response_stops_at_range_end() {
    let (b, _server, mut src, release) =
        stalled_cache(synthetic_data(6 * BLOCK as usize), 123, |_| {});
    b.overlong_extra.store(300, Ordering::SeqCst);
    let monitor = src.monitor();
    let mut buf = vec![0; 2 * BLOCK as usize];
    thread::scope(|s| {
        let read = s.spawn(|| src.read_at(BLOCK, &mut buf));
        wait_for_cache(|| monitor.stats().bytes_received == 512 + 123);
        release.store(true, Ordering::SeqCst);
        assert_eq!(read.join().unwrap().unwrap(), BLOCK as usize);
    });
    let n = src.read_at(2 * BLOCK, &mut buf[BLOCK as usize..]).unwrap();
    assert_eq!(n, BLOCK as usize);
    assert_eq!(buf, b.data[BLOCK as usize..3 * BLOCK as usize]);
    assert_eq!(src.stats().bytes_received, 512 + 2 * BLOCK);
    assert_eq!(src.stats().retries, 0);
    check_ranges(&b, &[(BLOCK, 3 * BLOCK)]);
}

// HTTP-D30: an interrupt seen as a block completes counts that block and the bytes after it.
#[test]
fn cache_interrupt_counts_completed_block_and_rest() {
    let (b, _server, mut src, release) =
        stalled_cache(synthetic_data(6 * BLOCK as usize), 123, |_| {});
    let monitor = src.monitor();
    let interrupt = src.interrupter();
    thread::scope(|s| {
        let read = s.spawn(|| src.read_at(BLOCK, &mut vec![0; 2 * BLOCK as usize]));
        wait_for_cache(|| monitor.stats().bytes_received == 512 + 123);
        interrupt.interrupt();
        assert!(matches!(read.join().unwrap(), Err(IoError::Interrupted)));
    });
    release.store(true, Ordering::SeqCst);
    wait_for_cache(|| src.stats().interrupted_bytes > 0);
    let stats = src.stats();
    assert_eq!(stats.interrupted_bytes, stats.bytes_received - 512);
    check_ranges(&b, &[(BLOCK, 3 * BLOCK)]);
}

// HTTP-D15/D30: a permanent cancel discards a partial block without counting interrupted
// bytes; an interrupt counts them.
#[test]
fn cache_cancel_is_not_interrupted_bytes() {
    for interrupt in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(4 * BLOCK as usize));
        b.body_piece_delay = Duration::from_millis(15);
        let (_server, mut src) = cache_source(&b, |_| {});
        will_read(&mut src, 1, HintPriority::Soon);
        wait_for_cache(|| src.stats().bytes_received >= 512 + 1024);
        if interrupt {
            src.interrupter().interrupt();
            assert!(matches!(
                src.read_at(0, &mut [0]),
                Err(IoError::Interrupted)
            ));
            wait_for_cache(|| src.stats().interrupted_bytes > 0);
            let stats = src.stats();
            assert_eq!(stats.interrupted_bytes, stats.bytes_received - 512);
        } else {
            src.cancel_handle().cancel();
            settle();
            assert_eq!(src.stats().interrupted_bytes, 0);
        }
    }
    // Cancel during the backoff after a short body.
    let mut b = ServerBehavior::new(synthetic_data(4 * BLOCK as usize));
    b.short_body_bytes = Some(317);
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.retry.backoff_base_ms = 10000;
        cfg.retry.backoff_cap_ms = 10000;
        cfg.retry.total_window_ms = 30000;
    });
    b.short_body_times.store(1, Ordering::SeqCst);
    will_read(&mut src, 1, HintPriority::Soon);
    wait_for_cache(|| src.stats().retries == 1);
    src.cancel_handle().cancel();
    settle();
    assert_eq!(src.stats().interrupted_bytes, 0);
}

// HTTP-D30/D32: an interrupted partial last block is not cached and is fetched again.
#[test]
fn cache_interrupted_partial_last_block_is_not_cached() {
    let data = synthetic_data(3 * BLOCK as usize + 100);
    let (b, _server, mut src, release) = stalled_cache(data, 50, |_| {});
    will_read(&mut src, 3, HintPriority::Soon);
    wait_for_cache(|| src.stats().bytes_received == 512 + 50);
    let interrupt = src.interrupter();
    interrupt.interrupt();
    assert!(matches!(
        src.read_at(0, &mut [0]),
        Err(IoError::Interrupted)
    ));
    interrupt.rearm();
    release.store(true, Ordering::SeqCst);
    // The only worker finishes block 3 before it serves this demand.
    read_byte(&mut src, 1);
    assert_eq!(src.stats().interrupted_bytes, 100);
    let mut buf = [0; 200];
    assert_eq!(src.read_at(3 * BLOCK, &mut buf).unwrap(), 100);
    assert_eq!(buf[..100], b.data[3 * BLOCK as usize..]);
    check_ranges(
        &b,
        &[
            (3 * BLOCK, 3 * BLOCK + 100),
            (BLOCK, 2 * BLOCK),
            (3 * BLOCK, 3 * BLOCK + 100),
        ],
    );
}

// HTTP-D14/D32: with an unknown total, a clean body that ends inside the span is EOF: no retry,
// and the blocks after it read as Ok(0).
#[test]
fn cache_unknown_total_clean_eof() {
    for no_length in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(3 * BLOCK as usize + 100));
        b.unknown_total = true;
        b.no_length = no_length;
        let (_server, mut src) = cache_source(&b, |_| {});
        assert_eq!(src.size(), None);
        let mut buf = vec![0; 3 * BLOCK as usize];
        assert_eq!(src.read_at(2 * BLOCK, &mut buf).unwrap(), BLOCK as usize);
        let n = src.read_at(3 * BLOCK, &mut buf[BLOCK as usize..]).unwrap();
        assert_eq!(n, 100);
        assert_eq!(buf[..BLOCK as usize + 100], b.data[2 * BLOCK as usize..]);
        for pos in [3 * BLOCK + 100, 4 * BLOCK, 5 * BLOCK - 1] {
            assert_eq!(src.read_at(pos, &mut buf).unwrap(), 0);
        }
        assert_eq!(src.stats().retries, 0);
        check_ranges(&b, &[(2 * BLOCK, 5 * BLOCK)]);
    }
}

// HTTP-D30/D34: the worker may observe the abort before it reads the clean close.
#[test]
fn cache_interrupted_clean_eof_after_rearm() {
    let data = synthetic_data(3 * BLOCK as usize);
    let (b, _server, mut src, release) =
        stalled_cache(data, BLOCK as usize, |b| b.no_length = true);
    let mut buf = vec![0; 3 * BLOCK as usize];
    assert_eq!(src.read_at(2 * BLOCK, &mut buf).unwrap(), BLOCK as usize);
    let interrupt = src.interrupter();
    interrupt.interrupt();
    assert!(matches!(
        src.read_at(0, &mut [0]),
        Err(IoError::Interrupted)
    ));
    interrupt.rearm();
    release.store(true, Ordering::SeqCst);
    // The only worker finishes the span before it serves this demand.
    read_byte(&mut src, 1);
    assert_eq!(src.read_at(3 * BLOCK, &mut buf).unwrap(), 0);
    assert_eq!(src.read_at(4 * BLOCK, &mut buf).unwrap(), 0);
    assert_eq!(src.stats().interrupted_bytes, 0);
    assert_eq!(src.monitor().last_error(), None);
    let mut expected = vec![(2 * BLOCK, 5 * BLOCK), (BLOCK, 2 * BLOCK)];
    // If the abort won, the first past-end read discovers the length via 416.
    if src.size().is_some() {
        assert_eq!(src.size(), Some(3 * BLOCK));
        expected.push((3 * BLOCK, 6 * BLOCK));
    }
    check_ranges(&b, &expected);
}

// HTTP-D18/D32: no read-ahead for a miss that joins an in-flight span, nor past EOF.
#[test]
fn cache_read_ahead_skips_spans_and_eof() {
    let release = Arc::new(AtomicBool::new(false));
    let mut b = ServerBehavior::new(synthetic_data(16 * BLOCK as usize));
    b.release_body = Some(release.clone());
    b.mid_body_stall_after = Some(BLOCK as usize);
    let (_server, mut src) = cache_source(&b, |cfg| cfg.prefetch_blocks = 2);
    read_byte(&mut src, 1);
    b.mid_body_stall_times.store(1, Ordering::SeqCst);
    // Sequential, but a span: blocks 3 and 4 stay in flight behind the stall.
    let mut buf = vec![0; 3 * BLOCK as usize];
    assert_eq!(src.read_at(2 * BLOCK, &mut buf).unwrap(), BLOCK as usize);
    let monitor = src.monitor();
    thread::scope(|s| {
        s.spawn(|| {
            wait_for_cache(|| monitor.stats().cache_misses == 3);
            release.store(true, Ordering::SeqCst);
        });
        read_byte(&mut src, 3);
    });
    settle();
    check_ranges(&b, &[(BLOCK, 2 * BLOCK), (2 * BLOCK, 5 * BLOCK)]);

    // Read-ahead from the last block queues nothing that could evict cached blocks.
    let b = ServerBehavior::new(synthetic_data(4 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.prefetch_blocks = 2;
        cfg.cache_blocks = 2;
    });
    read_byte(&mut src, 2);
    read_byte(&mut src, 3);
    settle();
    read_byte(&mut src, 2);
    read_byte(&mut src, 3);
    check_ranges(&b, &[(2 * BLOCK, 3 * BLOCK), (3 * BLOCK, 4 * BLOCK)]);
}

// HTTP-D06/D07: hints ignore an empty range and stop at EOF, so nothing past EOF takes LRU
// slots from fetched blocks.
#[test]
fn cache_hints_stop_at_eof() {
    for index in [false, true] {
        let (b, _server, mut src, release) = gated_cache_with(1, |cfg| cfg.cache_blocks = 3);
        src.hint(TransportHint::WillRead {
            offset: 5 * BLOCK,
            len: 0,
            priority: HintPriority::Now,
        });
        src.hint(TransportHint::IndexAt {
            offset: 5 * BLOCK,
            len: 0,
        });
        let (offset, len) = (15 * BLOCK, 3 * BLOCK);
        src.hint(if index {
            TransportHint::IndexAt { offset, len }
        } else {
            TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Now,
            }
        });
        // Queued behind anything the hint above queued.
        will_read(&mut src, 12, HintPriority::Soon);
        release.store(true, Ordering::SeqCst);
        wait_for_cache(|| b.seen_ranges.lock().unwrap().len() >= 4);
        for i in [12, 1, 15] {
            read_byte(&mut src, i);
        }
        check_ranges(&b, &[1, 15, 12].map(|i| (i * BLOCK, (i + 1) * BLOCK)));
    }
}

// HTTP-D04: evict the least recently used block; a hit makes a block recent again.
#[test]
fn cache_lru_eviction_order() {
    // Hint-fetched blocks: no reader touches them before eviction.
    let b = ServerBehavior::new(synthetic_data(16 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| cfg.cache_blocks = 6);
    src.hint(TransportHint::WillRead {
        offset: BLOCK,
        len: 12 * BLOCK,
        priority: HintPriority::Soon,
    });
    wait_for_cache(|| b.seen_ranges.lock().unwrap().len() >= 13);
    for i in (7..=12).rev() {
        read_byte(&mut src, i);
    }
    check_ranges(
        &b,
        &(1..=12)
            .map(|i| (i * BLOCK, (i + 1) * BLOCK))
            .collect::<Vec<_>>(),
    );

    // A hit block outlives an older one in a two-block cache. Each round uses new blocks, so
    // a tie would not always be broken the same way.
    let b = ServerBehavior::new(synthetic_data(40 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| cfg.cache_blocks = 2);
    let mut expected = Vec::new();
    for r in 0..13 {
        let [x, y, z] = [1, 2, 3].map(|i| 3 * r + i);
        for i in [x, y, x, z, x] {
            read_byte(&mut src, i);
        }
        expected.extend([x, y, z].map(|i| (i * BLOCK, (i + 1) * BLOCK)));
    }
    check_ranges(&b, &expected);
}

// HTTP-D15: dropping the source waits for its worker, so no transfer continues afterwards.
#[test]
fn cache_drop_joins_workers() {
    let mut b = ServerBehavior::new(synthetic_data(8 * BLOCK as usize));
    b.mid_body_stall_after = Some(123);
    b.mid_body_stall_dur = Duration::from_millis(200);
    let (server, mut src) = cache_source(&b, |_| {});
    b.mid_body_stall_times.store(1, Ordering::SeqCst);
    will_read(&mut src, 1, HintPriority::Soon);
    will_read(&mut src, 5, HintPriority::Soon);
    let monitor = src.monitor();
    wait_for_cache(|| monitor.stats().bytes_received == 512 + 123);
    drop(src);
    let received = monitor.stats().bytes_received;
    thread::sleep(Duration::from_millis(400));
    assert_eq!(monitor.stats().bytes_received, received);
    assert_eq!(server.requests(), 2);
}

// HTTP-D33
#[test]
fn cache_capped_ranges() {
    for (blocks, cap) in [(3, 3001), (3, 12001), (1, 3001)] {
        let mut b = ServerBehavior::new(synthetic_data(5 * BLOCK as usize));
        b.range_cap = Some(cap);
        let (_server, mut src) = cache_source(&b, |cfg| cfg.retry.max_attempts = 1);
        let end = (1 + blocks) * BLOCK;
        let mut buf = vec![0; (blocks * BLOCK) as usize];
        let mut pos = BLOCK;
        while pos < end {
            let n = src
                .read_at(pos, &mut buf[(pos - BLOCK) as usize..])
                .unwrap();
            assert!(n > 0);
            pos += n as u64;
        }
        assert_eq!(buf, b.data[BLOCK as usize..end as usize]);
        assert_eq!(src.stats().retries, 0);
        check_ranges(
            &b,
            &(BLOCK..end)
                .step_by(cap)
                .map(|p| (p, end))
                .collect::<Vec<_>>(),
        );
    }
}

#[test]
fn sequential_capped_ranges() {
    let mut b = ServerBehavior::new(synthetic_data(4 * BLOCK as usize + 123));
    b.range_cap = Some(3001);
    let (_server, mut src) = cache_source(&b, |cfg| cfg.retry.max_attempts = 1);
    src.hint(TransportHint::Sequential);
    let mut buf = vec![0; b.data.len()];
    let mut pos = 0;
    while pos < buf.len() {
        let n = src.read_at(pos as u64, &mut buf[pos..]).unwrap();
        assert!(n > 0);
        pos += n;
    }
    assert_eq!(buf, *b.data);
    assert_eq!(src.read_at(pos as u64, &mut [0]).unwrap(), 0);
    assert_eq!(src.stats().retries, 0);
    assert!(src.stats().reconnects > 0);
}

#[test]
fn cache_capped_range_limit() {
    let mut b = ServerBehavior::new(synthetic_data(2 * BLOCK as usize));
    b.range_cap = Some(1);
    let (_server, mut src) = cache_source(&b, |_| {});
    assert!(src.read_at(BLOCK, &mut [0]).is_err());
    assert_eq!(
        src.monitor().last_error(),
        Some(HttpErrorKind::Truncated { at: BLOCK + 65 })
    );
    assert_eq!(src.stats().retries, 0);
    assert_eq!(b.seen_ranges.lock().unwrap().len(), 66);
}

#[test]
fn cache_interrupt_capped_range() {
    let mut b = ServerBehavior::new(synthetic_data(2 * BLOCK as usize));
    b.range_cap = Some(3001);
    b.rtt = Duration::from_millis(80);
    let (_server, mut src) = cache_source(&b, |_| {});
    let interrupt = src.interrupter();
    thread::scope(|s| {
        let read = s.spawn(|| src.read_at(BLOCK, &mut [0]));
        wait_for_cache(|| b.seen_ranges.lock().unwrap().len() >= 3);
        interrupt.interrupt();
        assert!(matches!(read.join().unwrap(), Err(IoError::Interrupted)));
    });
    interrupt.rearm();
    let mut buf = vec![0; BLOCK as usize];
    assert_eq!(src.read_at(BLOCK, &mut buf).unwrap(), buf.len());
    assert_eq!(buf, b.data[BLOCK as usize..]);
}

#[test]
fn cache_capped_range_validation() {
    for changed in [false, true] {
        let mut b = ServerBehavior::new(synthetic_data(3 * BLOCK as usize));
        b.range_cap = Some(3001);
        let expected = if changed {
            b.etag = Some("\"v1\"".into());
            b.etag_v2 = Some("\"v2\"".into());
            b.etag_change_after = Some(2);
            HttpErrorKind::SourceChanged
        } else {
            b.wrong_range_start_after = Some((2, 0));
            HttpErrorKind::Truncated { at: BLOCK + 3001 }
        };
        let (_server, mut src) = cache_source(&b, |_| {});
        assert!(src.read_at(BLOCK, &mut [0]).is_err());
        assert_eq!(src.monitor().last_error(), Some(expected));
        assert_eq!(src.stats().retries, 0);
    }
}

// HTTP-D34
#[test]
fn cache_416_learns_size() {
    for start in [3 * BLOCK, 4 * BLOCK] {
        let mut b = ServerBehavior::new(synthetic_data(3 * BLOCK as usize));
        b.unknown_total = true;
        let (_server, mut src) = cache_source(&b, |_| {});
        assert_eq!(src.size(), None);
        assert_eq!(src.read_at(start, &mut [0]).unwrap(), 0);
        assert_eq!(src.size(), Some(3 * BLOCK));
        assert_eq!(src.read_at(5 * BLOCK, &mut [0]).unwrap(), 0);
        assert_eq!(src.monitor().last_error(), None);
        assert_eq!(src.stats().retries, 0);
        check_ranges(&b, &[(start, start + BLOCK)]);
    }
}

#[test]
fn cache_416_known_size() {
    let mut b = ServerBehavior::new(synthetic_data(3 * BLOCK as usize));
    b.fixed_status = Some(416);
    b.fixed_status_after = 1;
    let (_server, mut src) = cache_source(&b, |_| {});
    assert_eq!(src.read_at(4 * BLOCK, &mut [0]).unwrap(), 0);
    assert_eq!(src.monitor().last_error(), None);
    check_ranges(&b, &[]);
    assert!(src.read_at(BLOCK, &mut [0]).is_err());
    assert_eq!(
        src.monitor().last_error(),
        Some(HttpErrorKind::RangeNotSatisfiable)
    );
    check_ranges(&b, &[(BLOCK, 2 * BLOCK)]);
}

#[test]
fn sequential_416_learns_size() {
    let mut b = ServerBehavior::new(synthetic_data(BLOCK as usize));
    b.unknown_total = true;
    let (_server, mut src) = cache_source(&b, |cfg| cfg.open_probe_bytes = BLOCK as u32);
    assert_eq!(src.size(), None);
    src.hint(TransportHint::Sequential);
    assert_eq!(src.read_at(BLOCK, &mut [0]).unwrap(), 0);
    assert_eq!(src.size(), Some(BLOCK));
    assert_eq!(src.monitor().last_error(), None);
    assert_eq!(
        b.seen_ranges.lock().unwrap()[1..],
        [Some(format!("bytes={BLOCK}-"))]
    );
}

// Hold the 206 body for `block` after 123 bytes until the returned flag is set.
fn gate(b: &ServerBehavior, block: u64) -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    b.gates
        .lock()
        .unwrap()
        .push(((block * BLOCK) as usize, flag.clone()));
    flag
}

fn wait_for_requests(b: &ServerBehavior, n: usize) {
    wait_for_cache(|| b.seen_ranges.lock().unwrap().len() >= n);
}

fn wait_for_block_request(b: &ServerBehavior, block: u64) {
    let hdr = Some(format!(
        "bytes={}-{}",
        block * BLOCK,
        (block + 1) * BLOCK - 1
    ));
    wait_for_cache(|| b.seen_ranges.lock().unwrap().contains(&hdr));
}

// HTTP-D07/D18: pinning a queued WillRead block (same or lower priority) makes it
// non-speculative, so a later SeekTarget elsewhere does not abort its fetch.
#[test]
fn cache_pin_clears_speculation_of_queued_hint() {
    for priority in [HintPriority::Now, HintPriority::Soon] {
        let b = ServerBehavior::new(synthetic_data(16 * BLOCK as usize));
        let (_server, mut src) = cache_source(&b, |_| {});
        let release1 = gate(&b, 1);
        let release5 = gate(&b, 5);
        will_read(&mut src, 1, HintPriority::Soon);
        wait_for_requests(&b, 2);
        will_read(&mut src, 5, priority);
        src.hint(TransportHint::IndexAt {
            offset: 5 * BLOCK,
            len: 1,
        });
        release1.store(true, Ordering::SeqCst);
        // Block 5 is in flight, its body held after 123 bytes.
        wait_for_requests(&b, 3);
        src.hint(TransportHint::SeekTarget {
            offset: 10 * BLOCK,
            len: 1,
        });
        release5.store(true, Ordering::SeqCst);
        wait_for_requests(&b, 4);
        read_byte(&mut src, 10);
        read_byte(&mut src, 5);
        check_ranges(&b, &[1, 5, 10].map(|i| (i * BLOCK, (i + 1) * BLOCK)));
        assert_eq!(src.stats().interrupted_bytes, 0);
    }
}

// HTTP-D32: a new span drops the queued single-block hints it covers, from its first to its
// last block, and keeps those before and after it. The span fails here, so a covered hint
// that was wrongly kept would be fetched afterwards.
#[test]
fn cache_span_drops_covered_queued_hints() {
    let b = ServerBehavior::new(synthetic_data(16 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| cfg.retry.max_attempts = 1);
    let release = gate(&b, 1);
    will_read(&mut src, 1, HintPriority::Soon);
    wait_for_requests(&b, 2);
    for i in [0, 2, 3, 4, 5, 9] {
        will_read(&mut src, i, HintPriority::Soon);
    }
    b.fail_503_times.store(1, Ordering::SeqCst);
    let monitor = src.monitor();
    thread::scope(|s| {
        let read = s.spawn(|| src.read_at(2 * BLOCK, &mut vec![0; 3 * BLOCK as usize]));
        wait_for_cache(|| monitor.stats().cache_misses == 1);
        release.store(true, Ordering::SeqCst);
        assert!(read.join().unwrap().is_err());
    });
    wait_for_block_request(&b, 9);
    check_ranges(
        &b,
        &[
            (BLOCK, 2 * BLOCK),
            (2 * BLOCK, 5 * BLOCK),
            (512, BLOCK),
            (5 * BLOCK, 6 * BLOCK),
            (9 * BLOCK, 10 * BLOCK),
        ],
    );
}

// HTTP-D32: a span stops before a cached or in-flight block, so queued hints past that block
// stay queued and are fetched.
#[test]
fn cache_span_stops_before_cached_or_in_flight_block() {
    for in_flight in [false, true] {
        let b = ServerBehavior::new(synthetic_data(16 * BLOCK as usize));
        let (_server, mut src) = cache_source(&b, |_| {});
        let mut expected = vec![4];
        if !in_flight {
            read_byte(&mut src, 4);
            expected.push(1);
        }
        let busy = if in_flight { 4 } else { 1 };
        let release = gate(&b, busy);
        will_read(&mut src, busy, HintPriority::Soon);
        wait_for_block_request(&b, busy);
        will_read(&mut src, 6, HintPriority::Soon);
        will_read(&mut src, 9, HintPriority::Soon);
        let misses = src.stats().cache_misses;
        let monitor = src.monitor();
        thread::scope(|s| {
            let read = s.spawn(|| src.read_at(2 * BLOCK, &mut vec![0; 6 * BLOCK as usize]));
            wait_for_cache(|| monitor.stats().cache_misses == misses + 1);
            release.store(true, Ordering::SeqCst);
            assert_eq!(read.join().unwrap().unwrap(), BLOCK as usize);
        });
        wait_for_block_request(&b, 9);
        let mut ranges: Vec<_> = expected
            .iter()
            .map(|&i| (i * BLOCK, (i + 1) * BLOCK))
            .collect();
        ranges.extend([(2 * BLOCK, 4 * BLOCK), (6 * BLOCK, 7 * BLOCK)]);
        ranges.push((9 * BLOCK, 10 * BLOCK));
        check_ranges(&b, &ranges);
    }
}

// HTTP-D32: a span reaches the short last block of the file.
#[test]
fn cache_span_includes_short_last_block() {
    let total = BLOCK as usize + 1;
    let b = ServerBehavior::new(synthetic_data(total));
    let (_server, mut src) = cache_source(&b, |_| {});
    let mut buf = vec![0; total];
    let n = src.read_at(600, &mut buf).unwrap();
    assert_eq!(n, BLOCK as usize - 600);
    assert_eq!(buf[..n], b.data[600..BLOCK as usize]);
    check_ranges(&b, &[(512, total as u64)]);
}

// HTTP-D08: a SeekTarget past EOF queues nothing past the last block, so no empty
// past-EOF blocks take LRU slots from fetched ones.
#[test]
fn cache_seek_target_stops_at_eof() {
    let b = ServerBehavior::new(synthetic_data(16 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| cfg.cache_blocks = 3);
    src.hint(TransportHint::SeekTarget {
        offset: 15 * BLOCK,
        len: 3 * BLOCK,
    });
    // Queued behind anything the SeekTarget queued.
    will_read(&mut src, 12, HintPriority::Soon);
    wait_for_cache(|| src.stats().cached_bytes == 512 + 2 * BLOCK);
    read_byte(&mut src, 15);
    read_byte(&mut src, 12);
    check_ranges(&b, &[15, 12].map(|i| (i * BLOCK, (i + 1) * BLOCK)));
}

#[test]
fn invalid_proxy_does_not_expose_userinfo() {
    let mut cfg = HttpConfig::new("http://127.0.0.1/");
    cfg.proxy = Some("unsupported://private-marker@127.0.0.1".into());
    assert!(!format!("{cfg:?}").contains("private-marker"));
    let Err(IoError::Other(message)) = HttpSource::open(cfg, Mode::Progressive) else {
        panic!("expected invalid proxy error");
    };
    assert!(message.contains("proxy"));
    assert!(!message.contains("private-marker"));
}

#[test]
fn only_configured_proxy_receives_connect() {
    for own in [false, true] {
        check_configured_proxy(own);
    }
}
fn check_configured_proxy(own: bool) {
    let data = synthetic_data(1024);
    let mut b = ServerBehavior::new(data.clone());
    b.keep_alive_idle = Some(Duration::from_secs(5));
    let srv = TestServer::start(b);
    let client = HttpClient::new(&Default::default()).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let target = srv.addr;
    let connects = Arc::new(AtomicUsize::new(0));
    let count = connects.clone();
    let proxy = thread::spawn(move || {
        let (mut downstream, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(&downstream).lines();
        let request = lines.next().unwrap();
        assert!(request.unwrap().starts_with(&format!("CONNECT {target} ")));
        count.fetch_add(1, Ordering::SeqCst);
        for line in lines {
            if line.unwrap().is_empty() {
                break;
            }
        }
        let mut upstream = TcpStream::connect(target).unwrap();
        downstream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .unwrap();
        let mut reader = downstream.try_clone().unwrap();
        let mut writer = upstream.try_clone().unwrap();
        let upload = thread::spawn(move || {
            let _ = std::io::copy(&mut reader, &mut writer);
            let _ = writer.shutdown(Shutdown::Write);
        });
        let _ = std::io::copy(&mut upstream, &mut downstream);
        let _ = downstream.shutdown(Shutdown::Both);
        upload.join().unwrap();
    });
    for enabled in [false, true] {
        let mut cfg = HttpConfig::new(srv.url());
        cfg.proxy = enabled.then(|| format!("http://{addr}"));
        if own && enabled {
            cfg.own_connections = true;
            cfg.warm_open_connection = false;
            let reader = huitzil_transport_http::SharedReader::new(&client, cfg);
            assert_eq!(reader.open(), Ok(data.len() as u64));
            let mut buf = vec![0; data.len()];
            assert_eq!(reader.read_at(0, &mut buf), Ok(data.len()));
            assert_eq!(buf, data);
            reader.close();
        } else {
            let mut src = HttpSource::open_with_client(&client, cfg, Mode::Progressive).unwrap();
            let mut buf = vec![0; data.len()];
            assert_eq!(src.read_at(0, &mut buf).unwrap(), data.len());
            assert_eq!(buf, data);
            assert_eq!(src.read_at(data.len() as u64, &mut [0]).unwrap(), 0);
        }
        assert_eq!(srv.connections(), 1 + u64::from(enabled));
        assert_eq!(connects.load(Ordering::SeqCst), usize::from(enabled));
    }
    proxy.join().unwrap();
}

// HTTP-D36: a probe can cover whole granules and a prefix of the next one.
#[test]
fn cold_probe_suffix_and_sequential_handoff() {
    const G: u64 = 65536;
    let b = ServerBehavior::new(synthetic_data(8 * G as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 4 * G as u32;
        cfg.open_probe_bytes = G as u32 + 123;
    });
    let mut buf = [0; 256];
    for off in [G + 123, G - 256, G, G + 100] {
        assert_eq!(src.read_at(off, &mut buf).unwrap(), buf.len());
        assert_eq!(buf, b.data[off as usize..off as usize + buf.len()]);
    }
    check_ranges(&b, &[(G + 123, 2 * G)]);
    assert_eq!(src.stats().bytes_received, 2 * G);
    assert_eq!(src.stats().cached_bytes, 2 * G);
    src.hint(TransportHint::Sequential);
    assert!(src.read_at(2 * G, &mut buf).unwrap() > 0);
    let ranges = b.seen_ranges.lock().unwrap();
    assert_eq!(ranges.len(), 3);
    assert_eq!(ranges[2], Some(format!("bytes={}-", 2 * G)));
}

// HTTP-D37: one unaligned tail window straddles two logical blocks.
#[test]
fn cold_now_tail_is_one_range() {
    const G: u64 = 65536;
    let total = 35 * G + 123;
    let b = ServerBehavior::new(synthetic_data(total as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 16 * G as u32;
        cfg.open_probe_bytes = G as u32;
        cfg.fetch_threads = 2;
        cfg.prefetch_blocks = 4;
    });
    let mut offset = total - 8 * G;
    src.hint(TransportHint::WillRead {
        offset,
        len: 8 * G,
        priority: HintPriority::Now,
    });
    let mut buf = vec![0; 8 * G as usize];
    while offset < total {
        let n = src.read_at(offset, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(buf[..n], b.data[offset as usize..offset as usize + n]);
        offset += n as u64;
    }
    check_ranges(&b, &[(27 * G, total)]);
    assert_eq!(src.stats().bytes_received, total - 26 * G);
}

// HTTP-D37: the configured granule applies to initial demand and index
// hints, then consecutive misses and explicit seeks use logical blocks.
#[test]
fn cold_granules_give_way_to_full_blocks() {
    let b = ServerBehavior::new(synthetic_data(32 * BLOCK as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 4 * BLOCK as u32;
        cfg.open_granule_bytes = BLOCK as u32;
        cfg.open_probe_bytes = BLOCK as u32;
    });
    src.hint(TransportHint::IndexAt {
        offset: 21 * BLOCK + 1,
        len: 100,
    });
    read_byte(&mut src, 21);
    for i in 1..=8 {
        read_byte(&mut src, i);
    }
    src.hint(TransportHint::SeekTarget {
        offset: 14 * BLOCK,
        len: 1,
    });
    read_byte(&mut src, 14);
    check_ranges(
        &b,
        &[(21, 22), (1, 2), (2, 4), (4, 8), (8, 12), (14, 15)].map(|(a, z)| (a * BLOCK, z * BLOCK)),
    );
}

// HTTP-D38: hold the demand body beyond its first granule. A second
// worker can service the index, but must leave earlier Soon work queued.
#[test]
fn cold_demand_holds_back_soon() {
    let release = Arc::new(AtomicBool::new(false));
    let mut b = ServerBehavior::new(synthetic_data(32 * BLOCK as usize));
    b.mid_body_stall_after = Some(BLOCK as usize);
    b.release_body = Some(release.clone());
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.fetch_threads = 2;
        cfg.block_size = 4 * BLOCK as u32;
        cfg.open_granule_bytes = BLOCK as u32;
        cfg.open_probe_bytes = BLOCK as u32;
    });
    b.mid_body_stall_times.store(1, Ordering::SeqCst);
    assert_eq!(
        src.read_at(BLOCK, &mut vec![0; 3 * BLOCK as usize])
            .unwrap(),
        BLOCK as usize
    );
    will_read(&mut src, 8, HintPriority::Soon);
    src.hint(TransportHint::IndexAt {
        offset: 20 * BLOCK,
        len: 1,
    });
    read_byte(&mut src, 20);
    let ranges = b.seen_ranges.lock().unwrap().clone();
    release.store(true, Ordering::SeqCst);
    assert_eq!(ranges.len(), 3);
    read_byte(&mut src, 8);
    check_ranges(
        &b,
        &[
            (BLOCK, 4 * BLOCK),
            (20 * BLOCK, 21 * BLOCK),
            (8 * BLOCK, 9 * BLOCK),
        ],
    );
}

// HTTP-D39: an open scan needs two fills after the probe for the first
// 384 KiB. A later jump must reset the width even after several doublings.
#[test]
fn cold_forward_growth_resets_on_random_miss() {
    const G: u64 = 64 * 1024;
    let b = ServerBehavior::new(synthetic_data(64 * G as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 16 * G as u32;
        cfg.open_probe_bytes = G as u32;
        cfg.prefetch_blocks = 4;
    });
    let mut buf = vec![0; G as usize];
    for i in (0..14).chain([37, 38, 20]) {
        let start = (i * G) as usize;
        assert_eq!(src.read_at(i * G, &mut buf).unwrap(), buf.len());
        assert_eq!(buf, b.data[start..start + buf.len()]);
        if i == 5 {
            check_ranges(&b, &[(G, 2 * G), (2 * G, 6 * G)]);
        }
    }
    check_ranges(
        &b,
        &[(1, 2), (2, 6), (6, 14), (37, 38), (38, 42), (20, 21)].map(|(a, z)| (a * G, z * G)),
    );
}

// TS-D32 announces the timestamp search before the landing window.
#[test]
fn ts_search_and_landing_share_one_fill() {
    const G: u64 = 64 * 1024;
    let total = 64 * G + 123;
    let tail = total - 8 * G;
    let b = ServerBehavior::new(synthetic_data(total as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 16 * G as u32;
        cfg.open_probe_bytes = G as u32;
        cfg.prefetch_blocks = 4;
        cfg.fetch_threads = 2;
    });
    src.hint(TransportHint::WillRead {
        offset: tail,
        len: total - tail,
        priority: HintPriority::Now,
    });
    let mut buf = vec![0; G as usize];
    let mut pos = tail;
    while pos < total {
        let n = src.read_at(pos, &mut buf).unwrap();
        assert!(n > 0);
        pos += n as u64;
    }
    check_ranges(&b, &[(56 * G, total)]);
    src.hint(TransportHint::SeekTarget { offset: 0, len: 0 });
    let mid = 27 * G + 188;
    for offset in [0, tail, mid, mid - G, mid + G] {
        let n = src.read_at(offset, &mut buf[..32 * 1024]).unwrap();
        assert_eq!(n, 32 * 1024);
        assert_eq!(buf[..n], b.data[offset as usize..offset as usize + n]);
    }
    let start = mid - 8 * G;
    src.hint(TransportHint::SeekTarget {
        offset: start,
        len: 9 * G,
    });
    let mut pos = start;
    while pos < mid + G {
        let n = src.read_at(pos, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(buf[..n], b.data[pos as usize..pos as usize + n]);
        pos += n as u64;
    }
    check_ranges(
        &b,
        &[
            (56 * G, total),
            (27 * G, 43 * G),
            (26 * G, 27 * G),
            (19 * G, 26 * G),
        ],
    );
}

// Recorded from a faststart stbl fixture with a padded mdat and an enlarged
// first sync sample crossing the third logical block boundary.
#[test]
fn mp4_faststart_seek_coalesces_landing_sample() {
    for trailing in [false, true] {
        let total = if trailing { 5_002_460 } else { 5_000_000 };
        let b = ServerBehavior::new(synthetic_data(total));
        let (_server, mut src) = cache_source(&b, |cfg| {
            cfg.block_size = 1 << 20;
            cfg.open_probe_bytes = 65536;
        });
        let mut buf = vec![0; 400_000];
        assert_eq!(src.read_at(0, &mut buf[..65536]).unwrap(), 65536);
        let mut ranges = Vec::new();
        if trailing {
            assert_eq!(src.read_at(5_000_000, &mut buf[..2460]).unwrap(), 2460);
            ranges.push((76 * 65536, total as u64));
        }
        src.hint(TransportHint::WillRead {
            offset: 2508,
            len: 279,
            priority: HintPriority::Now,
        });
        src.hint(TransportHint::SeekTarget {
            offset: 3_000_000,
            len: 400_000,
        });
        src.hint(TransportHint::WillRead {
            offset: 3_000_000,
            len: 400_000,
            priority: HintPriority::Now,
        });
        let mut n = 0;
        while n < buf.len() {
            let got = src.read_at(3_000_000 + n as u64, &mut buf[n..]).unwrap();
            assert!(got > 0);
            n += got;
        }
        assert_eq!(buf, b.data[3_000_000..3_400_000]);
        ranges.push((183 * 16384, 52 * 65536));
        check_ranges(&b, &ranges);
    }
}

const OPEN_G: usize = 65536;

fn opening_source(b: &ServerBehavior, reuse: bool) -> (TestServer, HttpSource) {
    cache_source(b, |cfg| {
        cfg.block_size = 16 * OPEN_G as u32;
        cfg.open_probe_bytes = OPEN_G as u32;
        cfg.warm_open_connection = false;
        cfg.reuse_open_response = reuse;
    })
}

#[test]
fn bounded_open_patterns() {
    let g = OPEN_G as u64;
    for reuse in [false, true] {
        for count in [1, 6, 10] {
            let b = ServerBehavior::new(synthetic_data(32 * OPEN_G));
            let (_server, mut src) = opening_source(&b, reuse);
            let probe = if reuse { 10 * g } else { g };
            assert_eq!(src.stats().bytes_received, g);
            assert_eq!(
                b.seen_ranges.lock().unwrap()[0],
                Some(format!("bytes=0-{}", probe - 1))
            );
            // Let the server write the entire range to exercise maximum oversend.
            wait_for_cache(|| b.completed_range_bytes.load(Ordering::SeqCst) == probe as usize);
            let mut buf = vec![0; OPEN_G];
            for i in 0..count {
                if count == 10 && i == 1 {
                    buf.resize(9 * OPEN_G, 0);
                }
                let pos = i * OPEN_G;
                assert_eq!(src.read_at(pos as u64, &mut buf).unwrap(), OPEN_G);
                assert_eq!(buf[..OPEN_G], b.data[pos..pos + OPEN_G]);
            }
            let mut expected = vec![];
            if !reuse && count == 6 {
                expected.extend([(g, 2 * g), (2 * g, 6 * g)]);
            }
            if !reuse && count == 10 {
                expected.push((g, 10 * g));
            }
            if count != 10 {
                if count == 6 {
                    src.hint(TransportHint::WillRead {
                        offset: 31 * g,
                        len: g,
                        priority: HintPriority::Now,
                    });
                }
                assert_eq!(src.read_at(31 * g, &mut buf).unwrap(), OPEN_G);
                assert_eq!(buf, b.data[31 * OPEN_G..]);
                assert_eq!(src.read_at(0, &mut buf).unwrap(), OPEN_G);
                assert_eq!(buf, b.data[..OPEN_G]);
                expected.push((31 * g, 32 * g));
            }
            check_ranges(&b, &expected);
            let bytes = probe + expected.iter().map(|(a, z)| z - a).sum::<u64>();
            wait_for_cache(|| b.completed_range_bytes.load(Ordering::SeqCst) == bytes as usize);
        }
    }
}

#[test]
fn opening_seek_and_sequential() {
    let g = OPEN_G as u64;
    for seek in [false, true] {
        let b = ServerBehavior::new(synthetic_data(10 * OPEN_G));
        let (_server, mut src) = opening_source(&b, true);
        if seek {
            src.hint(TransportHint::SeekTarget { offset: g, len: 0 });
        }
        src.hint(TransportHint::Sequential);
        wait_for_cache(|| src.stats().bytes_received == 10 * g);
        assert_eq!(src.read_at(g, &mut [0; 1]).unwrap(), 1);
        let ranges = b.seen_ranges.lock().unwrap();
        assert_eq!(ranges.len(), if seek { 2 } else { 1 });
        if seek {
            assert_eq!(ranges[1], Some(format!("bytes={g}-")));
        }
    }
}

#[test]
fn opening_interrupt_and_cancel() {
    for cancel in [false, true] {
        let release = Arc::new(AtomicBool::new(false));
        let mut b = ServerBehavior::new(synthetic_data(12 * OPEN_G));
        b.release_body = Some(release.clone());
        b.mid_body_stall_after = Some(OPEN_G + 123);
        b.mid_body_stall_times.store(1, Ordering::SeqCst);
        let (_server, mut src) = opening_source(&b, true);
        let monitor = src.monitor();
        let interrupt = src.interrupter();
        let handle = src.cancel_handle();
        let worker = thread::spawn(move || {
            let result = src.read_at(OPEN_G as u64, &mut [0; 1]);
            (src, result)
        });
        wait_for_cache(|| monitor.stats().bytes_received == OPEN_G as u64 + 123);
        if cancel {
            handle.cancel();
        } else {
            interrupt.interrupt();
        }
        let (_src, result) = worker.join().unwrap();
        release.store(true, Ordering::SeqCst);
        assert!(matches!(
            (cancel, result),
            (true, Err(IoError::Aborted)) | (false, Err(IoError::Interrupted))
        ));
        check_ranges(&b, &[]);
    }
}

#[test]
fn opening_progressive_fallback() {
    let mut b = ServerBehavior::new(synthetic_data(12 * OPEN_G));
    b.range_supported = false;
    let (_server, mut src) = opening_source(&b, true);
    assert!(!src.seekable());
    let mut buf = [0; 123];
    let n = src.read_at(0, &mut buf).unwrap();
    assert!(n > 0);
    assert_eq!(buf[..n], b.data[..n]);
    check_ranges(&b, &[]);
}

#[test]
fn opening_hints_and_capped_handoff() {
    let g = OPEN_G as u64;
    let mut b = ServerBehavior::new(synthetic_data(12 * OPEN_G));
    b.range_cap = Some(4 * OPEN_G);
    let (_server, mut src) = opening_source(&b, true);
    src.hint(TransportHint::IndexAt { offset: g, len: g });
    let mut buf = vec![0; OPEN_G];
    assert_eq!(src.read_at(g, &mut buf).unwrap(), OPEN_G);
    assert_eq!(buf, b.data[OPEN_G..2 * OPEN_G]);
    src.hint(TransportHint::WillRead {
        offset: 2 * g,
        len: g,
        priority: HintPriority::Now,
    });
    assert_eq!(src.read_at(2 * g, &mut buf).unwrap(), OPEN_G);
    assert_eq!(buf, b.data[2 * OPEN_G..3 * OPEN_G]);
    src.hint(TransportHint::Sequential);
    wait_for_cache(|| src.stats().bytes_received == 12 * g);
    let ranges = b.seen_ranges.lock().unwrap();
    assert_eq!(
        ranges[1..],
        [
            Some(format!("bytes={}-", 4 * g)),
            Some(format!("bytes={}-", 8 * g))
        ]
    );
}

#[test]
fn opening_idle_close() {
    let b = ServerBehavior::new(synthetic_data(12 * OPEN_G));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 16 * OPEN_G as u32;
        cfg.open_probe_bytes = OPEN_G as u32;
        cfg.warm_open_connection = false;
        cfg.reuse_open_response = true;
        cfg.idle_close_ms = 1;
    });
    wait_for_cache(|| src.stats().idle_closes == 1);
    let g = OPEN_G as u64;
    assert_eq!(src.read_at(g, &mut [0; 1]).unwrap(), 1);
    check_ranges(&b, &[(g, 2 * g)]);
}

#[test]
fn opening_partial_granule_continuation() {
    for (reuse, warm) in [(false, false), (true, false), (true, true)] {
        for truncated in [false, true] {
            let mut b = ServerBehavior::new(synthetic_data(12 * OPEN_G));
            let cut = OPEN_G + 123;
            if truncated {
                b.short_body_bytes = Some(if reuse { cut } else { 123 });
                if reuse {
                    b.short_body_times.store(1, Ordering::SeqCst);
                }
            } else {
                b.range_cap = Some(cut);
            }
            // Arm the old path only after its standalone probe completes.
            let server = TestServer::scripted(b.clone());
            let mut cfg = HttpConfig::new(server.url());
            cfg.retry = fast_retry();
            cfg.reuse_open_response = reuse;
            cfg.warm_open_connection = warm;
            let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
            if !reuse && truncated {
                b.short_body_times.store(1, Ordering::SeqCst);
            }
            // With a standalone probe the cap applies to the next range,
            // so ask for two granules to force a continuation there too.
            let end = if reuse || truncated {
                2 * OPEN_G
            } else {
                3 * OPEN_G
            };
            let mut buf = vec![0; end - OPEN_G];
            let mut pos = 0;
            while pos < buf.len() {
                let n = src.read_at((OPEN_G + pos) as u64, &mut buf[pos..]).unwrap();
                assert!(n > 0);
                pos += n;
            }
            assert_eq!(buf, b.data[OPEN_G..end]);
            assert_eq!(src.stats().retries, u64::from(truncated));
            if warm {
                wait_for_cache(|| src.stats().warmup_bytes == 1);
            }
            let mut expected = vec![Some(format!(
                "bytes=0-{}",
                if reuse { 10 * OPEN_G - 1 } else { OPEN_G - 1 }
            ))];
            if warm {
                expected.push(Some("bytes=0-0".into()));
            }
            if !reuse {
                expected.push(Some(format!("bytes={OPEN_G}-{}", end - 1)));
            }
            let resume = if reuse || truncated {
                cut
            } else {
                OPEN_G + cut
            };
            expected.push(Some(format!("bytes={resume}-{}", end - 1)));
            let mut actual = b.seen_ranges.lock().unwrap().clone();
            actual.sort();
            expected.sort();
            assert_eq!(actual, expected);
        }
    }
}

// HTTP-D43: hold the spare until both requests have distinct connections.
// Once released, count actual reuse by the next demand on the shared agent.
#[test]
fn pooled_spare_open_patterns() {
    let g = OPEN_G as u64;
    let client = HttpClient::new(&HttpClientConfig::default()).unwrap();
    for (granules, seek, late) in [
        (10, false, false), // front index
        (6, false, false),  // TS tail hint
        (1, false, false),  // end index
        (1, true, false),   // MKV seek
        (2, true, false),   // fragmented MP4 seek
        (1, true, true),    // seek wins the race
    ] {
        let mut b = ServerBehavior::new(synthetic_data(32 * OPEN_G));
        let release = Arc::new(AtomicBool::new(false));
        b.warm_gate = Some(release.clone());
        b.keep_alive_idle = Some(Duration::from_secs(10));
        let server = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(server.url());
        cfg.reuse_open_response = true;
        cfg.prefetch_blocks = 0;
        let mut src = HttpSource::open_with_client(&client, cfg, Mode::Auto).unwrap();
        wait_for_cache(|| server.requests() == 2);
        assert_eq!(server.connections(), 2);
        if !late {
            release.store(true, Ordering::SeqCst);
            wait_for_cache(|| src.stats().warmup_bytes == 1);
        }
        let mut buf = vec![0; OPEN_G];
        for i in 0..granules {
            assert_eq!(src.read_at(i * g, &mut buf).unwrap(), OPEN_G);
            assert_eq!(buf, b.data[i as usize * OPEN_G..(i as usize + 1) * OPEN_G]);
        }
        if granules != 10 {
            if seek {
                src.hint(TransportHint::SeekTarget {
                    offset: 31 * g,
                    len: 0,
                });
            } else if granules == 6 {
                src.hint(TransportHint::WillRead {
                    offset: 31 * g,
                    len: g,
                    priority: HintPriority::Now,
                });
            }
            assert_eq!(src.read_at(31 * g, &mut buf).unwrap(), OPEN_G);
            assert_eq!(buf, b.data[31 * OPEN_G..]);
        }
        let connections = server.connections();
        release.store(true, Ordering::SeqCst);
        wait_for_cache(|| src.stats().warmup_bytes == 1);
        assert_eq!(connections, if late { 3 } else { 2 });
        let stats = src.stats();
        assert_eq!(stats.warmup_requests, 1);
        if granules == 10 {
            assert_eq!(stats.bytes_received, 10 * g + 1);
        }
        assert_eq!(stats.requests, server.requests());
        assert_eq!(
            stats.requests - stats.warmup_requests,
            if granules == 10 { 1 } else { 2 }
        );
        assert_eq!(
            b.seen_ranges
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.as_deref() == Some("bytes=0-0"))
                .count(),
            1
        );
    }
}

// HTTP-D41/D43: a front index fits in the default extended probe.
#[test]
fn default_front_index_uses_one_demand_request() {
    let b = ServerBehavior::new(synthetic_data(16 * OPEN_G));
    let server = TestServer::start(b.clone());
    let mut src = HttpSource::open(HttpConfig::new(server.url()), Mode::Auto).unwrap();
    let mut buf = vec![0; 10 * OPEN_G];
    let mut pos = 0;
    while pos < buf.len() {
        let n = src.read_at(pos as u64, &mut buf[pos..]).unwrap();
        assert!(n > 0);
        pos += n;
    }
    assert_eq!(buf, b.data[..pos]);
    wait_for_cache(|| src.stats().warmup_bytes == 1);
    let stats = src.stats();
    assert_eq!(stats.warmup_requests, 1);
    assert_eq!(stats.requests - stats.warmup_requests, 1);
    let mut ranges = b.seen_ranges.lock().unwrap().clone();
    ranges.sort();
    assert_eq!(
        ranges,
        [Some("bytes=0-0".into()), Some("bytes=0-655359".into())]
    );
}

#[test]
fn seek_forward_then_fill_skipped_prefix() {
    const G: u64 = 65536;
    let b = ServerBehavior::new(synthetic_data((64 * G) as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 16 * G as u32;
        cfg.open_probe_bytes = G as u32;
        cfg.prefetch_blocks = 0;
    });
    src.hint(TransportHint::SeekTarget {
        offset: 29 * G + 7,
        len: 0,
    });
    for i in [29, 44, 45, 47, 21, 28] {
        let off = i * G + 7;
        let mut buf = [0; 32];
        assert_eq!(src.read_at(off, &mut buf).unwrap(), 32);
        assert_eq!(buf, b.data[off as usize..off as usize + 32]);
    }
    check_ranges(&b, &[(29 * G, 45 * G), (45 * G, 48 * G), (21 * G, 29 * G)]);
}

#[test]
fn cold_index_crosses_block_and_joins_tail_demand() {
    const G: u64 = 65536;
    let end = 32 * G + 123;
    let b = ServerBehavior::new(synthetic_data(end as usize));
    let (_server, mut src) = cache_source(&b, |cfg| {
        cfg.block_size = 16 * G as u32;
        cfg.open_probe_bytes = G as u32;
    });
    src.hint(TransportHint::IndexAt {
        offset: end - G,
        len: G,
    });
    src.hint(TransportHint::WillRead {
        offset: end - G,
        len: G,
        priority: HintPriority::Now,
    });
    for off in [end - 16, end - G] {
        let mut buf = [0; 16];
        assert_eq!(src.read_at(off, &mut buf).unwrap(), 16);
        assert_eq!(buf, b.data[off as usize..off as usize + 16]);
    }
    check_ranges(&b, &[(31 * G, end)]);
}

const PAGE: usize = 16384;

fn announce_pages(src: &mut HttpSource) {
    for i in 1..=8 {
        src.hint(TransportHint::WillRead {
            offset: i * OPEN_G as u64,
            len: PAGE as u64,
            priority: HintPriority::Now,
        });
    }
}

#[test]
fn urgent_page_burst() {
    let b = ServerBehavior::new(synthetic_data(10 * OPEN_G));
    let (_server, mut src) = burst_source(&b);
    let release = Arc::new(AtomicBool::new(false));
    b.gates
        .lock()
        .unwrap()
        .extend((1..=8).map(|i| (i * OPEN_G, release.clone())));
    announce_pages(&mut src);
    let deadline = Instant::now() + Duration::from_secs(2);
    while b.gates.lock().unwrap().len() > 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    let active = 8 - b.gates.lock().unwrap().len();
    release.store(true, Ordering::SeqCst);
    for i in 1..=8 {
        let mut buf = [0; PAGE];
        let start = i * OPEN_G;
        assert_eq!(src.read_at(start as u64, &mut buf).unwrap(), PAGE);
        assert_eq!(buf, b.data[start..start + PAGE]);
    }
    assert_eq!(active, 6);
    assert_eq!(src.stats().bytes_received, (OPEN_G + 8 * PAGE) as u64);
    let mut ranges = b.seen_ranges.lock().unwrap()[1..].to_vec();
    ranges.sort();
    let mut expected: Vec<_> = (1..=8)
        .map(|i| Some(format!("bytes={}-{}", i * OPEN_G, i * OPEN_G + PAGE - 1)))
        .collect();
    expected.sort();
    assert_eq!(ranges, expected);
}

fn burst_source(b: &ServerBehavior) -> (TestServer, HttpSource) {
    cache_source(b, |cfg| {
        cfg.block_size = 1 << 20;
        cfg.open_probe_bytes = OPEN_G as u32;
        cfg.urgent_fetch_threads = 6;
    })
}

#[test]
fn urgent_burst_interrupt_cancel_and_drop() {
    for action in ["interrupt", "cancel", "drop", "seek"] {
        let mut b = ServerBehavior::new(synthetic_data(10 * OPEN_G));
        b.mid_body_stall_after = Some(123);
        b.mid_body_stall_dur = Duration::from_millis(250);
        let (server, mut src) = burst_source(&b);
        b.mid_body_stall_times.store(6, Ordering::SeqCst);
        announce_pages(&mut src);
        wait_for_cache(|| src.stats().bytes_received == (OPEN_G + 6 * 123) as u64);
        let mut buf = [0; PAGE];
        match action {
            "interrupt" => {
                let intr = src.interrupter();
                intr.interrupt();
                assert_eq!(
                    src.read_at(OPEN_G as u64, &mut buf),
                    Err(IoError::Interrupted)
                );
                intr.rearm();
                assert_eq!(src.read_at(OPEN_G as u64, &mut buf).unwrap(), PAGE);
                assert_eq!(buf, b.data[OPEN_G..OPEN_G + PAGE]);
            }
            "cancel" => {
                src.cancel_handle().cancel();
                assert_eq!(src.read_at(OPEN_G as u64, &mut buf), Err(IoError::Aborted));
            }
            "seek" => src.hint(TransportHint::SeekTarget { offset: 0, len: 0 }),
            _ => {}
        }
        drop(src);
        assert_eq!(server.requests(), 7);
    }
}

#[test]
fn urgent_burst_retry_and_progressive_fallback() {
    for ranged in [true, false] {
        let mut b = ServerBehavior::new(synthetic_data(10 * OPEN_G));
        b.range_supported = ranged;
        let (server, mut src) = burst_source(&b);
        b.fail_503_times.store(1, Ordering::SeqCst);
        announce_pages(&mut src);
        if ranged {
            wait_for_cache(|| src.stats().cached_bytes == (OPEN_G + 8 * PAGE) as u64);
            assert_eq!(server.requests(), 10);
            assert_eq!(src.stats().retries, 1);
        } else {
            assert!(!src.seekable());
            assert_eq!(src.read_at(0, &mut [0; 1]).unwrap(), 1);
            assert_eq!(server.requests(), 1);
        }
    }
}

#[test]
fn urgent_page_partial_overlap_and_eof() {
    let total = 3 * OPEN_G + 123;
    let b = ServerBehavior::new(synthetic_data(total));
    let (server, mut src) = burst_source(&b);
    let start = OPEN_G + PAGE;
    let release = Arc::new(AtomicBool::new(false));
    b.gates.lock().unwrap().push((start, release.clone()));
    src.hint(TransportHint::WillRead {
        offset: start as u64,
        len: PAGE as u64,
        priority: HintPriority::Now,
    });
    wait_for_cache(|| b.gates.lock().unwrap().is_empty());
    let mut buf = vec![0; OPEN_G];
    let mut pos = src.read_at(OPEN_G as u64, &mut buf).unwrap();
    assert_eq!(pos, PAGE);
    release.store(true, Ordering::SeqCst);
    while pos < buf.len() {
        let n = src.read_at((OPEN_G + pos) as u64, &mut buf[pos..]).unwrap();
        assert!(n > 0);
        pos += n;
    }
    assert_eq!(buf, b.data[OPEN_G..2 * OPEN_G]);
    src.hint(TransportHint::SeekTarget {
        offset: (total - 100) as u64,
        len: 1000,
    });
    assert_eq!(src.read_at((total - 100) as u64, &mut buf).unwrap(), 100);
    assert_eq!(src.read_at(total as u64, &mut buf).unwrap(), 0);
    assert_eq!(server.requests(), 5);
    check_ranges(
        &b,
        &[(5, 6), (4, 5), (6, 8), (12, 13)]
            .map(|(a, z)| ((a * PAGE) as u64, (z * PAGE).min(total) as u64)),
    );
}

#[path = "transport_tests/open_tail.rs"]
mod open_tail;

mod side_reads {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const PAGE: usize = 16 * 1024;
    const PROBE: u64 = 64 * 1024;

    fn start(b: &ServerBehavior) -> (TestServer, HttpSource) {
        let server = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(server.url());
        cfg.warm_open_connection = false;
        cfg.reuse_open_response = false;
        cfg.retry = fast_retry();
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        src.hint(TransportHint::Sequential);
        (server, src)
    }

    #[test]
    fn behind_then_back_keeps_stream() {
        let b = ServerBehavior::new(synthetic_data(4 * MIB as usize));
        let (_server, mut src) = start(&b);
        let mut pos = PROBE;
        for _ in 0..2 {
            pos += MIB;
            assert_eq!(src.read_at(pos, &mut [0]).unwrap(), 1);
            pos += 1;
        }
        let mut page = [0; PAGE];
        assert_eq!(src.read_at(MIB, &mut page).unwrap(), PAGE);
        assert_eq!(page, b.data[MIB as usize..][..PAGE]);
        assert_eq!(src.read_at(pos, &mut page).unwrap(), PAGE);
        assert_eq!(page, b.data[pos as usize..][..PAGE]);
        assert_eq!(src.stats().reconnects, 0);
        assert_eq!(
            &b.seen_ranges.lock().unwrap()[1..],
            &[
                Some(format!("bytes={PROBE}-")),
                Some(format!("bytes={MIB}-{}", MIB + PAGE as u64 - 1))
            ]
        );
    }

    fn pause_at(b: &ServerBehavior, offset: u64) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        b.gates
            .lock()
            .unwrap()
            .push((offset as usize, flag.clone()));
        flag
    }

    fn read_region(src: &mut HttpSource, mut offset: u64, len: u64) {
        let end = offset + len;
        let mut buf = [0; PROBE as usize];
        while offset < end {
            let size = buf.len().min((end - offset) as usize);
            let n = src.read_at(offset, &mut buf[..size]).unwrap();
            assert!(n > 0);
            offset += n as u64;
        }
    }

    #[test]
    fn ahead_inside_window_keeps_skipped_bytes_and_filters_hints() {
        let b = ServerBehavior::new(synthetic_data(5 * MIB as usize));
        let (server, mut src) = start(&b);
        wait_for_cache(|| src.stats().bytes_received == 5 * MIB);
        for (offset, len) in [(PROBE, 4 * MIB), (2 * MIB, PROBE), (PROBE + MIB, PROBE)] {
            src.hint(TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Soon,
            });
        }
        read_region(&mut src, 2 * MIB, PAGE as u64);
        read_region(&mut src, PROBE, 2 * MIB);
        assert_eq!(server.requests(), 3);
        assert_eq!(src.stats().bytes_received, 5 * MIB + PAGE as u64);
    }

    #[test]
    fn hint_and_side_read_finish_while_stream_body_is_blocked() {
        let b = ServerBehavior::new(vec![0; 6 * MIB as usize]);
        let release = pause_at(&b, PROBE);
        let (server, mut src) = start(&b);
        wait_for_cache(|| src.stats().bytes_received > PROBE);
        for (offset, len) in [(PROBE, 4 * MIB), (2 * MIB, 4 * MIB), (PROBE + MIB, PROBE)] {
            src.hint(TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Soon,
            });
        }
        src.hint(TransportHint::WillRead {
            offset: 3 * MIB,
            len: PAGE as u64,
            priority: HintPriority::Now,
        });
        wait_for_cache(|| src.stats().cached_bytes == PROBE + PAGE as u64);
        let hits = src.stats().cache_hits;
        read_region(&mut src, 3 * MIB, PAGE as u64);
        assert_eq!(src.stats().cache_hits, hits + 1);
        read_region(&mut src, 4 * MIB, PAGE as u64);
        release.store(true, Ordering::SeqCst);
        read_region(&mut src, PROBE, PROBE);
        assert_eq!(server.requests(), 4);
    }

    #[test]
    fn alternating_twenty_mib_downloads_disjoint_ranges_once() {
        let b = ServerBehavior::new(vec![0; 22 * MIB as usize]);
        let server = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(server.url());
        cfg.warm_open_connection = false;
        cfg.reuse_open_response = false;
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        read_region(&mut src, 12 * MIB - PROBE, PROBE);
        src.hint(TransportHint::Sequential);
        for step in 0..160 {
            read_region(&mut src, 12 * MIB + step * PROBE, PROBE);
            read_region(&mut src, MIB + step * PROBE, PROBE);
        }
        assert_eq!(src.stats().bytes_received, 20 * MIB + 2 * PROBE);
        let ranges = b.seen_ranges.lock().unwrap();
        assert_eq!(ranges.len(), 163);
        assert_eq!(ranges[2], Some(format!("bytes={}-", 12 * MIB)));
        for (i, range) in ranges[3..].iter().enumerate() {
            let offset = MIB + i as u64 * PROBE;
            assert_eq!(
                *range,
                Some(format!("bytes={offset}-{}", offset + PROBE - 1))
            );
        }
    }

    #[test]
    fn auto_sequential_starts_and_moves_without_hints() {
        let b = ServerBehavior::new(vec![0; 20 * MIB as usize]);
        let server = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(server.url());
        assert!(!cfg.auto_sequential);
        cfg.auto_sequential = true;
        cfg.block_size = PROBE as u32;
        cfg.reuse_open_response = false;
        cfg.prefetch_blocks = 0;
        cfg.stream_buffer = PROBE as u32;
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        let started = |at: u64| {
            b.seen_ranges
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .any(|r| r == &format!("bytes={at}-{}", at + PROBE - 1))
        };
        read_region(&mut src, 6 * MIB - 4 * PROBE, 2 * PROBE);
        assert!(!started(6 * MIB));
        read_region(&mut src, 6 * MIB - 2 * PROBE, 2 * PROBE);
        wait_for_cache(|| src.stats().buffered_bytes == PROBE);
        assert!(started(6 * MIB));
        wait_for_cache(|| src.stats().warmup_bytes == 1);
        read_region(&mut src, 12 * MIB, PROBE);
        assert!(started(12 * MIB));
        wait_for_cache(|| src.stats().warmup_bytes == 2);
        read_region(&mut src, 6 * MIB, 1);
        assert_eq!(src.stats().reconnects, 0);
        read_region(&mut src, 13 * MIB, 2 * MIB);
        assert!(started(13 * MIB));
        wait_for_cache(|| src.stats().warmup_bytes == 3);
        assert_eq!(src.stats().warmup_requests, 3);
        read_region(&mut src, 15 * MIB, PROBE);
    }

    #[test]
    fn sustained_move_restarts_only_after_four_mib_each_time() {
        let b = ServerBehavior::new(vec![0; 18 * MIB as usize]);
        let server = TestServer::start(b.clone());
        let mut cfg = HttpConfig::new(server.url());
        cfg.reuse_open_response = false;
        let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
        src.hint(TransportHint::Sequential);
        wait_for_cache(|| src.stats().warmup_bytes == 1);
        read_region(&mut src, PROBE, 1);
        for (i, start) in [6 * MIB, 12 * MIB].into_iter().enumerate() {
            read_region(&mut src, start, 4 * MIB);
            let streams = || {
                b.seen_ranges
                    .lock()
                    .unwrap()
                    .iter()
                    .flatten()
                    .filter(|r| r.ends_with('-'))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            assert_eq!(streams().len(), i + 1);
            let next = start + 4 * MIB;
            read_region(&mut src, next, PROBE);
            read_region(&mut src, next + PROBE, PROBE);
            assert_eq!(streams()[i + 1], format!("bytes={}-", next + PROBE));
        }
        assert_eq!(src.stats().warmup_requests, 1);
    }

    #[test]
    fn scattered_side_reads_return_to_blocks() {
        let b = ServerBehavior::new(vec![0; 10 * MIB as usize]);
        let (server, mut src) = start(&b);
        read_region(&mut src, PROBE, 1);
        for i in 0..65 {
            read_region(&mut src, (3 + i % 2) * MIB, PROBE);
        }
        read_region(&mut src, PROBE + 1, 1);
        assert_eq!(server.requests(), 5);
        assert_eq!(
            b.seen_ranges.lock().unwrap()[4],
            Some(format!("bytes={PROBE}-{}", MIB - 1))
        );
    }

    #[test]
    fn interrupt_and_cancel_wake_stalled_side_read() {
        for cancel in [false, true] {
            let b = ServerBehavior::new(vec![0; 4 * MIB as usize]);
            let release = pause_at(&b, 2 * MIB);
            let (_server, mut src) = start(&b);
            read_region(&mut src, PROBE, 1);
            let intr = src.interrupter();
            let handle = src.cancel_handle();
            thread::scope(|s| {
                let read = s.spawn(|| src.read_at(2 * MIB, &mut [0]));
                wait_for_cache(|| b.gates.lock().unwrap().is_empty());
                let now = Instant::now();
                if cancel {
                    handle.cancel();
                } else {
                    intr.interrupt();
                }
                let result = read.join().unwrap();
                release.store(true, Ordering::SeqCst);
                assert!(now.elapsed() < Duration::from_millis(300));
                assert_eq!(
                    result,
                    Err(if cancel {
                        IoError::Aborted
                    } else {
                        IoError::Interrupted
                    })
                );
            });
            intr.rearm();
            assert_eq!(src.aborted(), cancel);
            if !cancel {
                read_region(&mut src, PROBE + 1, 1);
                wait_for_requests(&b, 4);
            }
        }
    }

    #[test]
    fn seek_target_after_side_read_respects_stream_window() {
        let b = ServerBehavior::new(vec![0; 6 * MIB as usize]);
        let (server, mut src) = start(&b);
        read_region(&mut src, PROBE, 1);
        read_region(&mut src, 3 * MIB, 1);
        src.hint(TransportHint::SeekTarget {
            offset: 3 * MIB,
            len: 1,
        });
        read_region(&mut src, PROBE + 1, 1);
        assert_eq!(server.requests(), 3);
        src.hint(TransportHint::SeekTarget { offset: 0, len: 1 });
        read_region(&mut src, PROBE + 2, 1);
        assert_eq!(server.requests(), 4);
    }

    #[test]
    fn stream_drop_during_side_read_resumes_at_received_offset() {
        let mut b = ServerBehavior::new(synthetic_data(4 * MIB as usize));
        b.drop_after_bytes = Some(2 * PROBE as usize);
        b.drop_times.store(2, Ordering::SeqCst);
        let stream = pause_at(&b, PROBE);
        let side = pause_at(&b, 2 * MIB);
        let (_server, mut src) = start(&b);
        read_region(&mut src, PROBE, 1);
        thread::scope(|s| {
            let read = s.spawn(|| src.read_at(2 * MIB, &mut [0]));
            wait_for_cache(|| b.gates.lock().unwrap().is_empty());
            stream.store(true, Ordering::SeqCst);
            wait_for_requests(&b, 4);
            side.store(true, Ordering::SeqCst);
            assert_eq!(read.join().unwrap().unwrap(), 1);
        });
        read_region(&mut src, PROBE + 1, 3 * PROBE);
        assert_eq!(src.stats().reconnects, 1);
        assert_eq!(
            b.seen_ranges.lock().unwrap()[3],
            Some(format!("bytes={}-", 3 * PROBE))
        );
    }

    #[test]
    fn behind_hint_is_a_cache_hit() {
        let b = ServerBehavior::new(vec![0; 3 * MIB as usize]);
        let (server, mut src) = start(&b);
        read_region(&mut src, PROBE + MIB, 1);
        src.hint(TransportHint::WillRead {
            offset: MIB,
            len: PAGE as u64,
            priority: HintPriority::Now,
        });
        wait_for_cache(|| src.stats().cached_bytes == PROBE + PAGE as u64);
        read_region(&mut src, MIB, PAGE as u64);
        assert_eq!(src.stats().cache_hits, 1);
        assert_eq!(server.requests(), 3);
    }

    #[test]
    fn changed_side_response_discards_old_stream() {
        let mut b = ServerBehavior::new(vec![0; 3 * MIB as usize]);
        b.etag = Some("\"first\"".into());
        b.etag_v2 = Some("\"second\"".into());
        b.etag_change_after = Some(2);
        let (server, mut src) = start(&b);
        read_region(&mut src, PROBE, 1);
        for offset in [2 * MIB, PROBE + 1] {
            assert!(src.read_at(offset, &mut [0]).is_err());
            assert_eq!(
                src.monitor().last_error(),
                Some(HttpErrorKind::SourceChanged)
            );
            assert_eq!(src.stats().cached_bytes, 0);
        }
        assert_eq!(server.requests(), 4);
    }
}

#[test]
fn sequential_spare_is_ready_for_seek() {
    let mut b = ServerBehavior::new(vec![0; 4 * 1024 * 1024]);
    b.keep_alive_idle = Some(Duration::from_secs(10));
    let server = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(server.url());
    cfg.reuse_open_response = false;
    cfg.stream_buffer = 32 * 1024;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    src.hint(TransportHint::Sequential);
    assert_eq!(src.read_at(65536, &mut [0]).unwrap(), 1);
    wait_for_cache(|| src.stats().warmup_bytes == 1);
    assert_eq!(server.connections(), 2);
    assert_eq!(
        &b.seen_ranges.lock().unwrap()[1..],
        &[Some("bytes=65536-".into()), Some("bytes=0-0".into())]
    );
    let offset = 2 * 1024 * 1024;
    src.hint(TransportHint::SeekTarget { offset, len: 1 });
    assert_eq!(src.read_at(offset, &mut [0]).unwrap(), 1);
    assert_eq!(server.connections(), 2);
    assert_eq!(src.stats().warmup_requests, 1);
}

#[test]
fn small_soon_fills_only_missing_granules() {
    const M: u64 = 1 << 20;
    let b = ServerBehavior::new(synthetic_data(3 * M as usize));
    let (_server, mut src) = burst_source(&b);
    let start = M + 8 * PAGE as u64;
    let end = start + 9 * PAGE as u64;
    src.hint(TransportHint::WillRead {
        offset: start + 1,
        len: 128 * 1024,
        priority: HintPriority::Soon,
    });
    wait_for_cache(|| src.stats().bytes_received >= OPEN_G as u64 + end - start);
    check_ranges(&b, &[(start, end)]);
    src.hint(TransportHint::WillRead {
        offset: M,
        len: 256 * 1024 + 1,
        priority: HintPriority::Soon,
    });
    wait_for_cache(|| src.stats().bytes_received >= OPEN_G as u64 + M);
    check_ranges(&b, &[(start, end), (M, start), (end, 2 * M)]);
    assert_eq!(src.stats().bytes_received, OPEN_G as u64 + M);
}

#[test]
fn initial_404_does_not_retry() {
    let mut b = ServerBehavior::new(vec![0; 4096]);
    b.fixed_status = Some(404);
    b.fixed_status_after = 0;
    let server = TestServer::start(b);
    let mut cfg = HttpConfig::new(server.url());
    cfg.reuse_open_response = false;
    cfg.retry = fast_retry();
    assert!(HttpSource::open(cfg, Mode::Auto).is_err());
    assert_eq!(server.requests(), 1);
}

#[path = "transport_tests/redirects.rs"]
mod redirects;

#[path = "transport_tests/completion.rs"]
mod completion;

#[test]
fn resize_stream_preserves_unread_data() {
    let data = synthetic_data(400000);
    let mut b = ServerBehavior::new(data.clone());
    b.range_supported = false;
    b.fail_503_times.store(1, Ordering::Release);
    b.retry_after_secs = 0;
    let srv = TestServer::start(b);
    let mut cfg = HttpConfig::new(srv.url());
    cfg.stream_buffer = 130000;
    cfg.retry.max_attempts = 1;
    cfg.open_retry = Some(fast_retry());
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while src.stats().bytes_received < 130000 {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let before = src.stats().download_time;
    src.set_stream_buffer(513);
    assert_eq!(src.stats().download_time, before);
    let mut pos = 0;
    let mut out = [0; 9001];
    while pos < data.len() {
        let n = src.read_at(pos as u64, &mut out).unwrap();
        assert!(n > 0);
        assert_eq!(&out[..n], &data[pos..pos + n]);
        pos += n;
        if pos > 150000 {
            src.set_stream_buffer(u32::MAX);
        }
    }
}
#[path = "transport_tests/direct.rs"]
mod direct;
#[path = "transport_tests/own.rs"]
mod own;
#[path = "transport_tests/parking.rs"]
mod parking;
#[path = "transport_tests/parts.rs"]
mod parts;
#[path = "transport_tests/shared.rs"]
mod shared;

#[path = "transport_tests/bounded.rs"]
mod bounded;
#[path = "transport_tests/tail.rs"]
mod tail;
