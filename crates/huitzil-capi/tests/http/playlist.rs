// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::{
    collections::HashMap,
    io::{self, Write},
};
type Files = HashMap<String, Vec<u8>>;
fn files(name: &str) -> Files {
    std::fs::read_dir(format!("../huitzil-hls/tests/fixtures/{name}"))
        .unwrap()
        .map(|f| {
            let f = f.unwrap();
            (
                f.file_name().into_string().unwrap(),
                std::fs::read(f.path()).unwrap(),
            )
        })
        .collect()
}
fn path(req: &str) -> &str {
    req.split_whitespace()
        .nth(1)
        .unwrap()
        .trim_start_matches('/')
        .split('?')
        .next()
        .unwrap()
}
fn status(out: &mut dyn Write, n: u16) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {n} Answer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}
fn serve(data: &Files, req: &str, out: &mut dyn Write) -> io::Result<()> {
    match data.get(path(req)) {
        Some(bytes) => range(req, bytes, out),
        None => status(out, 404),
    }
}
fn url(s: &Server) -> String {
    s.url.replace("/file", "/index.m3u8")
}

fn reference(data: &Files, cfg: &Config) -> *mut Handle {
    reference_flags(data, cfg, 0, 0)
}
fn reference_flags(data: &Files, cfg: &Config, flags: u32, expected: i32) -> *mut Handle {
    extern "C" fn open(p: Ptr, req: *const HlsRequest, out: *mut HlsStream) -> i32 {
        // SAFETY: The fixture map outlives the handle. Each stream borrows a
        // subslice from it and owns just its slice descriptor until close.
        unsafe {
            let req = &*req;
            let name = CStr::from_ptr(req.uri).to_str().unwrap();
            if req.list != u32::from(name.starts_with("fmp4-audio")) {
                return -1;
            }
            let bytes = &(&*p.cast::<Files>())[name];
            let bytes = &bytes[req.offset as usize..];
            let bytes = &bytes[..bytes.len().min(req.len as usize)];
            (*out).size = bytes.len() as _;
            (*out).opaque = Box::into_raw(Box::new(bytes)).cast();
        }
        0
    }
    extern "C" fn read(_: Ptr, p: Ptr, off: u64, dst: *mut u8, len: u64) -> i64 {
        // SAFETY: open supplied a live slice and the destination holds len bytes.
        unsafe {
            let bytes = (&*p.cast::<&[u8]>())
                .get(off as usize..)
                .unwrap_or_default();
            let n = bytes.len().min(len as usize);
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n);
            n as i64
        }
    }
    extern "C" fn close(_: Ptr, p: Ptr) {
        // SAFETY: Each successful open transfers one boxed descriptor.
        drop(unsafe { Box::from_raw(p.cast::<&[u8]>()) });
    }
    let io = HlsIo {
        flags,
        struct_size: size_of::<HlsIo>() as _,
        opaque: ptr::from_ref(data).cast_mut().cast(),
        open: Some(open),
        read_at: Some(read),
        close: Some(close),
        ..Default::default()
    };
    let mut film = null_mut();
    // SAFETY: All callers keep data live and immutable until film destruction.
    unsafe {
        assert_eq!(
            huitzil_open_hls(c"index.m3u8".as_ptr(), &io, null(), cfg, &mut film),
            expected
        );
    }
    film
}
fn config() -> Config {
    Config {
        struct_size: size_of::<Config>() as _,
        format: HUITZIL_FORMAT_HLS,
        ..Default::default()
    }
}

#[test]
fn vod_packets_and_seeks() {
    for name in ["ts_vod", "fmp4_vod", "byterange", "discontinuity"] {
        let data = files(name);
        let remote = data.clone();
        let server = Server::new(None, move |r, w| serve(&remote, r, w));
        let h = download(&url(&server), HttpRequest::default());
        for flags in [0, HUITZIL_START_HINT | HUITZIL_SEEK_TOLERANCE] {
            let cfg = Config {
                flags,
                start_time_us: 2_500_000,
                seek_tolerance_us: 1_000_000,
                ..config()
            };
            let local = reference(&data, &cfg);
            let mut remote = null_mut();
            // SAFETY: Keep both media sources alive through all calls.
            unsafe {
                assert_eq!(huitzil_open_http(h, null(), &cfg, &mut remote), 0);
                let mut i = HlsInfo {
                    struct_size: size_of::<HlsInfo>() as _,
                    ..Default::default()
                };
                assert_eq!(huitzil_hls_get_info(remote, &mut i), 0);
                assert!(i.segment_count >= 2);
                playback::compare(&[local, remote]);
                let mut times = [0; 2];
                for (f, t) in [local, remote].into_iter().zip(&mut times) {
                    assert_eq!(huitzil_hls_set_seek_tolerance(f, 0), 0);
                    assert_eq!(huitzil_seek(f, 1_500_000, 0, t), 0);
                }
                assert_eq!(times[0], times[1]);
                playback::compare(&[local, remote]);
                for f in [local, remote] {
                    assert_eq!(huitzil_destroy(f), 0);
                }
            }
        }
        // SAFETY: All views have been released.
        unsafe {
            assert_eq!(huitzil_http_destroy(h), 0);
        }
    }
}

#[test]
fn recognition_and_lifetime() {
    for (suffix, format, chunked) in [
        ("/file", HUITZIL_FORMAT_HLS, false),
        ("/list.M3U8?x=1", 0, false),
        ("/file", 0, false),
        ("/file", 0, true),
    ] {
        let data = files("ts_vod");
        let server = Server::new(None, move |r, w| {
            if path(r).ends_with(".ts") {
                return serve(&data, r, w);
            }
            let list = &data["index.m3u8"];
            if chunked {
                write!(
                    w,
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                    list.len()
                )?;
                w.write_all(list)?;
                w.write_all(b"\r\n0\r\n\r\n")
            } else {
                range(r, list, w)
            }
        });
        let h = download(
            &server.url.replace("/file", suffix),
            HttpRequest {
                format,
                ..Default::default()
            },
        );
        // SAFETY: Each live film owns a view even after download destruction.
        unsafe {
            assert_eq!(huitzil_http_wait(h, 15000), 0);
            assert_eq!(info(h).size, u64::MAX);
            assert_eq!(
                huitzil_http_read_at(h.cast(), 0, &mut 0, 1),
                i64::from(HUITZIL_E_UNSUPPORTED)
            );
            assert_eq!(huitzil_http_resident(h.cast(), 0, 1), 0);
            let cfg = Config {
                format: HUITZIL_FORMAT_MKV,
                ..config()
            };
            assert_eq!(
                huitzil_open_http(h, null(), &cfg, &mut null_mut()),
                HUITZIL_E_ARG
            );
            let a = film(h);
            let b = film(h);
            assert_eq!(huitzil_http_set_buffer(h, 4096), 0);
            assert_eq!(huitzil_http_destroy(h), 0);
            playback::compare(&[a, b]);
            for f in [a, b] {
                assert_eq!(huitzil_destroy(f), 0);
            }
        }
    }
}

#[test]
fn playlist_errors() {
    let mut large = b"#EXTM3U\n".to_vec();
    large.resize(16 * 1024 * 1024 + 1, b' ');
    for (bytes, error) in [
        (large, HUITZIL_E_LIMIT),
        (b"not a list".to_vec(), HUITZIL_E_DATA),
        (
            files("encrypted").remove("index.m3u8").unwrap(),
            HUITZIL_E_UNSUPPORTED,
        ),
        (
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=10\na\n#EXT-X-STREAM-INF:BANDWIDTH=20\nb\n"
                .to_vec(),
            HUITZIL_E_UNSUPPORTED,
        ),
    ] {
        let s = Server::new(None, move |r, w| range(r, &bytes, w));
        let h = download(&url(&s), Default::default());
        // SAFETY: No film is returned on failure.
        unsafe {
            assert_eq!(huitzil_http_wait(h, 15000), error);
            assert_eq!(huitzil_open_http(h, null(), null(), &mut null_mut()), error);
            let i = info(h);
            assert_eq!(
                (i.state, i.error, i.http_status),
                (HUITZIL_HTTP_FAILED, 0, 0)
            );
            assert_eq!(huitzil_http_destroy(h), 0);
        }
    }
}

#[test]
fn once_per_part_and_parallel_init() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let data = files("fmp4_vod");
    let (tx, rx) = mpsc::channel();
    let rx = Mutex::new(rx);
    let server = Server::new(None, move |r, w| {
        log.lock().unwrap().push(path(r).to_owned());
        match path(r) {
            "init.mp4" => rx.lock().unwrap().recv_timeout(TIMEOUT).unwrap(),
            "seg0.m4s" => tx.send(()).unwrap(),
            _ => {}
        }
        serve(&data, r, w)
    });
    let h = download(&url(&server), Default::default());
    let f = film(h);
    playback::compare(&[f]);
    let mut seen = requests.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        ["index.m3u8", "init.mp4", "seg0.m4s", "seg1.m4s", "seg2.m4s"]
    );
    assert_eq!(info(h).requests, 5);
    // SAFETY: One owner, released in order.
    unsafe {
        huitzil_destroy(f);
        huitzil_http_destroy(h);
    }
}

#[path = "playlist/auth.rs"]
mod auth;
#[path = "playlist/beside.rs"]
mod beside;
#[path = "playlist/recovery.rs"]
mod recovery;
#[path = "playlist/sound.rs"]
mod sound;
#[path = "playlist/turn.rs"]
mod turn;

#[path = "playlist/live.rs"]
mod live;
