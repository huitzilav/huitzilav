// SPDX-License-Identifier: MPL-2.0
//! HLS-D52 through the C interface: sound that lies far behind the pictures of a segment.
use super::*;
#[path = "../../../../huitzil-hls/tests/support/far_sound.rs"]
mod far_sound;
use far_sound::{Gate, far_sound};

const GAP: usize = 600 << 10;

fn far() -> Files {
    let mut all = files("fmp4_vod");
    for (_, bytes) in all.iter_mut().filter(|(name, _)| name.ends_with(".m4s")) {
        *bytes = far_sound(bytes, GAP).0;
    }
    all
}
/// Track, time and contents of each packet, by track.
fn packets(f: *mut Handle, most: usize) -> [Vec<(i64, Vec<u8>)>; 2] {
    let mut all = [Vec::new(), Vec::new()];
    let mut p = packet();
    // SAFETY: The film is alive, and what a packet lends is copied before it goes back.
    unsafe {
        for _ in 0..most {
            match huitzil_read_packet(f, &mut p) {
                0 => {}
                1 => break,
                e => panic!("{e}"),
            }
            let data = std::slice::from_raw_parts(p.data.cast::<u8>(), p.size as usize);
            all[p.track as usize].push((p.pts, data.to_vec()));
            assert_eq!(huitzil_packet_free(f, &mut p), 0);
        }
    }
    all
}
fn close(f: *mut Handle, h: *mut Http) {
    // SAFETY: One owner, released in order.
    unsafe {
        assert_eq!(huitzil_destroy(f), 0);
        assert_eq!(huitzil_http_destroy(h), 0);
    }
}

/// The sound of the first segment is held back. A player gets it all the same.
#[test]
fn sound_comes_while_the_segment_does_not() {
    let (_, sound) = far_sound(&files("fmp4_vod")["seg0.m4s"], GAP);
    let gate = Arc::new(Gate::default());
    let (data, holding) = (far(), gate.clone());
    let logins = Arc::new(Mutex::new(Vec::new()));
    let seen = logins.clone();
    let server = Server::new(None, move |r, out| {
        seen.lock().unwrap().push(r.contains("x-session: renewed"));
        let bytes = &data[path(r)];
        if path(r) == "seg0.m4s" && !r.contains("range:") {
            return holding.answer(bytes, &sound, out);
        }
        range(r, bytes, out)
    });
    let login = HttpRequest {
        headers: &header(),
        header_count: 1,
        ..Default::default()
    };
    let h = download(&url(&server), login);
    let f = film(h);
    let started = Instant::now();
    // The film has 30 pictures and 88 sound packets in that segment.
    let first = packets(f, 100);
    assert!(started.elapsed() < TIMEOUT / 3, "{:?}", started.elapsed());
    assert!(first[0].len() > 20 && first[1].len() > 60);
    gate.open();
    let rest = packets(f, usize::MAX);
    close(f, h);
    let all = far();
    let other = reference(&all, &config());
    let expected = packets(other, usize::MAX);
    for (n, track) in first.into_iter().zip(rest).enumerate() {
        assert!([track.0, track.1].concat() == expected[n], "track {n}");
    }
    assert!(logins.lock().unwrap().iter().all(|&login| login));
    // SAFETY: One owner.
    unsafe { assert_eq!(huitzil_destroy(other), 0) };
}

/// A server that answers in another way does so once, and the film is the same.
#[test]
fn a_server_without_ranges_is_asked_once() {
    for status in [200, 403, 404, 416, 429, 501, 503] {
        asked_once(status);
    }
}
fn asked_once(status: u16) {
    let data = far();
    let asked = Arc::new(Mutex::new(0));
    let count = asked.clone();
    let server = Server::new(None, move |r, out| {
        let bytes = &data[path(r)];
        if r.contains("range:") {
            *count.lock().unwrap() += 1;
            if status != 200 {
                return write!(out, "HTTP/1.1 {status} No\r\nContent-Length: 0\r\n\r\n");
            }
        }
        write!(
            out,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )?;
        out.write_all(bytes)
    });
    let h = download(&url(&server), Default::default());
    let f = film(h);
    let all = far();
    let other = reference(&all, &config());
    for to in [None, Some(4_000_000), Some(0), Some(2_500_000)] {
        if let Some(to) = to {
            for film in [f, other] {
                // SAFETY: Both films are alive.
                unsafe { assert_eq!(huitzil_seek(film, to, 0, &mut 0), 0) };
            }
        }
        assert!(
            packets(f, usize::MAX) == packets(other, usize::MAX),
            "{status} {to:?}"
        );
    }
    assert_eq!(*asked.lock().unwrap(), 1, "{status}");
    close(f, h);
    // SAFETY: One owner.
    unsafe { assert_eq!(huitzil_destroy(other), 0) };
}
