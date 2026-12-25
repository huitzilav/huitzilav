// SPDX-License-Identifier: MPL-2.0
//! Pages that join a connection which was opened with a question.
use super::*;
use crate::{HttpClientConfig, SharedReader};
use huitzil_core::{HintPriority::Now, TransportHint::WillRead};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};

const SIZE: u64 = 8 << 20;
const PAGE: (u64, u64) = (3 << 20, (3 << 20) + 16384);

/// How the server ends the connection on which a page has joined the question.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ending {
    Announced,
    Sudden,
    Never,
}
struct Server {
    ending: Ending,
    joined: AtomicBool,
    /// The page has arrived over some connection.
    paged: AtomicBool,
    /// Each request, and the connection it came on.
    seen: Mutex<Vec<(usize, u64, u64)>>,
}
impl Server {
    fn request(&self, id: usize, r: &mut BufReader<TcpStream>) -> Option<(u64, u64)> {
        let (mut line, mut range) = (String::new(), None);
        while line != "\r\n" {
            line.clear();
            if r.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if let Some(v) = line.strip_prefix("Range: bytes=") {
                let (a, b) = v.trim().split_once('-')?;
                range = Some(match a.parse::<u64>() {
                    Ok(a) => (a, b.parse::<u64>().ok()? + 1),
                    Err(_) => (SIZE - b.parse::<u64>().ok()?, SIZE),
                });
            }
        }
        let (a, b) = range?;
        self.seen.lock().unwrap().push((id, a, b));
        Some((a, b))
    }
    fn serve(&self, id: usize, tcp: TcpStream) -> Option<()> {
        let mut out = tcp.try_clone().ok()?;
        let mut r = BufReader::new(tcp);
        while let Some((a, b)) = self.request(id, &mut r) {
            let question = b - a == 1;
            if question {
                // The page is asked for before the question has an answer.
                let page = self.request(id, &mut r)?;
                self.joined.store(page == PAGE, Ordering::Relaxed);
                if self.ending == Ending::Announced {
                    write!(out, "HTTP/1.1 206 OK\r\nConnection: close\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/{SIZE}\r\n\r\n").ok()?;
                } else {
                    out.write_all(header(a, b, SIZE).as_bytes()).ok()?;
                }
                out.write_all(&[7]).ok()?;
                if self.ending != Ending::Never {
                    return Some(());
                }
                self.answer(&mut out, page)?;
                continue;
            }
            self.answer(&mut out, (a, b))?;
        }
        Some(())
    }
    /// The film takes its time until the page is there.
    fn answer(&self, out: &mut TcpStream, (a, b): (u64, u64)) -> Option<()> {
        let film = (a, b) != PAGE;
        let start = Instant::now();
        if b == SIZE {
            // Nothing can queue behind the end of the file.
            while !self.paged.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        out.write_all(header(a, b, SIZE).as_bytes()).ok()?;
        let first = if film { CELL.min(b - a) } else { b - a };
        out.write_all(&vec![7; first as usize]).ok()?;
        while film
            && !self.paged.load(Ordering::Relaxed)
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.paged.fetch_or(!film, Ordering::Relaxed);
        out.write_all(&vec![7; (b - a - first) as usize]).ok()
    }
}

#[test]
fn a_page_that_joined_survives_the_end_of_its_connection() {
    for ending in [Ending::Never, Ending::Announced, Ending::Sudden] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut cfg = HttpConfig::new(format!("http://{}/", listener.local_addr().unwrap()));
        cfg.own_connections = true;
        cfg.warm_open_connection = true;
        let server = Arc::new(Server {
            ending,
            joined: Default::default(),
            paged: Default::default(),
            seen: Default::default(),
        });
        let log = server.clone();
        std::thread::spawn(move || {
            for (id, tcp) in listener.incoming().flatten().enumerate() {
                let server = server.clone();
                std::thread::spawn(move || server.serve(id, tcp));
            }
        });
        let client = HttpClient::new(&HttpClientConfig::default()).unwrap();
        let r = SharedReader::new(&client, cfg);
        assert_eq!(r.open(), Ok(SIZE));
        // By then the question is out as well.
        std::thread::sleep(Duration::from_millis(100));
        r.hint(WillRead {
            offset: PAGE.0,
            len: PAGE.1 - PAGE.0,
            priority: Now,
        });
        let mut out = [0; 16384];
        let mut n = 0;
        while n < out.len() {
            n += r.read_at(PAGE.0 + n as u64, &mut out[n..]).unwrap();
        }
        assert_eq!(out, [7; 16384]);
        let seen = log.seen.lock().unwrap().clone();
        assert!(log.joined.load(Ordering::Relaxed), "{ending:?}: {seen:?}");
        let mut pages: Vec<_> = seen.iter().filter(|s| (s.1, s.2) == PAGE).collect();
        let asked = pages.len();
        pages.dedup();
        assert_eq!(pages.len(), asked, "never twice on one: {seen:?}");
        assert_eq!(
            asked,
            if ending == Ending::Never { 1 } else { 2 },
            "{seen:?}"
        );
        assert_eq!(r.stats().retries, 0, "{ending:?}");
        r.close();
    }
}

/// The server closed a kept connection before its question arrived. While another one is dialed, a
/// page must not join it.
#[test]
#[cfg(feature = "tls")]
fn a_page_does_not_join_a_connection_that_is_dialed_again() {
    let (listener, p, _first) = opened_then(10 * CELL, "https");
    let _film = listener.accept().unwrap();
    let mut kept = Arc::into_inner(dial(&listener)).unwrap();
    drop(listener.accept().unwrap());
    kept.reused = true;
    let mut spare = Asked::spare();
    spare.early = true;
    {
        let mut s = p.lock();
        s.queue(1, Asked::end(4 * CELL));
        s.lines[1].online = false;
        s.queue(2, spare);
        s.lines[2].online = false;
    }
    let worker = p.clone();
    let t = std::thread::spawn(move || worker.receive(2, Some(input(Arc::new(kept))), None));
    // The handshake with this one gets no answer.
    let next = listener.accept().unwrap();
    p.hint(WillRead {
        offset: PAGE.0,
        len: 100,
        priority: Now,
    });
    let dispatcher = p.clone();
    let d = std::thread::spawn(move || dispatcher.dispatch());
    let start = Instant::now();
    let asked = |s: &State| s.lines[0].asked.iter().any(|a| a.index.is_some());
    while !p.state.try_lock().is_ok_and(|s| asked(&s)) {
        assert!(start.elapsed() < Duration::from_secs(3), "nobody can go on");
        std::thread::sleep(Duration::from_millis(1));
    }
    p.close();
    drop((listener, next));
    t.join().unwrap();
    d.join().unwrap();
}
