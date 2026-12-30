// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::fmt::Write;

fn snapshot(p: &MediaPlaylist, first: usize, end: usize, rolling: bool) -> Vec<u8> {
    let mut out = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{}\n",
        p.target_duration,
        first + 100
    );
    if !rolling {
        out.push_str("#EXT-X-PLAYLIST-TYPE:EVENT\n")
    }
    if let Some(map) = &p.segments[0].map {
        let (start, len) = map.byte_range.unwrap();
        writeln!(
            out,
            "#EXT-X-MAP:URI=\"{}\",BYTERANGE=\"{len}@{start}\"",
            map.uri
        )
        .unwrap();
    }
    for s in &p.segments[first..end] {
        let (start, len) = s.byte_range.unwrap();
        writeln!(
            out,
            "#EXTINF:{},\n#EXT-X-BYTERANGE:{len}@{start}\n{}",
            s.duration_secs, s.uri
        )
        .unwrap();
    }
    if end == p.segments.len() {
        out.push_str("#EXT-X-ENDLIST\n")
    }
    out.into_bytes()
}
fn media(bytes: Vec<u8>) -> MediaPlaylist {
    let Playlist::Media(p) = parse(&bytes, "list").unwrap() else {
        panic!()
    };
    p
}
fn update(server: &Server, p: &MediaPlaylist, first: usize, end: usize, rolling: bool) {
    server.0.borrow_mut().next = Some(snapshot(p, first, end, rolling));
}
fn drain(d: &mut Reader) -> Error {
    loop {
        match d.read_packet() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("unexpected EOF"),
            Err(e) => return e,
        }
    }
}

#[test]
fn sound_growth() {
    for fmt in FORMATS {
        for stall_sound in [true, false] {
            let v = Server::default();
            let a = Server::default();
            let video = list(fmt, "video");
            let audio = list(fmt, "audio");
            let mut d = open(
                &v,
                &a,
                media(snapshot(&video, 0, 6, false)),
                media(snapshot(&audio, 0, 4, false)),
                None,
            )
            .unwrap();
            let mut got = Packets::default();
            if stall_sound {
                update(&v, &video, 0, 40, false)
            } else {
                update(&a, &audio, 0, 27, false)
            }
            loop {
                match d.read_packet() {
                    Ok(Some(p)) => {
                        assert!(
                            time(&d, &p)
                                <= d.window().newest_us
                                    + if stall_sound { 2_000_000 } else { 1_000_000 }
                        );
                        got.push(&d, p);
                    }
                    Err(Error::NotReady) => break,
                    _ => panic!("expected a wait"),
                }
            }
            assert!(!d.is_ended());
            if stall_sound {
                update(&a, &audio, 0, 27, false)
            } else {
                update(&v, &video, 0, 40, false)
            }
            assert!(d.refresh().unwrap());
            assert!(d.is_ended());
            while let Some(p) = d.read_packet().unwrap() {
                got.push(&d, p)
            }
            let expected = Packets::read(&mut reference(fmt, None));
            // A stalled list may catch up out of order.
            for (actual, want) in got.data.iter().zip(expected.data) {
                assert!(*actual == want)
            }
        }
    }
}

// HLS-D44. Reading is much faster than playback, so each packet of one list must not ask a server
// for the other. An answer without a request costs nothing, so it stays as prompt as it was.
#[test]
fn list_without_news_is_asked_for_at_intervals() {
    for (fmt, stall_sound) in FORMATS.into_iter().flat_map(|f| [(f, true), (f, false)]) {
        for sent in [true, false] {
            let v = Server::default();
            let a = Server::default();
            let video = list(fmt, "video");
            let audio = list(fmt, "audio");
            let mut d = open(
                &v,
                &a,
                media(snapshot(&video, 0, 6, false)),
                media(snapshot(&audio, 0, 4, false)),
                None,
            )
            .unwrap();
            let (stalled, old, whole) = if stall_sound {
                update(&v, &video, 0, 40, false);
                (
                    &a,
                    snapshot(&audio, 0, 4, false),
                    snapshot(&audio, 0, 27, false),
                )
            } else {
                update(&a, &audio, 0, 27, false);
                (
                    &v,
                    snapshot(&video, 0, 6, false),
                    snapshot(&video, 0, 40, false),
                )
            };
            if sent {
                stalled.0.borrow_mut().current = Some(old)
            }
            let half = if stall_sound { 1_000_000 } else { 500_000 };
            let mut packets = 0;
            let mut last = (0, i64::MIN);
            while let Ok(p) = d.read_packet() {
                let now = (stalled.0.borrow().reloads, time(&d, &p.unwrap()));
                if now.0 > 0 {
                    packets += 1
                }
                if now.0 > last.0 {
                    if sent {
                        assert!(now.0 == last.0 + 1 && now.1.saturating_sub(last.1) >= half);
                    }
                    last = now
                }
            }
            let asked = stalled.0.borrow().reloads;
            assert!(asked > 0 && packets > 3);
            assert_eq!(asked < packets, sent);
            // The host has waited after each of these, so each of them asks.
            for n in 1..=3 {
                assert!(matches!(d.read_packet(), Err(Error::NotReady)));
                assert_eq!(stalled.0.borrow().reloads, asked + n);
            }
            stalled.0.borrow_mut().current = Some(whole);
            while d.read_packet().unwrap().is_some() {}
        }
    }
}

#[test]
fn sound_rolling() {
    // After a pause only the list that is read first has been asked for again.
    for (fmt, both) in FORMATS.into_iter().flat_map(|f| [(f, true), (f, false)]) {
        let v = Server::default();
        let a = Server::default();
        let video = list(fmt, "video");
        let audio = list(fmt, "audio");
        let mut d = open(
            &v,
            &a,
            media(snapshot(&video, 3, 10, true)),
            media(snapshot(&audio, 3, 7, true)),
            None,
        )
        .unwrap();
        let w = d.window();
        assert!(w.rolling && w.oldest_us > d.start_us());
        update(&v, &video, 22, 30, true);
        update(&a, &audio, 15, 20, true);
        if both {
            assert!(d.refresh().unwrap());
        }
        assert!(matches!(drain(&mut d), Error::BehindWindow));
        assert!(matches!(d.read_packet(), Err(Error::BehindWindow)));
        let w = d.window();
        assert!(w.oldest_us <= w.live_us && w.live_us < w.newest_us);
        d.seek(w.live_us).unwrap();
        assert!(d.read_packet().unwrap().is_some());
    }
}
#[test]
fn sound_late_seek() {
    for fmt in FORMATS {
        let v = Server::default();
        let a = Server::default();
        let video = list(fmt, "video");
        let audio = list(fmt, "audio");
        let initial = || media(snapshot(&audio, 0, 4, false));
        assert!(matches!(
            open(&v, &a, video.clone(), initial(), Some(10_000_000)),
            Err(Error::NotReady)
        ));
        let mut d = open(&v, &a, video, initial(), None).unwrap();
        let target = d.start_us() + 10_000_000;
        d.seek(target).unwrap();
        assert!(matches!(d.read_packet(), Err(Error::NotReady)));
        update(&a, &audio, 0, 27, false);
        let got = Packets::read(&mut d);
        let mut r = pair(fmt, None);
        r.seek(target).unwrap();
        got.compare(&Packets::read(&mut r));
    }
}
#[test]
fn sound_reload_errors() {
    for fmt in FORMATS {
        let a = Server::default();
        let audio = list(fmt, "audio");
        let mut d = open(
            &Server::default(),
            &a,
            list(fmt, "video"),
            media(snapshot(&audio, 0, 5, false)),
            None,
        )
        .unwrap();
        a.0.borrow_mut().next =
            Some(b"#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key\"\n#EXTINF:1,\nx".to_vec());
        assert!(matches!(d.refresh(), Err(Error::Unsupported(_))));
        for i in 0..3 {
            update(&a, &audio, 0, 4, false);
            assert_eq!(matches!(d.refresh(), Err(Error::Restarted)), i == 2);
        }
    }
}
