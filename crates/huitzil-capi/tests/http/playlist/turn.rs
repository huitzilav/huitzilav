// SPDX-License-Identifier: MPL-2.0
//! HTTP-D105 and D117 through the C interface: which connection carries what.
use super::*;
use std::{
    io::{BufRead, BufReader},
    net::{Shutdown, TcpListener, TcpStream},
};

type Seen = Arc<Mutex<Vec<(usize, String)>>>;

/// Keeps every connection open and notes its number with each file. Those in `held` never arrive in full.
fn keeping(data: Files, held: &'static [&str]) -> (String, Seen, impl FnOnce()) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let (seen, data) = (Seen::default(), Arc::new(data));
    let (notes, stop) = (seen.clone(), Arc::new(AtomicBool::new(false)));
    let stopping = stop.clone();
    let accept = thread::spawn(move || {
        let mut open: Vec<(TcpStream, thread::JoinHandle<()>)> = Vec::new();
        for (id, socket) in listener.incoming().enumerate() {
            let socket = socket.unwrap();
            if stopping.load(Ordering::Acquire) {
                break;
            }
            let (data, notes) = (data.clone(), notes.clone());
            let control = socket.try_clone().unwrap();
            let job = thread::spawn(move || {
                let mut out = socket.try_clone().unwrap();
                let mut lines = BufReader::new(socket).lines();
                while let Some(Ok(request)) = lines.next() {
                    while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                    let bytes = &data[path(&request)];
                    notes.lock().unwrap().push((id, path(&request).into()));
                    let head =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", bytes.len());
                    let held = held.contains(&path(&request));
                    let part = &bytes[..bytes.len() - if held { 1000 } else { 0 }];
                    if out
                        .write_all(head.as_bytes())
                        .and(out.write_all(part))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            open.push((control, job));
        }
        for (socket, job) in open {
            let _ = socket.shutdown(Shutdown::Both);
            job.join().unwrap();
        }
    });
    let stop = move || {
        stop.store(true, Ordering::Release);
        drop(TcpStream::connect(addr).unwrap());
        accept.join().unwrap();
    };
    (format!("http://{addr}/index.m3u8"), seen, stop)
}

#[test]
fn first_segment_gets_the_open_connection() {
    // Without an order the init segment wins a third of the time or more. With it, only a thread
    // that starts very late on a busy machine can miss its turn.
    let mut missed = Vec::new();
    for _ in 0..40 {
        let (url, seen, stop) = keeping(files("fmp4_vod"), &[]);
        let h = download(&url, Default::default());
        let f = film(h);
        // SAFETY: One owner, released in order.
        unsafe {
            assert_eq!(huitzil_destroy(f), 0);
            assert_eq!(huitzil_http_destroy(h), 0);
        }
        stop();
        let seen = seen.lock().unwrap();
        let by = |name| seen.iter().find(|(_, p)| p == name).unwrap().0;
        if by("seg0.m4s") != by("index.m3u8") {
            missed.push(seen.clone());
        }
    }
    assert!(missed.len() <= 4, "{} of 40: {missed:?}", missed.len());
}

/// The three segments of 2 s again and again, each time 6 s later.
fn long(count: usize) -> Files {
    let mut all = files("fmp4_vod");
    let list = String::from_utf8(all["index.m3u8"].clone()).unwrap();
    let mut list = list[..list.find("#EXTINF").unwrap()].to_owned();
    for n in 0..count {
        let mut bytes = all[&format!("seg{}.m4s", n % 3)].clone();
        // The times of picture and sound in their `tfdt` boxes.
        for (at, round) in [(200, 92_160), (400, 266_240)] {
            assert_eq!(&bytes[at - 8..at - 4], b"tfdt");
            let time = u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap());
            let time = time % round + (n / 3) as u64 * round;
            bytes[at..at + 8].copy_from_slice(&time.to_be_bytes());
        }
        all.insert(format!("seg{n}.m4s"), bytes);
        list += &format!("#EXTINF:2.000000,\nseg{n}.m4s\n");
    }
    all.insert(
        "index.m3u8".into(),
        (list + "#EXT-X-ENDLIST\n").into_bytes(),
    );
    all
}

/// With segments of 2 s, each pair is the first with enough film before it.
const HELD: &[&str] = &["seg3.m4s", "seg4.m4s", "seg9.m4s", "seg10.m4s"];

/// Waits until `name` is asked for, `from` that place on. Its place, and whether its connection was there before.
fn asked(seen: &Seen, name: &str, from: usize) -> (usize, bool) {
    let started = Instant::now();
    loop {
        let seen = seen.lock().unwrap();
        if let Some(at) = seen[from..].iter().position(|s| s.1 == name) {
            let at = from + at;
            return (at, seen[..from].iter().any(|old| old.0 == seen[at].0));
        }
        assert!(started.elapsed() < TIMEOUT, "{name} {seen:?}");
        drop(seen);
        thread::sleep(Duration::from_millis(2));
    }
}
/// Reads into the segment that is held. The one after it is asked for as well.
fn play(f: *mut Handle, until_ms: i64) {
    let mut p = packet();
    // SAFETY: The film is alive and each packet goes back.
    unsafe {
        loop {
            assert_eq!(huitzil_read_packet(f, &mut p), 0);
            let (track, pts) = (p.track, p.pts);
            assert_eq!(huitzil_packet_free(f, &mut p), 0);
            if track == 0 && pts * 1_000 >= until_ms * 15_360 {
                break;
            }
        }
    }
    // What came in full is back in the pool.
    thread::sleep(Duration::from_millis(50));
}

/// While a film plays, two segments are on the way, and a skip closes both connections.
/// What it asks for first has to find others that are open.
#[test]
fn a_skip_finds_open_connections() {
    let (url, seen, stop) = keeping(long(15), HELD);
    let h = download(&url, Default::default());
    let f = film(h);
    play(f, 6_500);
    asked(&seen, "seg4.m4s", 0);
    // A second skip finds some as well. The place is found in the segment before.
    for (to, first) in [(12, "seg5.m4s"), (0, "seg0.m4s")] {
        let before = seen.lock().unwrap().len();
        // SAFETY: The film is alive.
        unsafe { assert_eq!(huitzil_seek(f, to * 1_000_000, 0, &mut 0), 0) };
        assert!(asked(&seen, first, before).1, "{:?}", seen.lock().unwrap());
        if to > 0 {
            play(f, 18_500);
        }
    }
    // SAFETY: One owner, released in order.
    unsafe {
        assert_eq!(huitzil_destroy(f), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
    }
    stop();
}

/// Some apps skip with a new film on the same client.
#[test]
fn the_next_film_finds_open_connections() {
    let (url, seen, stop) = keeping(long(6), HELD);
    let (client, h) = start(&url, ClientConfig::default(), Default::default());
    let f = film(h);
    play(f, 6_500);
    let (ahead, _) = asked(&seen, "seg4.m4s", 0);
    // SAFETY: One owner, released in order.
    unsafe {
        assert_eq!(huitzil_destroy(f), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
        let address = CString::new(url).unwrap();
        let request = HttpRequest {
            struct_size: size_of::<HttpRequest>() as _,
            url: address.as_ptr(),
            ..Default::default()
        };
        let mut h = null_mut();
        assert_eq!(huitzil_http_start(client, &request, &mut h), 0);
        let f = film(h);
        for name in ["index.m3u8", "init.mp4", "seg0.m4s"] {
            assert!(
                asked(&seen, name, ahead + 1).1,
                "{name} {:?}",
                seen.lock().unwrap()
            );
        }
        assert_eq!(huitzil_destroy(f), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
        assert_eq!(huitzil_client_destroy(client), 0);
    }
    stop();
}
