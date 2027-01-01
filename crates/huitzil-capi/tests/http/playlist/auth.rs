// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::sync::{Barrier, atomic::AtomicUsize};

pub(super) fn redirect(w: &mut dyn Write, to: &str) -> io::Result<()> {
    write!(
        w,
        "HTTP/1.1 302 Move\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

#[test]
fn redirects_and_origins() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let data = files("ts_vod");
    let foreign = Server::new(None, move |r, w| {
        seen.lock().unwrap().push(r.to_owned());
        match path(r) {
            "file" => redirect(w, "/other/master.m3u8"),
            "other/master.m3u8" => range(
                r,
                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=10\nsub/list.m3u8\n",
                w,
            ),
            "other/sub/list.m3u8" => redirect(w, "../../media/index.m3u8"),
            p if p.starts_with("media/") => range(r, &data[&p[6..]], w),
            _ => status(w, 404),
        }
    });
    let to = foreign.url.clone();
    let original = Server::new(None, move |r, w| {
        if !r.contains("x-session: renewed") || !r.contains("user-agent: custom") {
            return status(w, 403);
        }
        match path(r) {
            "index.m3u8"=>redirect(w,"private/list.m3u8"),
            "private/list.m3u8"=>redirect(w,&to),
            "direct.m3u8"=>range(r,format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n{}/media/seg0.ts\n#EXT-X-ENDLIST\n",to.trim_end_matches("/file")).as_bytes(),w),
            _=>status(w,404),
        }
    });
    let headers = [
        header(),
        Header {
            name: c"User-Agent".as_ptr(),
            value: c"custom".as_ptr(),
        },
    ];
    for name in ["index", "direct"] {
        let h = download(
            &url(&original).replace("index", name),
            HttpRequest {
                headers: headers.as_ptr(),
                header_count: 2,
                ..Default::default()
            },
        );
        let f = film(h);
        playback::compare(&[f]);
        // SAFETY: Release both handles with no calls outstanding.
        unsafe {
            huitzil_destroy(f);
            huitzil_http_destroy(h);
        }
    }
    let seen = log.lock().unwrap();
    assert_eq!(seen.len(), 8);
    assert!(
        seen.iter()
            .all(|r| !r.contains("x-session:") && r.contains("user-agent: custom"))
    );
}

extern "C" fn renew(p: Ptr, h: *mut Http) {
    // SAFETY: The test keeps the counter until download destruction. The
    // callback may replace the headers on the live download.
    unsafe {
        (*p.cast::<AtomicUsize>()).fetch_add(1, Ordering::SeqCst);
        huitzil_http_set_headers(h, &header(), 1);
    }
}

#[test]
fn shared_login_and_replacement() {
    for kind in ["master", "segment", "both", "replace", "absent"] {
        let data = files("fmp4_vod");
        let remote = data.clone();
        let barrier = Barrier::new(2);
        let s = Server::new(None, move |r, w| {
            let need = match kind {
                "master" => true,
                "both" => matches!(path(r), "init.mp4" | "seg0.m4s"),
                "segment" => path(r) == "seg1.m4s",
                _ => path(r) != "index.m3u8",
            };
            if need && !r.contains("x-session: renewed") {
                if kind == "both" {
                    barrier.wait();
                }
                return status(w, 401);
            }
            if path(r) == "index.m3u8" && kind == "master" {
                return range(
                    r,
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=10\nlist.m3u8\n",
                    w,
                );
            }
            serve(&remote, &r.replace("/list.m3u8", "/index.m3u8"), w)
        });
        let counter = AtomicUsize::new(0);
        let h = download(
            &url(&s),
            HttpRequest {
                login: (kind != "absent").then_some(renew),
                opaque: ptr::from_ref(&counter).cast_mut().cast(),
                ..Default::default()
            },
        );
        // SAFETY: The counter, headers and fixture remain live through destruction.
        unsafe {
            assert_eq!(huitzil_http_wait(h, 15000), 0);
            if kind == "replace" {
                assert_eq!(huitzil_http_set_headers(h, &header(), 1), 0);
            }
            if kind == "absent" {
                assert_eq!(
                    huitzil_open_http(h, null(), null(), &mut null_mut()),
                    HUITZIL_E_IO
                );
                assert_eq!(
                    (info(h).error, info(h).http_status),
                    (HUITZIL_HTTP_STATUS, 401)
                );
            } else {
                let f = film(h);
                let local = reference(&data, &config());
                playback::compare(&[local, f]);
                huitzil_destroy(f);
                huitzil_destroy(local);
            }
            huitzil_http_destroy(h);
        }
        assert_eq!(
            counter.load(Ordering::SeqCst),
            usize::from(!matches!(kind, "replace" | "absent"))
        );
    }
}

#[test]
fn foreign_401_never_asks_for_login() {
    let foreign = Server::new(None, |_, w| status(w, 401));
    let to = foreign.url.clone();
    let original = Server::new(None, move |_, w| redirect(w, &to));
    let counter = AtomicUsize::new(0);
    let h = download(
        &url(&original),
        HttpRequest {
            login: Some(renew),
            opaque: ptr::from_ref(&counter).cast_mut().cast(),
            ..Default::default()
        },
    );
    // SAFETY: The callback counter outlives the download.
    unsafe {
        assert_eq!(huitzil_http_wait(h, 15000), HUITZIL_E_IO);
        assert_eq!(info(h).http_status, 401);
        huitzil_http_destroy(h);
    }
    assert_eq!(counter.load(Ordering::SeqCst), 0);
}

#[test]
fn foreign_master_cannot_restore_headers_at_origin() {
    let base = Arc::new(std::sync::OnceLock::<String>::new());
    let destination = base.clone();
    let foreign = Server::new(None, move |r, w| {
        if r.contains("x-session:") {
            return status(w, 403);
        }
        let local = destination.get().unwrap();
        match path(r) {
            "file" => range(
                r,
                format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=10\n{local}/media.m3u8\n").as_bytes(),
                w,
            ),
            "back" => redirect(w, &format!("{local}/media.m3u8")),
            _ => status(w, 404),
        }
    });
    let to = foreign.url.clone();
    let data = files("fmp4_vod");
    let record = Arc::new(Mutex::new(Vec::new()));
    let log = record.clone();
    let original = Server::new(None, move |r, w| {
        log.lock()
            .unwrap()
            .push((path(r).to_string(), r.contains("x-session: renewed")));
        match path(r) {
            "index.m3u8" => redirect(w, &to),
            "back.m3u8" => redirect(w, &to.replace("/file", "/back")),
            "media.m3u8" => range(r, &data["index.m3u8"], w),
            _ => serve(&data, r, w),
        }
    });
    base.set(original.url.replace("/file", "")).unwrap();
    for name in ["index", "back"] {
        let h = download(
            &url(&original).replace("index", name),
            HttpRequest {
                headers: &header(),
                header_count: 1,
                ..Default::default()
            },
        );
        let f = film(h);
        playback::compare(&[f]);
        // SAFETY: All callbacks finished before releasing the handles.
        unsafe {
            huitzil_destroy(f);
            huitzil_http_destroy(h);
        }
        let mut seen = record.lock().unwrap();
        assert_eq!(seen.len(), 6);
        assert!(seen[0].1);
        assert!(seen[1..].iter().all(|(_, present)| !present));
        seen.clear();
    }
}

/// A newer list from another host names addresses at the first server. It must not choose what gets
/// the login, but the list's own address still does, as the third request for it shows.
#[test]
fn a_foreign_reload_cannot_pick_what_gets_the_login() {
    let data = files("ts_vod");
    let list = String::from_utf8(data["index.m3u8"].clone()).unwrap();
    let list = list.replace("TARGETDURATION:2", "TARGETDURATION:1");
    let list = list.replace("TYPE:VOD", "TYPE:EVENT");
    let growing = list.replace("#EXT-X-ENDLIST", "");
    let first = growing.rsplit_once("#EXTINF:").unwrap().0.to_owned();
    let base = Arc::new(std::sync::OnceLock::<String>::new());
    let place = base.clone();
    let foreign = Server::new(None, move |r, w| {
        if r.contains("x-session:") {
            return status(w, 403);
        }
        let named = format!("{}/seg", place.get().unwrap());
        range(
            r,
            growing.replace("\nseg", &format!("\n{named}")).as_bytes(),
            w,
        )
    });
    let to = foreign.url.clone();
    let record = Arc::new(Mutex::new(Vec::new()));
    let log = record.clone();
    let remote = data.clone();
    let original = Server::new(None, move |r, w| {
        let mut log = log.lock().unwrap();
        let before = log.iter().filter(|(name, _)| name == path(r)).count();
        log.push((path(r).to_owned(), r.contains("x-session: renewed")));
        drop(log);
        match path(r) {
            "index.m3u8" if before == 0 => range(r, first.as_bytes(), w),
            "index.m3u8" if before == 1 => redirect(w, &to),
            "index.m3u8" => range(r, list.as_bytes(), w),
            _ => serve(&remote, r, w),
        }
    });
    base.set(original.url.replace("/file", "")).unwrap();
    let h = download(
        &url(&original),
        HttpRequest {
            headers: &header(),
            header_count: 1,
            ..Default::default()
        },
    );
    let f = film(h);
    let local = reference(&data, &config());
    let started = Instant::now();
    playback::compare_retry(&[local, f], |n| {
        assert!(started.elapsed() < TIMEOUT);
        assert_eq!(n, HUITZIL_E_NOT_READY);
        thread::park_timeout(Duration::from_millis(25));
    });
    // SAFETY: Both films have reached the end.
    unsafe {
        huitzil_destroy(local);
        huitzil_destroy(f);
        huitzil_http_destroy(h);
    }
    let seen = record.lock().unwrap();
    let of = |name| seen.iter().filter(move |s| s.0 == name).map(|s| s.1);
    assert!(of("index.m3u8").count() == 3 && of("index.m3u8").all(|sent| sent));
    assert!(of("seg0.ts").all(|sent| sent));
    assert!(of("seg2.ts").count() == 1 && of("seg2.ts").all(|sent| !sent));
}
