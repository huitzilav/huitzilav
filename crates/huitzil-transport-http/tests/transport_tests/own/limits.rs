// SPDX-License-Identifier: MPL-2.0
use super::*;

#[derive(Clone, Copy)]
pub(crate) enum Limit {
    Close,
    Silent,
    Status(u16),
}

impl Limit {
    pub(crate) fn reject(self, stream: &mut TcpStream) -> std::io::Result<()> {
        match self {
            Self::Close => Ok(()),
            Self::Silent => std::io::copy(stream, &mut std::io::sink()).map(|_| ()),
            Self::Status(code) => write!(
                stream,
                "HTTP/1.1 {code} Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        }
    }
}

const TURN: Duration = Duration::from_millis(16);

/// Sends so many bytes in every turn.
pub(crate) fn paced(stream: &mut TcpStream, body: &[u8], bytes: usize) -> std::io::Result<()> {
    let mut due = Instant::now();
    for piece in body.chunks(bytes) {
        stream.write_all(piece)?;
        due += TURN;
        thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    Ok(())
}
/// The first connection is slow, the others are ten times as fast.
pub(crate) fn uneven(stream: &mut TcpStream, body: &[u8], number: u64) -> std::io::Result<()> {
    paced(stream, body, if number == 0 { 6 << 10 } else { 60 << 10 })
}

/// Plays the whole file. Returns how long that took.
fn play(b: &ServerBehavior, patience: u32) -> Duration {
    let srv = TestServer::start(b.clone());
    let mut cfg = HttpConfig::new(srv.url());
    cfg.own_connections = true;
    cfg.retry = fast_retry();
    cfg.warm_open_connection = false;
    cfg.stream_buffer = 8 << 20;
    let client = HttpClient::new(&HttpClientConfig {
        read_timeout_ms: patience,
        ..Default::default()
    })
    .unwrap();
    let reader = SharedReader::new(&client, cfg);
    let start = Instant::now();
    reader.open().unwrap();
    let mut pos = 0;
    let mut out = [0; 32 << 10];
    while pos < b.data.len() {
        let n = reader.read_at(pos as u64, &mut out).unwrap();
        assert!(n > 0);
        assert_eq!(&out[..n], &b.data[pos..pos + n]);
        pos += n;
    }
    assert_eq!(reader.read_at(pos as u64, &mut out), Ok(0));
    start.elapsed()
}

fn limited(limit: Limit) {
    // Virtual Macs take 30 ms and more for a turn.
    let start = Instant::now();
    (0..20).for_each(|_| thread::sleep(TURN));
    let turn = start.elapsed() / 20;
    // One that says nothing must not hold up the others until its time is over.
    let short = turn.as_millis() as u32 * 10;
    let patience = match limit {
        Limit::Silent => &[short, 20_000][..],
        _ => &[short],
    };
    for &patience in patience {
        // A server that takes time for each request gets them on all connections in turn.
        for think in [0, 30] {
            let mut b = server();
            b.behavior.limit = Some(limit);
            b.rtt = Duration::from_millis(think);
            let took = play(&b, patience);
            // Two work. The third one is tried again as soon as it is known to have failed.
            let tries = if patience > short { 3 } else { 4 };
            assert!(b.behavior.attempts.load(Ordering::Relaxed) >= tries);
            // One connection takes 320 turns.
            assert!(took < turn * 375, "{patience} {think} {took:?} {turn:?}");
        }
    }
}

#[test]
fn others_take_over_from_a_slow_connection() {
    let mut b = server();
    b.behavior.uneven = true;
    let took = play(&b, 20_000);
    // The slow one alone takes 14 seconds.
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[test]
fn excess_connections_closed() {
    limited(Limit::Close);
}

#[test]
fn excess_connections_silent() {
    limited(Limit::Silent);
}

#[test]
fn excess_connections_unavailable() {
    limited(Limit::Status(503));
}

#[test]
fn excess_connections_forbidden() {
    limited(Limit::Status(403));
}
