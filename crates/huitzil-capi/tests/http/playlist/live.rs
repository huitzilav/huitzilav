// SPDX-License-Identifier: MPL-2.0
use super::*;

#[test]
fn live_empty_download_reopens() {
    let remote = files("fmp4_vod");
    let loaded = Arc::new(Mutex::new(Vec::new()));
    let times = loaded.clone();
    let s = Server::new(None, move |r, w| {
        if path(r) == "index.m3u8" {
            let mut t = times.lock().unwrap();
            t.push(Instant::now());
            if t.len() == 1 {
                return range(
                    r,
                    b"#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-TARGETDURATION:1\n",
                    w,
                );
            }
        }
        serve(&remote, r, w)
    });
    let h = download(&url(&s), Default::default());
    let mut f = null_mut();
    let start = Instant::now();
    // SAFETY: One owner, writable result and live download throughout.
    unsafe {
        loop {
            match huitzil_open_http(h, null(), &config(), &mut f) {
                HUITZIL_OK => break,
                HUITZIL_E_NOT_READY if start.elapsed() < Duration::from_secs(4) => {
                    thread::park_timeout(Duration::from_millis(20))
                }
                n => panic!("opening after an empty list returned {n}"),
            }
        }
        huitzil_destroy(f);
        huitzil_destroy(film(h));
        huitzil_http_destroy(h);
    }
    let t = loaded.lock().unwrap();
    assert_eq!(t.len(), 2);
    // The library counts from sending. On a busy computer the first request takes a while to get here.
    assert!(t[1].duration_since(t[0]) >= Duration::from_millis(700));
}

fn rolling(sequence: u64) -> String {
    format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n#EXT-X-DISCONTINUITY-SEQUENCE:{sequence}\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nseg0.m4s\n#EXTINF:2,\nseg1.m4s\n"
    )
}

#[test]
fn live_http_pause() {
    let remote = files("fmp4_vod");
    let loads = Arc::new(Mutex::new(Vec::new()));
    let log = loads.clone();
    let moved = Arc::new(AtomicBool::new(false));
    let slide = moved.clone();
    let s = Server::new(None, move |r, w| {
        if path(r) == "index.m3u8" {
            log.lock().unwrap().push(Instant::now());
            return range(
                r,
                rolling(if slide.load(Ordering::SeqCst) { 12 } else { 1 }).as_bytes(),
                w,
            );
        }
        serve(&remote, r, w)
    });
    let h = download(&url(&s), Default::default());
    let f = film(h);
    let mut p = packet();
    let mut win = HlsWindow {
        struct_size: size_of::<HlsWindow>() as _,
        ..Default::default()
    };
    // SAFETY: One caller, live handles, writable descriptors. Free every successful packet.
    unsafe {
        assert_eq!(huitzil_read_packet(f, &mut p), 0);
        huitzil_packet_free(f, &mut p);
        assert_eq!(huitzil_hls_get_window(f, &mut win), 0);
        let old = win.oldest_us;
        moved.store(true, Ordering::SeqCst);
        let start = Instant::now();
        while win.oldest_us == old {
            assert!(start.elapsed() < TIMEOUT);
            assert_eq!(huitzil_hls_refresh(f), 0);
            assert_eq!(huitzil_hls_get_window(f, &mut win), 0);
            thread::park_timeout(Duration::from_millis(10));
        }
        loop {
            let code = huitzil_read_packet(f, &mut p);
            if code == HUITZIL_E_BEHIND_WINDOW {
                break;
            }
            assert_eq!(code, 0);
            huitzil_packet_free(f, &mut p);
        }
        assert_eq!(huitzil_seek(f, win.live_us, 0, &mut 0), 0);
        assert_eq!(huitzil_read_packet(f, &mut p), 0);
        huitzil_packet_free(f, &mut p);
        huitzil_destroy(f);
        huitzil_destroy(film(h));
        huitzil_http_destroy(h);
    }
    let log = loads.lock().unwrap();
    assert!(log.len() >= 2);
    for (i, pair) in log.windows(2).enumerate() {
        let min = if i == 0 { 700 } else { 300 };
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(min));
    }
}

#[test]
fn live_http_status() {
    use std::sync::atomic::AtomicUsize;
    for resource in ["index.m3u8", "seg1.m4s"] {
        for code in [404, 410, 503] {
            let remote = files("fmp4_vod");
            let fail = Arc::new(AtomicBool::new(false));
            let enabled = fail.clone();
            let attempts = Arc::new(AtomicUsize::new(0));
            let calls = attempts.clone();
            let s = Server::new(None, move |r, w| {
                if path(r) == resource
                    && enabled.load(Ordering::SeqCst)
                    && (calls.fetch_add(1, Ordering::SeqCst) == 0 || code != 503)
                {
                    return status(w, code);
                }
                if path(r) == "index.m3u8" {
                    return range(r, rolling(1).as_bytes(), w);
                }
                serve(&remote, r, w)
            });
            let h = download(
                &url(&s),
                HttpRequest {
                    retry_ms: 3000,
                    ..Default::default()
                },
            );
            let f = film(h);
            fail.store(true, Ordering::SeqCst);
            let start = Instant::now();
            // SAFETY: No concurrent film calls, all descriptors and handles live.
            unsafe {
                let result = loop {
                    assert!(start.elapsed() < TIMEOUT);
                    let result = if resource == "index.m3u8" {
                        huitzil_hls_refresh(f)
                    } else {
                        let mut win = HlsWindow {
                            struct_size: size_of::<HlsWindow>() as _,
                            ..Default::default()
                        };
                        assert_eq!(huitzil_hls_get_window(f, &mut win), 0);
                        huitzil_seek(f, win.oldest_us + 2_000_000, 0, &mut 0)
                    };
                    if attempts.load(Ordering::SeqCst) > 0 {
                        break result;
                    }
                    thread::park_timeout(Duration::from_millis(20));
                };
                if code == 503 {
                    assert_eq!(result, 0);
                    assert!(attempts.load(Ordering::SeqCst) >= 2);
                } else {
                    assert_eq!(result, HUITZIL_E_IO);
                    assert_eq!(info(h).http_status, u32::from(code));
                }
                huitzil_destroy(f);
                huitzil_http_destroy(h);
            }
        }
    }
}

/// The channel is over: its segments are gone, but only the list says that for sure.
#[test]
fn live_list_gone_beats_missing_segment() {
    let remote = files("fmp4_vod");
    let over = Arc::new(AtomicBool::new(false));
    let ended = over.clone();
    let s = Server::new(None, move |r, w| {
        if ended.load(Ordering::SeqCst) {
            return status(w, if path(r) == "index.m3u8" { 410 } else { 404 });
        }
        if path(r) == "index.m3u8" {
            return range(r, rolling(1).as_bytes(), w);
        }
        serve(&remote, r, w)
    });
    let h = download(&url(&s), Default::default());
    let f = film(h);
    over.store(true, Ordering::SeqCst);
    let start = Instant::now();
    // SAFETY: One caller, live handles, writable descriptors. Free every successful packet.
    unsafe {
        loop {
            let mut p = packet();
            match huitzil_read_packet(f, &mut p) {
                HUITZIL_OK => assert_eq!(huitzil_packet_free(f, &mut p), 0),
                HUITZIL_E_IO if info(h).http_status == 410 => break,
                HUITZIL_E_IO | HUITZIL_E_NOT_READY => {
                    assert!(start.elapsed() < TIMEOUT, "{}", info(h).http_status);
                    thread::park_timeout(Duration::from_millis(20));
                }
                n => panic!("unexpected {n}"),
            }
        }
        huitzil_destroy(f);
        huitzil_http_destroy(h);
    }
}
