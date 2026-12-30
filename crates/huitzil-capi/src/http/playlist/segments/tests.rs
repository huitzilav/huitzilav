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
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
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
    let snapshot = cache.lock().unwrap();
    Fetcher::new(Rc::new(session), &snapshot, cache.clone())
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
