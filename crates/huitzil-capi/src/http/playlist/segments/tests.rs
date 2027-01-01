// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_transport_http::{HttpClient, HttpConfig};
use std::{
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpListener},
    sync::Mutex,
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
