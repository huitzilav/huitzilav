// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::sync::{Barrier, atomic::AtomicUsize};

fn redirect(w: &mut dyn Write, to: &str) -> io::Result<()> {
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

fn sound_files() -> Files {
    let mut data = Files::new();
    data.insert("index.m3u8".into(),b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"sound\",URI=\"fmp4-audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nfmp4-video.m3u8\n".to_vec());
    for name in [
        "fmp4-video.m3u8",
        "fmp4-audio.m3u8",
        "fmp4-video.m4s",
        "fmp4-audio.m4s",
    ] {
        data.insert(
            name.into(),
            std::fs::read(format!("../huitzil-hls/tests/sound/{name}")).unwrap(),
        );
    }
    data
}

#[test]
fn sound_redirect_and_callbacks() {
    let data = sound_files();
    assert!(reference_flags(&data, &config(), 0, HUITZIL_E_UNSUPPORTED).is_null());
    let local = reference_flags(&data, &config(), HUITZIL_HLS_SEPARATE_AUDIO, 0);
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let remote = data.clone();
    let foreign = Server::new(None, move |r, w| {
        seen.lock().unwrap().push(path(r).to_owned());
        if r.contains("x-session:") {
            return status(w, 403);
        }
        serve(&remote, r, w)
    });
    let to = foreign.url.replace("/file", "/fmp4-audio.m3u8");
    let remote = data.clone();
    let seen = log.clone();
    let original = Server::new(None, move |r, w| {
        if !r.contains("x-session: renewed") {
            return status(w, 403);
        }
        if path(r) == "fmp4-audio.m3u8" {
            return redirect(w, &to);
        }
        seen.lock().unwrap().push(path(r).to_owned());
        serve(&remote, r, w)
    });
    let h = download(
        &url(&original),
        HttpRequest {
            headers: &header(),
            header_count: 1,
            ..Default::default()
        },
    );
    let remote = film(h);
    playback::compare(&[local, remote]);
    // SAFETY: Both sources and descriptors live until the last call.
    unsafe {
        assert_eq!(huitzil_destroy(local), 0);
        assert_eq!(huitzil_destroy(remote), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
    }
    let seen = log.lock().unwrap();
    for name in ["index.m3u8", "fmp4-video.m3u8", "fmp4-audio.m3u8"] {
        assert_eq!(seen.iter().filter(|p| *p == name).count(), 1);
    }
    assert!(seen.iter().any(|p| p == "fmp4-audio.m4s"));
    assert!(seen.iter().any(|p| p == "fmp4-video.m4s"));
}

#[test]
fn sound_gone() {
    let data = sound_files();
    let server = Server::new(None, move |r, w| {
        if path(r) == "fmp4-audio.m3u8" {
            return status(w, 410);
        }
        serve(&data, r, w)
    });
    let h = download(&url(&server), Default::default());
    // SAFETY: The download stays live during the wait and info lookup.
    unsafe {
        assert_eq!(huitzil_http_wait(h, 15000), HUITZIL_E_IO);
        assert_eq!(info(h).http_status, 410);
        assert_eq!(huitzil_http_destroy(h), 0);
    }
}
