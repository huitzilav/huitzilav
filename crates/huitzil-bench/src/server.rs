// SPDX-License-Identifier: MPL-2.0
//! Test HTTP/1.1 server on 127.0.0.1 that serves one file, counts requests and
//! body bytes, adds a fixed latency per request and caps the bandwidth.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::http::{parse_range, read_head};

/// How the server answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Honours `Range` with 206 and `Content-Range`; keep-alive; HEAD supported.
    Ranged,
    /// Ignores `Range`; sends the whole file as one 200 response with no length,
    /// ended by closing the connection (like a live remux).
    Forward,
}

impl Mode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ranged => "ranged",
            Self::Forward => "forward",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "ranged" => Ok(Self::Ranged),
            "forward" => Ok(Self::Forward),
            _ => Err(format!("unknown mode {s} (ranged|forward)")),
        }
    }
}

/// Network simulation settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetConfig {
    pub mode: Mode,
    /// Latency added before each response starts.
    pub rtt: Duration,
    /// If true, also delay each newly accepted TCP connection by `rtt` before reading
    /// the first request (modelling the TCP handshake round trip).
    pub connect_rtt: bool,
    pub trace_requests: bool,
    /// Bandwidth cap in bits per second (shared by all connections), or none.
    pub rate_bps: Option<u64>,
}

/// Counters of one server run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub requests: u64,
    pub bytes: u64,
    pub connections: u64,
}

#[derive(Default)]
struct Shared {
    trace_start: Option<Instant>,
    requests: AtomicU64,
    bytes: AtomicU64,
    connections: AtomicU64,
    stop: AtomicBool,
}

/// Catch-up allowance of the paced link.
const BURST: Duration = Duration::from_millis(20);

/// Serialised link: each chunk waits for its slot on a shared timeline.
struct Pacer {
    rate_bps: u64,
    next_free: Mutex<Option<Instant>>,
}

impl Pacer {
    fn wait(&self, n: usize) {
        let dur = Duration::from_secs_f64(n as f64 * 8.0 / self.rate_bps as f64);
        let start = {
            let mut guard = self.next_free.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            // A link that fell behind (sleep overshoot) may catch up by up to
            // BURST; after a longer idle gap it starts fresh.
            let start = guard.map_or(now, |t| t.max(now.checked_sub(BURST).unwrap_or(now)));
            *guard = Some(start + dur);
            start
        };
        let end = start + dur;
        let now = Instant::now();
        if end > now {
            thread::sleep(end - now);
        }
    }
}

/// A running server. Dropping it stops accepting connections.
pub struct Server {
    addr: SocketAddr,
    url_path: String,
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

#[derive(Clone)]
enum ServeTarget {
    File { path: PathBuf, size: u64 },
    Dir { root: PathBuf },
}

#[cfg(test)]
fn is_m3u8(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("m3u8"))
}

impl Server {
    /// Starts serving `path` on 127.0.0.1 with an ephemeral port.
    ///
    /// When `path` ends in `.m3u8`, the server serves `path`'s parent directory
    /// and [`Self::url`] points to `/<filename>`. Otherwise it serves the single
    /// file at `/media`.
    #[cfg(test)]
    pub fn start(path: &Path, cfg: NetConfig) -> io::Result<Self> {
        Self::serve(path, cfg, is_m3u8(path))
    }
    pub fn serve(path: &Path, cfg: NetConfig, hls: bool) -> io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        let (target, url_path) = if hls {
            let canon = std::fs::canonicalize(path)?;
            let root = canon
                .parent()
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "playlist has no parent dir")
                })?
                .to_path_buf();
            let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid playlist file name")
            })?;
            (ServeTarget::Dir { root }, format!("/{name}"))
        } else {
            (
                ServeTarget::File {
                    path: path.to_path_buf(),
                    size: meta.len(),
                },
                "/media".to_string(),
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            trace_start: cfg.trace_requests.then(Instant::now),
            ..Shared::default()
        });
        let pacer = cfg.rate_bps.map(|rate_bps| {
            Arc::new(Pacer {
                rate_bps,
                next_free: Mutex::new(None),
            })
        });
        let sh = Arc::clone(&shared);
        let accept = thread::Builder::new()
            .name("huitzil-bench-accept".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if sh.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    sh.connections.fetch_add(1, Ordering::SeqCst);
                    let (sh, target, pacer) = (Arc::clone(&sh), target.clone(), pacer.clone());
                    let _ = thread::Builder::new()
                        .name("huitzil-bench-conn".into())
                        .spawn(move || {
                            let _ = serve_conn(stream, &target, cfg, &sh, pacer.as_deref());
                        });
                }
            })?;
        Ok(Self {
            addr,
            url_path,
            shared,
            accept: Some(accept),
        })
    }

    /// URL of the served file (or playlist in directory mode).
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}{}", self.addr, self.url_path)
    }

    /// Request path of the served file (e.g. `/media` or `/index.m3u8`).
    #[must_use]
    pub fn url_path(&self) -> &str {
        &self.url_path
    }

    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Current counters.
    #[must_use]
    pub fn counts(&self) -> Counts {
        Counts {
            requests: self.shared.requests.load(Ordering::SeqCst),
            bytes: self.shared.bytes.load(Ordering::SeqCst),
            connections: self.shared.connections.load(Ordering::SeqCst),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }
}

fn resolve_dir_file(root: &Path, raw_target: &str) -> Option<PathBuf> {
    let path_part = raw_target.split('?').next().unwrap_or("");
    let rel = path_part.strip_prefix('/')?;
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') || rel.contains('\\') {
        return None;
    }
    let rel_path = Path::new(rel);
    let mut has_component = false;
    for comp in rel_path.components() {
        match comp {
            std::path::Component::Normal(_) => has_component = true,
            _ => return None,
        }
    }
    if !has_component {
        return None;
    }
    let candidate = root.join(rel_path);
    let canon = std::fs::canonicalize(&candidate).ok()?;
    if !canon.starts_with(root) || !canon.is_file() {
        return None;
    }
    Some(canon)
}

fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("m3u8") => "application/vnd.apple.mpegurl",
        Some("ts") => "video/mp2t",
        _ => "video/mp4",
    }
}

fn serve_conn(
    stream: TcpStream,
    target: &ServeTarget,
    cfg: NetConfig,
    sh: &Shared,
    pacer: Option<&Pacer>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    if cfg.connect_rtt && !cfg.rtt.is_zero() {
        thread::sleep(cfg.rtt);
    }
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    let mut single_file = match target {
        ServeTarget::File { path, .. } => Some(File::open(path)?),
        ServeTarget::Dir { .. } => None,
    };
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Some(head) = read_head(&mut reader)? else {
            return Ok(());
        };
        let mut parts = head.first_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let req_target = parts.next().unwrap_or("").to_string();
        sh.requests.fetch_add(1, Ordering::SeqCst);
        if !cfg.rtt.is_zero() {
            thread::sleep(cfg.rtt);
        }
        let is_head = method == "HEAD";
        if method != "GET" && !is_head {
            out.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            return Ok(());
        }
        let mut dir_file: Option<File>;
        let (file, size, ctype): (&mut File, u64, &str) = match target {
            ServeTarget::File { size, .. } => (
                single_file.as_mut().expect("single file opened"),
                *size,
                "video/mp4",
            ),
            ServeTarget::Dir { root } => {
                let Some(resolved) = resolve_dir_file(root, &req_target) else {
                    out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
                    continue;
                };
                let Ok(f) = File::open(&resolved) else {
                    out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
                    continue;
                };
                let Ok(meta) = f.metadata() else {
                    out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
                    continue;
                };
                let ct = content_type_for(&resolved);
                dir_file = Some(f);
                (dir_file.as_mut().expect("dir file opened"), meta.len(), ct)
            }
        };
        let trace = |start: u64, end: u64| {
            if let Some(t) = sh.trace_start {
                eprintln!(
                    "{}ms {start}..{end} {}",
                    t.elapsed().as_millis(),
                    end - start
                );
            }
        };
        match cfg.mode {
            Mode::Forward => {
                trace(0, size);
                out.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )?;
                if !is_head {
                    send_body(&mut out, file, 0, size, sh, pacer)?;
                }
                let _ = out.shutdown(Shutdown::Both);
                return Ok(());
            }
            Mode::Ranged => {
                let range = head.header("range").and_then(parse_range);
                let (status, start, end) = match range.map(|r| r.resolve(size)) {
                    None => ("200 OK", 0, size),
                    Some(Some((a, b))) => ("206 Partial Content", a, b),
                    Some(None) => {
                        out.write_all(
                            format!(
                                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n"
                            )
                            .as_bytes(),
                        )?;
                        continue;
                    }
                };
                trace(start, end);
                let mut resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n",
                    end - start
                );
                if range.is_some() {
                    resp.push_str(&format!(
                        "Content-Range: bytes {start}-{}/{size}\r\n",
                        end.saturating_sub(1)
                    ));
                }
                resp.push_str("\r\n");
                out.write_all(resp.as_bytes())?;
                if !is_head {
                    send_body(&mut out, file, start, end, sh, pacer)?;
                }
            }
        }
    }
}

fn send_body(
    out: &mut TcpStream,
    file: &mut File,
    start: u64,
    end: u64,
    sh: &Shared,
    pacer: Option<&Pacer>,
) -> io::Result<()> {
    // Small chunks when paced so the counters track what the client got.
    let chunk = if pacer.is_some() {
        16 * 1024
    } else {
        64 * 1024
    };
    let mut buf = vec![0u8; chunk];
    file.seek(SeekFrom::Start(start))?;
    let mut left = end - start;
    while left > 0 {
        if sh.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let want = usize::try_from(left.min(chunk as u64)).unwrap_or(chunk);
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        if let Some(p) = pacer {
            p.wait(n);
        }
        out.write_all(&buf[..n])?;
        sh.bytes.fetch_add(n as u64, Ordering::SeqCst);
        left -= n as u64;
    }
    out.flush()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::http::Head;

    pub(crate) fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../huitzil-container/tests/fixtures/tiny_h264_aac.mp4")
    }

    fn cfg(mode: Mode) -> NetConfig {
        NetConfig {
            mode,
            rtt: Duration::ZERO,
            connect_rtt: false,
            trace_requests: false,
            rate_bps: None,
        }
    }

    /// Sends one request on `s` and returns the head and body (by Content-Length,
    /// or to EOF if there is none).
    fn request(s: &mut BufReader<TcpStream>, req: &str) -> (Head, Vec<u8>) {
        s.get_mut().write_all(req.as_bytes()).unwrap();
        let head = read_head(s).unwrap().unwrap();
        let mut body = Vec::new();
        if req.starts_with("HEAD") {
            return (head, body);
        }
        match head.header("content-length") {
            Some(n) => {
                body.resize(n.parse().unwrap(), 0);
                s.read_exact(&mut body).unwrap();
            }
            None => {
                s.read_to_end(&mut body).unwrap();
            }
        }
        (head, body)
    }

    #[test]
    fn ranged_serves_ranges_and_counts() {
        let data = std::fs::read(fixture()).unwrap();
        let srv = Server::start(&fixture(), cfg(Mode::Ranged)).unwrap();
        let mut s = BufReader::new(TcpStream::connect(srv.addr()).unwrap());
        let (h, body) = request(
            &mut s,
            "GET /media HTTP/1.1\r\nHost: x\r\nRange: bytes=10-109\r\n\r\n",
        );
        assert!(h.first_line.contains("206"));
        assert_eq!(
            h.header("content-range"),
            Some(format!("bytes 10-109/{}", data.len()).as_str())
        );
        assert_eq!(body, &data[10..110]);
        // Same connection (keep-alive): open-ended range.
        let tail = data.len() - 5;
        let (h, body) = request(
            &mut s,
            &format!("GET /media HTTP/1.1\r\nRange: bytes={tail}-\r\n\r\n"),
        );
        assert!(h.first_line.contains("206"));
        assert_eq!(body, &data[tail..]);
        let (h, body) = request(&mut s, "HEAD /media HTTP/1.1\r\n\r\n");
        assert!(h.first_line.contains("200"));
        assert_eq!(
            h.header("content-length"),
            Some(data.len().to_string().as_str())
        );
        assert!(body.is_empty());
        let (h, _) = request(
            &mut s,
            &format!(
                "GET /media HTTP/1.1\r\nRange: bytes={}-\r\n\r\n",
                data.len()
            ),
        );
        assert!(h.first_line.contains("416"));
        assert_eq!(
            srv.counts(),
            Counts {
                requests: 4,
                bytes: 105,
                connections: 1,
            }
        );
    }

    #[test]
    fn forward_ignores_range_and_sends_whole_file() {
        let data = std::fs::read(fixture()).unwrap();
        let srv = Server::start(&fixture(), cfg(Mode::Forward)).unwrap();
        let mut s = BufReader::new(TcpStream::connect(srv.addr()).unwrap());
        let (h, body) = request(
            &mut s,
            "GET /media HTTP/1.1\r\nRange: bytes=100-200\r\n\r\n",
        );
        assert!(h.first_line.contains("200"));
        assert!(h.header("content-length").is_none());
        assert!(h.header("accept-ranges").is_none());
        assert_eq!(body, data);
        assert_eq!(
            srv.counts(),
            Counts {
                requests: 1,
                bytes: data.len() as u64,
                connections: 1,
            }
        );
    }

    #[test]
    fn latency_and_rate_are_applied() {
        let srv = Server::start(
            &fixture(),
            NetConfig {
                mode: Mode::Ranged,
                rtt: Duration::from_millis(80),
                connect_rtt: false,
                trace_requests: false,
                rate_bps: Some(8_000_000), // 1 MB/s
            },
        )
        .unwrap();
        let mut s = BufReader::new(TcpStream::connect(srv.addr()).unwrap());
        let t = Instant::now();
        let (h, _) = request(&mut s, "HEAD /media HTTP/1.1\r\n\r\n");
        assert!(h.first_line.contains("200"));
        assert!(t.elapsed() >= Duration::from_millis(80));
        // 100 kB at 1 MB/s takes >= ~100 ms on top of the latency.
        let t = Instant::now();
        let (_, body) = request(
            &mut s,
            "GET /media HTTP/1.1\r\nRange: bytes=0-99999\r\n\r\n",
        );
        assert_eq!(
            body.len(),
            100_000.min(std::fs::metadata(fixture()).unwrap().len() as usize)
        );
        let min =
            Duration::from_millis(80) + Duration::from_secs_f64(body.len() as f64 / 1e6) * 9 / 10;
        assert!(t.elapsed() >= min, "{:?} < {min:?}", t.elapsed());
    }

    #[test]
    fn directory_mode_serves_playlist_and_segments_and_rejects_traversal() {
        let dir =
            std::env::temp_dir().join(format!("huitzil-bench-dir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let playlist = dir.join("index.m3u8");
        let seg = dir.join("seg0.ts");
        let sub_seg = dir.join("sub/seg1.ts");
        let outside = dir
            .parent()
            .unwrap()
            .join(format!("huitzil-bench-outside-{}.txt", std::process::id()));
        std::fs::write(&playlist, b"#EXTM3U\n").unwrap();
        std::fs::write(&seg, b"0123456789").unwrap();
        std::fs::write(&sub_seg, b"abcdef").unwrap();
        std::fs::write(&outside, b"secret").unwrap();

        let srv = Server::start(&playlist, cfg(Mode::Ranged)).unwrap();
        assert_eq!(srv.url_path(), "/index.m3u8");
        assert!(srv.url().ends_with("/index.m3u8"));

        let mut s = BufReader::new(TcpStream::connect(srv.addr()).unwrap());
        let (h, body) = request(&mut s, "GET /index.m3u8 HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(h.first_line.contains("200"));
        assert_eq!(body, b"#EXTM3U\n");

        // Ranged request on a segment file.
        let (h, body) = request(
            &mut s,
            "GET /seg0.ts HTTP/1.1\r\nHost: x\r\nRange: bytes=2-5\r\n\r\n",
        );
        assert!(h.first_line.contains("206"));
        assert_eq!(body, b"2345");

        // Nested relative path works.
        let (h, body) = request(&mut s, "GET /sub/seg1.ts HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(h.first_line.contains("200"));
        assert_eq!(body, b"abcdef");

        // Traversal, absolute paths, and missing files return 404.
        let outside_name = outside.file_name().unwrap().to_str().unwrap();
        for bad in [
            format!("/../{outside_name}"),
            "/sub/../../etc/passwd".to_string(),
            "//etc/passwd".to_string(),
            "/missing.ts".to_string(),
            "/".to_string(),
        ] {
            let (h, body) = request(&mut s, &format!("GET {bad} HTTP/1.1\r\nHost: x\r\n\r\n"));
            assert!(h.first_line.contains("404"), "{bad}: {}", h.first_line);
            assert!(body.is_empty());
        }

        // Counters cover all requests and all body bytes across files.
        assert_eq!(
            srv.counts(),
            Counts {
                requests: 8,
                bytes: 8 + 4 + 6,
                connections: 1,
            }
        );

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
    }
}
