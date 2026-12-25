// SPDX-License-Identifier: MPL-2.0
use super::*;

/// Where the missing part of the answer that stopped begins, whether or not its start got through.
fn missing(asked: &[(u64, u64)]) -> std::ops::RangeInclusive<u64> {
    asked[0].0..=asked[0].0 + 16384
}

impl Mode {
    /// The first answer after opening stops part way.
    pub(super) fn stops(self) -> bool {
        matches!(self, Self::Outage | Self::Slow | Self::Never)
    }
}

impl Log {
    /// Stops part way through the first answer after opening. Then either all connections up to
    /// that moment are dead, or this part of the file comes late or never on every connection.
    pub(super) fn prefix(&self, id: usize, a: u64, b: u64) -> u64 {
        self.ranges_seen.lock().unwrap().push((a, b));
        if !self.mode.stops() || a == 0 || a >= SIZE / 2 {
            return b;
        }
        let mut asked = self.asked.lock().unwrap();
        if asked.is_empty() {
            // A single byte only measures the line.
            if b - a == 1 {
                return b;
            }
            asked.push((a, b));
            self.stalled.store(self.accepted.load(Relaxed), Relaxed);
            return a + 16384.min((b - a) / 2);
        }
        asked.push((a, b));
        let late = if self.mode == Mode::Outage {
            id <= self.stalled.load(Relaxed)
        } else {
            missing(&asked).contains(&a)
        };
        if late { a } else { b }
    }
}

fn server(h2: bool, mode: Mode) -> Server {
    let (mut cfg, der) = certificate();
    if !h2 {
        cfg.alpn_protocols.remove(0);
    }
    let timeout = if mode == Mode::Never { 300 } else { 5000 };
    Server::configured(
        mode,
        cfg,
        HttpClientConfig {
            tls_roots: TlsRoots::Custom(vec![der]),
            read_timeout_ms: timeout,
            stall_timeout_ms: timeout,
            ..Default::default()
        },
    )
}

/// Opens the file. A connection is silent after eight times the time that answers took, and a new
/// one gets its time as well. On a busy machine that is long, and opening shows how long.
fn open(server: &Server) -> (Arc<SharedReader>, Duration) {
    let start = Instant::now();
    let r = server.open();
    (r, 20 * start.elapsed())
}

fn play(h2: bool, mode: Mode) {
    let server = server(h2, mode);
    let (r, busy) = open(&server);
    // Let the opening and suffix drain before the next read.
    thread::sleep(Duration::from_millis(250));
    let start = Instant::now();
    check(&r, 0, 672 << 10);
    let took = start.elapsed();
    assert_eq!(server.log.classic.load(Relaxed) == 0, h2);
    let asked = server.log.asked.lock().unwrap();
    let again = asked[1..].iter().filter(|a| missing(&asked).contains(&a.0));
    // The slow server takes three seconds for every request. With several connections in use the
    // reader gives up on it after 0.3, 0.6, 1.2 and 2.4 s before it waits for long enough.
    let (requests, seconds) = if mode == Mode::Slow { (15, 8) } else { (5, 3) };
    assert!((1..=requests).contains(&again.count()), "{asked:?}");
    assert!(
        took < Duration::from_secs(seconds) + busy,
        "{took:?}, {busy:?}"
    );
}

/// A router forgets every connection during a long pause. Then comes a skip.
fn skip(h2: bool) {
    let server = server(h2, Mode::Normal);
    let (r, busy) = open(&server);
    check(&r, 0, 300_000);
    thread::sleep(Duration::from_millis(250));
    let log = &server.log;
    log.forgotten.store(log.accepted.load(Relaxed), Relaxed);
    let start = Instant::now();
    check(&r, 16 << 20, 512 << 10);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(3) + busy, "{took:?}, {busy:?}");
    assert_eq!(log.classic.load(Relaxed) == 0, h2);
}

#[test]
fn forgotten_before_skip_http1() {
    skip(false);
}
#[test]
fn forgotten_before_skip_http2() {
    skip(true);
}
#[test]
fn forgotten_http1() {
    play(false, Mode::Outage);
}
#[test]
fn forgotten_http2() {
    play(true, Mode::Outage);
}
#[test]
fn slow_http1() {
    play(false, Mode::Slow);
}
#[test]
fn slow_http2() {
    play(true, Mode::Slow);
}

/// Everything arrives but one part. New connections bring other parts, so each of them looks fine.
fn never(h2: bool) {
    let server = server(h2, Mode::Never);
    let (r, busy) = open(&server);
    let (reader, (tx, rx)) = (r.clone(), mpsc::channel());
    let film = thread::spawn(move || {
        let (mut at, mut out) = (0, vec![0; 65536]);
        let end = loop {
            match reader.read_at(at, &mut out) {
                Ok(n) => at += n as u64,
                Err(e) => break e,
            }
        };
        tx.send(end).unwrap();
    });
    let end = rx.recv_timeout(Duration::from_secs(10) + busy);
    r.close();
    film.join().unwrap();
    assert_eq!(end, Ok(HttpErrorKind::RetryExhausted { last_status: None }));
}

#[test]
fn never_http1() {
    never(false);
}
#[test]
fn never_http2() {
    never(true);
}
