// SPDX-License-Identifier: MPL-2.0
//! A server that allows one request at a time and refuses the others at once.
use super::*;
use std::sync::atomic::Ordering::SeqCst;

/// How long each answer takes.
const TAKES: Duration = Duration::from_millis(100);
#[derive(Default)]
pub(super) struct History {
    running: AtomicBool,
    refused: Mutex<Vec<Instant>>,
    /// The end of the file overtakes the start, and what was taken back still counts for the
    /// request right behind it.
    overtaken: AtomicBool,
    end: AtomicBool,
}
impl History {
    /// Whether another answer may start.
    fn admit(&self) -> bool {
        let free = !self.running.swap(true, SeqCst);
        if !free {
            self.refused.lock().unwrap().push(Instant::now());
        }
        free
    }
}

pub(super) fn classic(mut r: BufReader<Peer>, log: &Log) -> std::io::Result<()> {
    loop {
        let mut bounds = (0, SIZE);
        loop {
            let mut line = String::new();
            if r.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_lowercase().strip_prefix("range:") {
                bounds = range(v)
            }
        }
        let (a, b) = bounds;
        if !log.single.admit() {
            write!(r.get_mut(), "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n")?;
            r.get_mut().write_all(b"\r\n")?;
            r.get_mut().flush()?;
            continue;
        }
        let answer = (|| {
            write!(
                r.get_mut(),
                "HTTP/1.1 206 OK\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{}/{SIZE}\r\nETag: \"one\"\r\n\r\n",
                b - a,
                b - 1
            )?;
            r.get_mut().write_all(&bytes(a, b - 1))?;
            r.get_mut().flush()?;
            // The next one can start as soon as this connection is closed.
            r.get_ref().sock.set_read_timeout(Some(TAKES))?;
            let open = r.get_ref().sock.peek(&mut [0]);
            r.get_ref().sock.set_read_timeout(None)?;
            log.single.running.store(false, SeqCst);
            if matches!(open, Ok(0)) {
                return Ok(());
            }
            r.get_mut().write_all(&bytes(b - 1, b))?;
            r.get_mut().flush()
        })();
        log.single.running.store(false, SeqCst);
        answer?;
    }
}

pub(super) fn serve(
    mut conn: server::Connection<wire::Wire, Bytes>,
    log: Arc<Log>,
    cx: &mut Context,
) {
    let mut answer: Option<(Instant, ::h2::SendStream<Bytes>, u64)> = None;
    while !log.stop.load(Relaxed) {
        if let Some((_, mut stream, last)) = answer.take_if(|a| a.0.elapsed() >= TAKES) {
            log.single.running.store(false, SeqCst);
            let _ = stream.send_data(bytes(last, last + 1).into(), true);
        }
        let (req, mut response) = match conn.poll_accept(cx) {
            Poll::Ready(Some(Ok(pair))) => pair,
            Poll::Pending => {
                thread::park_timeout(Duration::from_millis(5));
                continue;
            }
            _ => break,
        };
        let (a, b) = range(req.headers()["range"].to_str().unwrap());
        let overtaken = log.single.overtaken.load(SeqCst);
        if a > 0 {
            log.single.end.store(true, SeqCst);
        }
        while overtaken && !log.single.end.load(SeqCst) && !log.stop.load(Relaxed) {
            thread::sleep(Duration::from_millis(1));
        }
        // A request that was taken back before this one makes room for it.
        let back = answer
            .take_if(|(_, stream, _)| stream.poll_reset(cx).is_ready())
            .is_some();
        if back && !overtaken {
            log.single.running.store(false, SeqCst);
        }
        let free = log.single.admit();
        if back && overtaken {
            log.single.running.store(false, SeqCst);
        }
        if !free {
            let head = http::Response::builder().status(503);
            let _ = response.send_response(head.body(()).unwrap(), true);
            continue;
        }
        let head = http::Response::builder()
            .status(206)
            .header("content-range", format!("bytes {a}-{}/{SIZE}", b - 1))
            .header("etag", "\"one\"")
            .body(())
            .unwrap();
        let Ok(mut stream) = response.send_response(head, false) else {
            log.single.running.store(false, SeqCst);
            continue;
        };
        let _ = stream.send_data(bytes(a, b - 1).into(), false);
        answer = Some((Instant::now(), stream, b - 1));
    }
    if answer.is_some() {
        log.single.running.store(false, SeqCst);
    }
}

/// Opens the file, reads both ends and skips four times. Returns how long that took and when the
/// server refused something.
fn resume(http2: bool, overtaken: bool) -> (Duration, Vec<Duration>) {
    let s = Server::new(Mode::Single(http2));
    s.log.single.overtaken.store(overtaken, SeqCst);
    let mut cfg = HttpConfig::new(format!("https://{}/file", s.addr));
    (cfg.http2, cfg.own_connections, cfg.warm_open_connection) = (true, true, true);
    cfg.stream_buffer = 1 << 20;
    cfg.retry.backoff_base_ms = 1000;
    cfg.retry.backoff_cap_ms = 1000;
    let r = SharedReader::new(&s.client, cfg);
    let start = Instant::now();
    assert_eq!(r.open(), Ok(SIZE));
    for at in [0, SIZE - 1000, 8 << 20, 24 << 20, 16 << 20, 4 << 20] {
        let mut b = [0; 1000];
        let n = r.read_at(at, &mut b).unwrap();
        assert_eq!(b[..n], bytes(at, at + n as u64));
    }
    let took = start.elapsed();
    r.close();
    let refused = s.log.single.refused.lock().unwrap();
    let refused = refused.iter().map(|t| t.duration_since(start)).collect();
    (took, refused)
}
/// A refused request goes out again as soon as an answer of ours has ended.
fn waits_for_its_own_answer(http2: bool) {
    quick(Duration::from_millis(1500), || {
        let (took, refused) = resume(http2, false);
        assert!(!refused.is_empty());
        (took, refused)
    });
}
/// The request for the end of the file is the one in the way, and it was taken back.
#[test]
fn opens_soon_after_the_end_came_first() {
    quick(Duration::from_millis(1200), || {
        let s = Server::new(Mode::Single(true));
        s.log.single.overtaken.store(true, SeqCst);
        let mut cfg = HttpConfig::new(format!("https://{}/file", s.addr));
        (cfg.http2, cfg.own_connections, cfg.warm_open_connection) = (true, true, true);
        cfg.retry.backoff_base_ms = 2000;
        let r = SharedReader::new(&s.client, cfg);
        let start = Instant::now();
        assert_eq!(r.open(), Ok(SIZE));
        let took = start.elapsed();
        r.close();
        let refused = s.log.single.refused.lock().unwrap().len();
        assert!(refused > 0);
        (took, refused)
    });
}
/// A skip takes back the answer under way, but the server still counts that one.
#[test]
fn skips_soon_after_taking_back_an_answer() {
    quick(Duration::from_millis(2500), || {
        let (took, refused) = resume(true, true);
        assert!(refused.len() > 1);
        (took, refused)
    });
}
#[test]
fn waits_for_its_own_answer_h2() {
    waits_for_its_own_answer(true);
}
#[test]
fn waits_for_its_own_answer_h1() {
    waits_for_its_own_answer(false);
}
