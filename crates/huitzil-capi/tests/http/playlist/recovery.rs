// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::sync::atomic::AtomicUsize;

#[test]
fn failed_announcement_and_missing_segment() {
    for failures in [1, 2] {
        let data = files("ts_vod");
        let remote = data.clone();
        let attempts = AtomicUsize::new(0);
        let s = Server::new(None, move |r, w| {
            if path(r) == "seg2.ts" && attempts.fetch_add(1, Ordering::SeqCst) < failures {
                return status(w, 404);
            }
            serve(&remote, r, w)
        });
        let h = download(&url(&s), Default::default());
        let f = film(h);
        let local = reference(&data, &config());
        let mut errors = 0;
        playback::compare_retry(&[local, f], |n| {
            errors += 1;
            assert_eq!(n, HUITZIL_E_IO);
            let i = info(h);
            assert_eq!((i.error, i.http_status), (HUITZIL_HTTP_STATUS, 404));
        });
        assert_eq!(errors, failures - 1);
        assert_eq!(info(h).error, 0);
        // SAFETY: No other calls are in flight.
        unsafe {
            huitzil_destroy(local);
            huitzil_destroy(f);
            huitzil_http_destroy(h);
        }
    }
}

/// HTTP-D116. The connection ends after half of the answer.
fn half(bytes: &[u8], out: &mut dyn Write) -> io::Result<()> {
    let n = bytes.len();
    write!(out, "HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n")?;
    out.write_all(&bytes[..n / 2])
}

/// A segment goes on where it was cut. The list may be another one by then, so it begins anew.
#[test]
fn cut_answers() {
    let data = files("ts_vod");
    let remote = data.clone();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let s = Server::new(None, move |r, w| {
        let from = r.lines().find_map(|l| l.strip_prefix("range: "));
        let mut log = log.lock().unwrap();
        let request = (path(r).to_owned(), from.map(str::to_owned));
        let again = log.iter().any(|(name, _)| *name == request.0);
        log.push(request);
        drop(log);
        if again {
            return serve(&remote, r, w);
        }
        let bytes = &remote[path(r)];
        if path(r) == "index.m3u8" {
            // As long as the other one, without any address in it.
            return half(
                &[&b"#EXTM3U\n"[..], &vec![b'#'; bytes.len() - 8]].concat(),
                w,
            );
        }
        half(bytes, w)
    });
    let h = download(&url(&s), Default::default());
    let f = film(h);
    let local = reference(&data, &config());
    playback::compare(&[local, f]);
    let mut asked = asked.lock().unwrap().clone();
    asked.sort();
    let mut expected = Vec::new();
    for (name, bytes) in &data {
        if name == "index.m3u8" {
            expected.extend([(name.clone(), None), (name.clone(), None)]);
        } else if name.starts_with("seg") {
            let rest = format!("bytes={}-", bytes.len() / 2);
            expected.extend([(name.clone(), None), (name.clone(), Some(rest))]);
        }
    }
    expected.sort();
    assert_eq!(asked, expected);
    let i = info(h);
    assert_eq!((i.error, i.reconnects), (0, 3));
    // SAFETY: Both films have reached the end.
    unsafe {
        huitzil_destroy(local);
        huitzil_destroy(f);
        huitzil_http_destroy(h);
    }
}

#[test]
fn a_list_that_is_always_cut() {
    let data = files("ts_vod");
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let s = Server::new(None, move |r, w| {
        count.fetch_add(1, Ordering::SeqCst);
        half(&data[path(r)], w)
    });
    let h = download(&url(&s), Default::default());
    // SAFETY: The download lives until the end.
    unsafe {
        let status = huitzil_open_http(h, null(), null(), &mut null_mut());
        assert_eq!(status, HUITZIL_E_IO);
        assert_eq!(info(h).error, HUITZIL_HTTP_UNREACHABLE);
        huitzil_http_destroy(h);
    }
    assert_eq!(requests.load(Ordering::SeqCst), 3);
}

#[test]
fn growing_and_reload_status() {
    let data = files("ts_vod");
    let remote = data.clone();
    let loads = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let log = loads.clone();
    let list = String::from_utf8(remote["index.m3u8"].clone())
        .unwrap()
        .replace("TARGETDURATION:2", "TARGETDURATION:1")
        .replace("TYPE:VOD", "TYPE:EVENT");
    let prefix = list.rsplit_once("#EXTINF:").unwrap().0.to_owned();
    let copy = prefix.clone();
    let foreign = Server::new(None, move |r, w| {
        if r.contains("x-session:") {
            return status(w, 403);
        }
        range(r, copy.as_bytes(), w)
    });
    let redirect = foreign.url.clone();
    let headers = Arc::new(Mutex::new(Vec::new()));
    let record = headers.clone();
    let s = Server::new(None, move |r, w| {
        record
            .lock()
            .unwrap()
            .push((path(r).to_owned(), r.contains("x-session:")));
        if path(r) != "index.m3u8" {
            return serve(&remote, r, w);
        }
        let mut times = log.lock().unwrap();
        times.push(Instant::now());
        match times.len() {
            1 => range(r, prefix.as_bytes(), w),
            2 => write!(
                w,
                "HTTP/1.1 302 Move\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            3 => status(w, 410),
            4 => status(w, 503),
            _ => serve(&remote, r, w),
        }
    });
    let h = download(
        &url(&s),
        HttpRequest {
            retry_ms: 1,
            headers: &header(),
            header_count: 1,
            ..Default::default()
        },
    );
    let f = film(h);
    let local = reference(&data, &config());
    let mut errors = Vec::new();
    let mut waits = 0;
    let started = Instant::now();
    playback::compare_retry(&[local, f], |n| {
        assert!(started.elapsed() < TIMEOUT);
        match n {
            HUITZIL_E_NOT_READY => {
                if waits == 0 {
                    // A slow machine may get here only after the first reload is due.
                    let loads = loads.lock().unwrap();
                    assert!(loads.len() == 1 || loads[0].elapsed() >= Duration::from_millis(800));
                }
                waits += 1;
                thread::park_timeout(Duration::from_millis(25));
            }
            HUITZIL_E_IO => {
                let i = info(h);
                assert_eq!(i.error, HUITZIL_HTTP_STATUS);
                errors.push(i.http_status);
            }
            _ => panic!("unexpected status {n}"),
        }
    });
    assert!(waits > 0);
    assert_eq!(errors, [410, 503]);
    assert_eq!(info(h).error, 0);
    let times = loads.lock().unwrap();
    assert_eq!(times.len(), 5);
    let headers = headers.lock().unwrap();
    let lists: Vec<_> = headers
        .iter()
        .filter(|(name, _)| name == "index.m3u8")
        .map(|(_, sent)| *sent)
        .collect();
    // One answer from another host changes nothing for the list and what its own server names.
    assert_eq!(lists, [true; 5]);
    assert!(headers.contains(&("seg2.ts".into(), true)));
    // 1 s, and half of it if nothing was new. The first request can take a while to get here.
    assert!(times[1].duration_since(times[0]) >= Duration::from_millis(800));
    assert!(times[2].duration_since(times[1]) >= Duration::from_millis(400));
    // SAFETY: Both films have reached the end.
    unsafe {
        huitzil_destroy(local);
        huitzil_destroy(f);
        huitzil_http_destroy(h);
    }
}

#[test]
fn close_playlist_and_first_segment() {
    for (target, destroy) in [
        ("index.m3u8", false),
        ("index.m3u8", true),
        ("seg0.ts", false),
    ] {
        let data = files("ts_vod");
        let (block, started, resume) = Block::new();
        let s = Server::new(None, move |r, w| {
            if path(r) == target {
                block.wait();
            }
            serve(&data, r, w)
        });
        let h = download(&url(&s), Default::default());
        // SAFETY: Only close races open. Destroy has exclusive use.
        unsafe {
            if destroy {
                started.recv_timeout(TIMEOUT).unwrap();
                let t = Instant::now();
                huitzil_http_destroy(h);
                elapsed("playlist destroy", t);
            } else {
                let address = h as usize;
                let job = thread::spawn(move || {
                    huitzil_open_http(address as *mut Http, null(), null(), &mut null_mut())
                });
                started.recv_timeout(TIMEOUT).unwrap();
                let t = Instant::now();
                assert_eq!(huitzil_http_close(h), 0);
                assert_eq!(job.join().unwrap(), HUITZIL_E_ABORTED);
                elapsed(target, t);
                huitzil_http_destroy(h);
            }
        }
        resume.send(()).unwrap();
    }
}

#[test]
fn interrupt_announcement() {
    for close in [false, true] {
        let data = files("ts_vod");
        let remote = data.clone();
        let (block, started, resume) = Block::new();
        let first = AtomicBool::new(true);
        let s = Server::new(None, move |r, w| {
            if path(r) == "seg2.ts" && first.swap(false, Ordering::SeqCst) {
                block.wait();
            }
            serve(&remote, r, w)
        });
        let h = download(&url(&s), Default::default());
        let f = film(h);
        let local = reference(&data, &config());
        let (film_addr, http_addr) = (f as usize, h as usize);
        let job = thread::spawn(move || {
            started.recv_timeout(TIMEOUT).unwrap();
            let now = Instant::now();
            // SAFETY: Interrupt and close may run during a packet read.
            unsafe {
                if close {
                    assert_eq!(huitzil_http_close(http_addr as *mut Http), 0);
                } else {
                    assert_eq!(huitzil_interrupt(film_addr as *mut Handle), 0);
                }
            }
            now
        });
        let mut job = Some(job);
        // SAFETY: Owner is the sole packet reader. The interrupting thread
        // returns before the handles or the server are released.
        unsafe {
            if close {
                let mut p = packet();
                loop {
                    let n = huitzil_read_packet(f, &mut p);
                    if n != 0 {
                        assert_eq!(n, HUITZIL_E_ABORTED);
                        break;
                    }
                    huitzil_packet_free(f, &mut p);
                }
                elapsed("close ahead", job.take().unwrap().join().unwrap());
                assert_eq!(huitzil_clear_interrupt(f), 0);
                assert_eq!(huitzil_read_packet(f, &mut p), HUITZIL_E_ABORTED);
            } else {
                playback::compare_retry(&[local, f], |n| {
                    assert_eq!(n, HUITZIL_E_ABORTED);
                    elapsed("interrupt ahead", job.take().unwrap().join().unwrap());
                    assert_eq!(huitzil_clear_interrupt(f), 0);
                    resume.send(()).unwrap();
                });
            }
            assert!(job.is_none());
            huitzil_destroy(local);
            huitzil_destroy(f);
            huitzil_http_destroy(h);
        }
        if close {
            resume.send(()).unwrap();
        }
    }
}

#[test]
fn destroy_announcement() {
    #[cfg(target_os = "linux")]
    let threads = || {
        // Listing /proc/self/task can stop early while a thread ends.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find_map(|l| l.strip_prefix("Threads:"));
        line.unwrap().trim().parse::<usize>().unwrap()
    };
    #[cfg(target_os = "linux")]
    let initial = threads();
    for _ in 0..10 {
        let data = files("ts_vod");
        let (block, started, resume) = Block::new();
        let s = Server::new(None, move |r, w| {
            if path(r) == "seg1.ts" {
                block.wait();
            }
            serve(&data, r, w)
        });
        let h = download(&url(&s), Default::default());
        let f = film(h);
        started.recv_timeout(TIMEOUT).unwrap();
        let t = Instant::now();
        // SAFETY: Only the background request remains.
        unsafe {
            huitzil_destroy(f);
            huitzil_http_destroy(h);
        }
        elapsed("destroy ahead", t);
        resume.send(()).unwrap();
    }
    // cargo test runs other tests in the same process, and their threads would count too.
    #[cfg(target_os = "linux")]
    if std::env::var_os("NEXTEST").is_some() {
        let t = Instant::now();
        while threads() > initial {
            assert!(
                t.elapsed() < TIMEOUT,
                "{} threads, {initial} before",
                threads()
            );
            thread::yield_now();
        }
    }
}
