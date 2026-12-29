// SPDX-License-Identifier: MPL-2.0
//! Sound in a playlist of its own (CAPI-D48).
use super::{auth::redirect, *};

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

/// The same film with a file for each segment, named `video-3` or `audio-init`.
fn sound_in_files() -> Files {
    let mut data = sound_files();
    for kind in ["video", "audio"] {
        let list = String::from_utf8(data.remove(&format!("fmp4-{kind}.m3u8")).unwrap()).unwrap();
        let bytes = data.remove(&format!("fmp4-{kind}.m4s")).unwrap();
        let mut cut = |name: &str, range: &str| {
            let (len, at) = range.split_once('@').unwrap();
            let (len, at): (usize, usize) = (len.parse().unwrap(), at.parse().unwrap());
            data.insert(name.into(), bytes[at..at + len].to_vec());
        };
        let (mut out, mut segments) = (String::new(), 0);
        for line in list.lines() {
            if let Some((_, range)) = line.split_once(",BYTERANGE=") {
                cut(&format!("{kind}-init"), range.trim_matches('"'));
                out += &format!("#EXT-X-MAP:URI=\"{kind}-init\"\n");
            } else if let Some(range) = line.strip_prefix("#EXT-X-BYTERANGE:") {
                cut(&format!("{kind}-{segments}"), range);
                out += &format!("{kind}-{segments}\n");
                segments += 1;
            } else if line.starts_with('#') {
                out += &format!("{line}\n");
            }
        }
        data.insert(format!("fmp4-{kind}.m3u8"), out.into_bytes());
    }
    data
}

/// The segments announced after opening are still on their way. The new sound must not wait for them,
/// or it would be asked for only after the new picture has come.
#[test]
fn sound_of_a_quick_skip_is_asked_for_with_the_picture() {
    let data = sound_in_files();
    let (asked, sound) = mpsc::channel();
    let (asked, sound) = (Mutex::new(asked), Mutex::new(sound));
    let held = Arc::new(AtomicBool::new(true));
    let alone = Arc::new(AtomicBool::new(false));
    let (hold, late) = (held.clone(), alone.clone());
    let server = Server::new(None, move |r, w| {
        match path(r) {
            "video-1" | "audio-1" => {
                while hold.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            "audio-13" => asked.lock().unwrap().send(()).unwrap(),
            "video-20" if sound.lock().unwrap().recv_timeout(TIMEOUT / 3).is_err() => {
                late.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
        serve(&data, r, w)
    });
    let h = download(&url(&server), Default::default());
    let f = film(h);
    let mut landed = 0;
    // SAFETY: All handles are live. The server lets go before it is dropped.
    unsafe {
        assert_eq!(huitzil_seek(f, 20_500_000, 0, &mut landed), 0);
        held.store(false, Ordering::SeqCst);
        assert_eq!(huitzil_destroy(f), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
    }
    assert!(!alone.load(Ordering::SeqCst));
}
