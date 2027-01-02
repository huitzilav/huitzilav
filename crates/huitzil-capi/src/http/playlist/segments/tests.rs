// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_transport_http::{HttpClient, HttpConfig};
use std::{
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpListener},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{Receiver, Sender, channel},
    },
};

/// Answers every request with its own path and notes it.
fn server() -> (String, Arc<Mutex<Vec<String>>>) {
    let (listener, address) = listen();
    let seen = Arc::<Mutex<Vec<String>>>::default();
    let notes = seen.clone();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let (mut socket, notes) = (socket.unwrap(), notes.clone());
            std::thread::spawn(move || {
                let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                while let Some(Ok(request)) = lines.next() {
                    while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                    let path = request.split(' ').nth(1).unwrap()[1..].to_owned();
                    let length = path.len();
                    notes.lock().unwrap().push(path.clone());
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{path}"
                    )
                    .unwrap();
                }
            });
        }
    });
    (address, seen)
}

fn fetcher(address: &str) -> Fetcher {
    let client = HttpClient::new(&Default::default()).unwrap();
    let session = Session {
        reader: Arc::new(SharedReader::new(&client, HttpConfig::new(address))),
        parts: Default::default(),
        interrupt: Interrupter::new(),
        flag: Default::default(),
        stats: Default::default(),
        failure: Default::default(),
        request_error: Default::default(),
        trusted: Cell::new(true),
        opening: Default::default(),
    };
    let list = "#EXTM3U\n#EXTINF:1,\nx";
    let Ok(Playlist::Media(playlist)) = huitzil_hls::parse(list.as_bytes(), address) else {
        panic!("a media list");
    };
    let loaded = LoadedPlaylist {
        playlist,
        imports: None,
    };
    let Ok(cache) = Snapshot::new(loaded, &session, Instant::now(), false) else {
        panic!("a list without encryption");
    };
    film(session, &cache)
}
fn film(session: Session, cache: &Cache) -> Fetcher {
    let snapshot = cache.lock().unwrap();
    Fetcher::new(Rc::new(session), &snapshot, cache.clone())
}
/// Another film from the same download.
fn beside(other: &Fetcher) -> Fetcher {
    let session = Session {
        trusted: Cell::new(other.cache.lock().unwrap().trusted),
        ..other.session.as_ref().clone()
    };
    film(session, &other.cache)
}

/// Gives each request the next answer: a list, or the address of another server.
fn answer(listener: TcpListener, answers: Vec<String>) {
    std::thread::spawn(move || {
        for answer in answers {
            let mut socket = listener.accept().unwrap().0;
            let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let (head, body) = match answer.starts_with("http") {
                true => (format!("302 Moved\r\nLocation: {answer}"), ""),
                false => ("200 OK".into(), &answer[..]),
            };
            let n = body.len();
            write!(
                socket,
                "HTTP/1.1 {head}\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
}
fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    (listener, address)
}
/// A server that sends its first request on to another one, whose list `named` makes of the address
/// of the first one.
fn moved(named: impl Fn(&str) -> String, later: &[&str]) -> String {
    let ((first, origin), (other, place)) = (listen(), listen());
    answer(other, vec![named(&origin)]);
    let later = later.iter().map(|l| (*l).to_owned());
    answer(first, [place].into_iter().chain(later).collect());
    origin
}
const SLID: &str = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:1,\nx\n";

/// CAPI-D43. Another host may name its own files, but it must not choose what gets the login.
#[test]
fn a_foreign_list_cannot_choose_what_gets_the_login() {
    let segment = "#EXTINF:1,\nx\n";
    let key = |at: &str| format!("#EXT-X-KEY:METHOD=AES-128,URI=\"{at}k\"\n");
    let map = |at: &str| format!("#EXT-X-MAP:URI=\"{at}m\"\n");
    let none = "#EXT-X-KEY:METHOD=NONE\n";
    type Named<'a> = &'a dyn Fn(&str) -> String;
    let cases: [(Named, bool); 7] = [
        (&|_| segment.into(), true),
        (&|_| key("") + &map("") + segment, true),
        (&|_| key("http://other.test/") + segment, true),
        (&|at| segment.replace("x", &format!("{at}x")), false),
        (&|at| map(at) + segment, false),
        (&|at| key(at) + segment, false),
        // Only the setup segment has a key.
        (&|at| key(at) + &map("") + none + segment, false),
    ];
    for (n, (named, trusted)) in cases.into_iter().enumerate() {
        let origin = moved(|at| format!("#EXTM3U\n{}", named(at)), &[SLID]);
        let mut f = fetcher(&origin);
        assert!(f.reload().unwrap().is_some());
        assert_eq!(f.session.trusted.get(), trusted, "{n}");
        // The origin itself cannot bring it back: old addresses may still be listed.
        assert!(f.reload().unwrap().is_some());
        assert_eq!(f.session.trusted.get(), trusted, "{n}");
    }
}

/// What one film has seen doesn't take the login from another one.
#[test]
fn each_film_trusts_the_lists_that_it_uses() {
    for first in [false, true] {
        let named = |at: &str| format!("#EXTM3U\n#EXTINF:1,\n{at}x\n");
        let origin = moved(named, &[SLID; 8]);
        let mut a = fetcher(&origin);
        let mut b = beside(&a);
        assert!(a.reload().unwrap().is_some());
        assert!(!a.session.trusted.get());
        // Either film may be the one that finds out that the list slides.
        if first {
            a.reload().unwrap();
            b.reload().unwrap();
        } else {
            b.reload().unwrap();
            a.reload().unwrap();
        }
        // The second one of these asks for the list that both share.
        a.reload().unwrap();
        a.reload().unwrap();
        b.reload().unwrap();
        assert!(a.live && b.live);
        assert!(!a.session.trusted.get());
        assert!(b.session.trusted.get(), "{first}");
        assert!(a.cache.lock().unwrap().trusted, "{first}");
    }
}

/// HLS-D48: a key is asked for while the segment and its setup segment are on their way.
#[test]
fn a_key_request_leaves_the_announced_segment() {
    let (address, seen) = server();
    let mut f = fetcher(&address);
    let uri = |name: &str| format!("{address}{name}");
    let (key, setup) = (uri("key"), uri("setup"));
    let init = |uri| SegmentRequest {
        uri,
        byte_range: None,
        kind: RequestKind::Init,
    };
    let names = [uri("a"), uri("b"), uri("c"), uri("d")];
    let media = |n: usize| SegmentRequest {
        uri: &names[n],
        byte_range: None,
        kind: RequestKind::Media { sequence: n as u64 },
    };
    let read = |mut stream: Stream| {
        let mut buf = [0; 16];
        let n = stream.read_at(0, &mut buf).unwrap();
        String::from_utf8(buf[..n].to_vec()).unwrap()
    };
    let arrived = |name: &str| {
        while !seen.lock().unwrap().iter().any(|n| n == name) {
            std::thread::yield_now();
        }
    };
    f.upcoming_run(Some(&init(&setup)), &media(0));
    arrived("a");
    arrived("setup");
    assert_eq!(read(f.open(&init(&key)).unwrap()), "key");
    assert_eq!(
        read(f.open_init(&init(&setup), &media(0)).unwrap()),
        "setup"
    );
    assert_eq!(read(f.open(&media(0)).unwrap()), "a");
    // Asking again for the segment before it keeps it too, another place in the film does not.
    f.upcoming(&media(1));
    arrived("b");
    assert_eq!(read(f.open(&media(0)).unwrap()), "a");
    assert_eq!(read(f.open(&media(1)).unwrap()), "b");
    f.upcoming(&media(2));
    assert_eq!(read(f.open(&media(3)).unwrap()), "d");
    assert!(f.ahead.is_none());
    let mut seen = seen.lock().unwrap().clone();
    seen.retain(|name| name != "c"); // may have been cancelled before it went out
    seen.sort();
    assert_eq!(seen, ["a", "a", "b", "d", "key", "setup"]);
}

const SIZE: usize = 300_000;

/// Sends one more thirtieth of `a` each time it is let go, and says when it is asked for something else.
fn halting() -> (Sender<()>, Receiver<String>, String) {
    let (listener, address) = listen();
    let (let_go, rest) = channel();
    let (asked, others) = channel();
    let rest = Arc::new(Mutex::new(rest));
    let missing = Arc::new(AtomicBool::new(true));
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let (mut socket, rest, asked) = (socket.unwrap(), rest.clone(), asked.clone());
            let missing = missing.clone();
            std::thread::spawn(move || {
                let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                let name = first.split([' ', '/']).nth(2).unwrap();
                if name == "late" && missing.swap(false, Relaxed) {
                    let none = "HTTP/1.1 404 No\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
                    return socket.write_all(none.as_bytes()).unwrap();
                }
                let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length";
                write!(socket, "{head}: {SIZE}\r\n\r\n").unwrap();
                let _ = socket.write_all(&[1; SIZE / 30]);
                if name != "a" {
                    let _ = asked.send(name.to_owned());
                }
                for _ in 1..30 {
                    if name == "a" {
                        let _ = rest.lock().unwrap().recv();
                    }
                    let _ = socket.write_all(&[1; SIZE / 30]);
                }
            });
        }
    });
    (let_go, others, address)
}
fn media(uri: &str, sequence: u64) -> SegmentRequest<'_> {
    SegmentRequest {
        uri,
        byte_range: None,
        kind: RequestKind::Media { sequence },
    }
}
const SOON: Duration = Duration::from_millis(250);

/// HLS-D53: the film needs the segment being read first, and both would share the line.
#[test]
fn the_next_segment_waits_for_the_one_being_read() {
    let (let_go, others, address) = halting();
    let mut f = fetcher(&address);
    let [a, b] = ["a", "b"].map(|name| format!("{address}{name}"));
    let mut stream = f.open(&media(&a, 0)).unwrap();
    f.upcoming_after(&media(&b, 1), Duration::from_secs(6));
    assert!(others.recv_timeout(SOON).is_err());
    (1..30).for_each(|_| let_go.send(()).unwrap());
    let mut buf = vec![0; SIZE];
    let mut at = 0;
    while at < SIZE {
        at += stream.read_at(at as u64, &mut buf[at..]).unwrap();
    }
    assert_eq!(others.recv_timeout(SOON).unwrap(), "b");
    assert_eq!(f.open(&media(&b, 1)).unwrap().size(), Some(SIZE as u64));
    assert!(others.try_recv().is_err());
}

/// HLS-D53: after a skip to the next segment nobody reads the one before it any more.
#[test]
fn a_skip_to_the_next_segment_does_not_wait() {
    for way in 0..4 {
        let (_let_go, others, address) = halting();
        let mut f = fetcher(&address);
        let [a, b, init] = ["a", "b", "init"].map(|name| format!("{address}{name}"));
        let init = SegmentRequest {
            kind: RequestKind::Init,
            ..media(&init, 0)
        };
        let stream = f.open(&media(&a, 0)).unwrap();
        f.upcoming_after(&media(&b, 1), Duration::from_secs(6));
        drop(stream);
        let start = Instant::now();
        match way {
            0 => {}
            1 => drop(f.open_init(&init, &media(&b, 1)).unwrap()),
            2 => f.upcoming_run(Some(&init), &media(&b, 1)),
            _ => f.upcoming(&media(&b, 1)),
        }
        if way > 0 {
            while others.recv_timeout(SOON).unwrap() != "b" {}
        }
        drop(f.open(&media(&b, 1)).unwrap());
        // It would wait for at least 500 ms.
        assert!(start.elapsed() < Duration::from_millis(450), "{way}");
        if way == 0 {
            assert_eq!(others.recv_timeout(SOON).unwrap(), "b");
        }
        assert!(others.try_iter().all(|name| name != "b"), "{way}");
    }
}

/// HLS-D53: a skip back may ask for the same segment again. The next one then waits for that answer.
#[test]
fn the_next_segment_waits_for_the_one_that_is_read_again() {
    let (_let_go, others, address) = halting();
    let mut f = fetcher(&address);
    let [a, b] = ["a", "b"].map(|name| format!("{address}{name}"));
    let first = f.open(&media(&a, 0)).unwrap();
    f.upcoming_after(&media(&b, 1), Duration::from_secs(6));
    std::thread::sleep(Duration::from_millis(300));
    drop(first);
    let _again = f.open(&media(&a, 0)).unwrap();
    f.upcoming_after(&media(&b, 1), Duration::from_secs(6));
    assert!(others.recv_timeout(SOON).is_err());
}

/// HTTP-D117: one of the connections that are kept for a skip takes it there, also if the segment was announced.
#[test]
fn a_skip_to_the_next_segment_takes_an_open_connection() {
    let (listener, address) = listen();
    let connections = Arc::new(Mutex::new(0));
    let count = connections.clone();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            *count.lock().unwrap() += 1;
            let mut socket = socket.unwrap();
            std::thread::spawn(move || {
                let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                while let Some(Ok(request)) = lines.next() {
                    while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                    let size = if request.contains("/a ") { SIZE } else { 4 };
                    let head = "HTTP/1.1 200 OK\r\nContent-Length";
                    let _ = write!(socket, "{head}: {size}\r\n\r\nab");
                    // The first two are under way together, and nothing more comes of `a`.
                    std::thread::sleep(Duration::from_millis(100));
                    if size == 4 {
                        let _ = socket.write_all(b"cd");
                    }
                }
            });
        }
    });
    let mut f = fetcher(&address);
    let names = ["x", "y", "a", "b"].map(|name| format!("{address}{name}"));
    let [x, y, a, b] = [(0, 0), (1, 10), (2, 20), (3, 21)].map(|(n, at)| media(&names[n], at));
    let mut first = [f.open(&x).unwrap(), f.open(&y).unwrap()];
    for stream in &mut first {
        let mut at = 0;
        while at < 4 {
            at += stream.read_at(at, &mut [0; 4]).unwrap() as u64;
        }
    }
    drop(first);
    std::thread::sleep(Duration::from_millis(50));
    f.landed();
    let stream = f.open(&a).unwrap();
    f.upcoming_after(&b, Duration::from_secs(6));
    std::thread::sleep(Duration::from_millis(50));
    drop(stream);
    f.open(&b).unwrap();
    assert_eq!(*connections.lock().unwrap(), 2);
}

/// The reader may be faster than the request that waits. It keeps what it was told about the connections (HTTP-D117).
#[test]
fn a_segment_goes_as_soon_as_the_one_in_front_is_here() {
    for _ in 0..5 {
        let (let_go, _others, address) = halting();
        let mut f = fetcher(&address);
        let [a, b] = ["a", "b"].map(|name| format!("{address}{name}"));
        let _stream = f.open(&media(&a, 0)).unwrap();
        f.landed();
        f.upcoming_after(&media(&b, 1), Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(50));
        let waits = |f: &Fetcher| !f.ahead.as_ref().unwrap().pending.has_asked();
        assert!(waits(&f));
        for _ in 1..30 {
            let_go.send(()).unwrap();
        }
        let front = f.front.as_ref().unwrap();
        while front.monitor.stats().bytes_received < front.size {
            std::thread::yield_now();
        }
        assert!(!waits(&f));
        f.open(&media(&b, 1)).unwrap();
    }
}

/// An announced segment is asked for again if it fails, also if somebody needs it before that (CAPI-D44).
#[test]
fn a_segment_that_waits_may_fail_once() {
    let (_let_go, _others, address) = halting();
    let mut f = fetcher(&address);
    let [a, late] = ["a", "late"].map(|name| format!("{address}{name}"));
    let _stream = f.open(&media(&a, 0)).unwrap();
    f.landed();
    f.upcoming_after(&media(&late, 1), Duration::from_secs(60));
    f.open(&media(&late, 1)).unwrap();
    assert!(f.session.request_error.get().is_none());
}

/// HLS-D53: a server may hold back each of its answers. Two at once then bring more.
#[test]
fn the_next_segment_waits_for_none_that_is_slower_than_the_film() {
    // 100 kB/s, and a segment that fills the time between the two.
    for (before, film, waits) in [(0, 1, false), (0, 6, true), (6, 7, false), (1, 7, true)] {
        let (let_go, others, address) = halting();
        let mut f = fetcher(&address);
        let [a, b] = ["a", "b"].map(|name| format!("{address}{name}"));
        let _stream = f.open(&media(&a, 0)).unwrap();
        f.landed();
        f.film = Duration::from_secs(before);
        f.upcoming_after(&media(&b, 1), Duration::from_secs(film));
        for _ in 0..13 {
            let_go.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(others.try_recv().is_err(), waits, "{before} {film}");
    }
}

/// Nobody says anything about the next segment while it isn't listed yet, for example.
#[test]
fn what_the_film_needs_counts_all_segments_since_the_last_time() {
    let (_let_go, _others, address) = halting();
    let mut f = fetcher(&address);
    let [a, b] = ["a", "b"].map(|name| format!("{address}{name}"));
    let pace = |f: &Fetcher| f.front.as_ref().unwrap().pace;
    let size = SIZE as u64;
    let mut streams = vec![f.open(&media(&b, 0)).unwrap()];
    f.landed();
    for sequence in 1..3 {
        streams.push(f.open(&media(&b, sequence)).unwrap());
    }
    f.upcoming_after(&media(&a, 3), Duration::from_secs(9));
    assert!(
        (size * 2 / 9..=size / 3).contains(&pace(&f)),
        "{}",
        pace(&f)
    );
    // Opened again after an error, and a step back during a landing.
    for (sequence, film, expected) in [(3, 12, size / 3), (3, 12, size / 3), (4, 14, size / 2)] {
        streams.push(f.open(&media(&b, sequence)).unwrap());
        f.upcoming_after(&media(&a, sequence + 1), Duration::from_secs(film));
        assert_eq!(pace(&f), expected, "{sequence}");
    }
    // HLS-D17: after an error in the middle, or a skip that failed, it is opened again, and nobody announces anything then.
    let (size, mut film) = (SIZE as u64, 14);
    for (n, failed) in [&[][..], &[20], &[5], &[2], &[9]].into_iter().enumerate() {
        let sequence = 4 + n as u64;
        for sequence in failed.iter().chain([&sequence, &(sequence + 1)]) {
            streams.push(f.open(&media(&b, *sequence)).unwrap());
        }
        film += 2;
        f.upcoming_after(&media(&a, sequence + 2), Duration::from_secs(film));
        assert_eq!(pace(&f), size / 2, "{failed:?}");
    }
    // Only the segment of the landing counts after it, without what is here already. No more comes of `a`.
    let here = size / 30;
    let arrives = |f: &Fetcher| {
        while f.front.as_ref().unwrap().monitor.stats().bytes_received < here {
            std::thread::yield_now();
        }
    };
    for landing in [&[20, 21][..], &[9, 8], &[8, 9], &[9]] {
        for sequence in landing {
            streams.push(f.open(&media(&a, *sequence)).unwrap());
        }
        arrives(&f);
        f.landed();
        f.upcoming_after(&media(&b, 10), Duration::from_secs(1));
        assert_eq!(pace(&f), size - here, "{landing:?}");
    }
    // A skip back, and the one after it isn't listed at first.
    streams.push(f.open(&media(&a, 6)).unwrap());
    arrives(&f);
    f.landed();
    streams.push(f.open(&media(&b, 7)).unwrap());
    f.upcoming_after(&media(&a, 8), Duration::from_secs(2));
    assert_eq!(pace(&f), (size - here + size) / 2);
}
