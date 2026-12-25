// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! Playlists that used to take unbounded memory or time (`HLS-D18`), found while working on the
//! fuzz targets in `fuzz/`.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use huitzil_core::Limits;
use huitzil_hls::{Error, Playlist, parse, parse_with_options, resolve_uri};

const URI: &str = "https://example.invalid/index.m3u8";

/// Runs `f` on another thread and fails if it takes over 10 s.
fn in_time<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(10))
        .expect("hang or panic")
}

fn parse_in_time(text: String) -> Result<Playlist, Error> {
    in_time(move || parse(text.as_bytes(), URI))
}

fn exceeded(result: Result<Playlist, Error>) -> &'static str {
    match result {
        Err(Error::LimitExceeded { what, .. }) => what,
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("limit not enforced"),
    }
}

/// Every line doubled the variable: 24 lines made 160 MB, and nothing stopped more lines.
#[test]
fn chained_defines_do_not_grow_past_the_line_limit() {
    let mut text = String::from("#EXTM3U\n#EXT-X-DEFINE:NAME=\"a\",VALUE=\"0123456789\"\n");
    for _ in 0..24 {
        text.push_str("#EXT-X-DEFINE:NAME=\"a\",VALUE=\"{$a}{$a}\"\n");
    }
    assert_eq!(exceeded(parse_in_time(text)), "hls_line_bytes");
}

#[test]
fn a_long_variable_in_many_segments_is_limited() {
    let long = "v".repeat(60_000);
    let text = format!(
        "#EXTM3U\n#EXT-X-DEFINE:NAME=\"a\",VALUE=\"{long}\"\n{}",
        "#EXTINF:1,\n{$a}\n".repeat(1_000)
    );
    assert_eq!(exceeded(parse_in_time(text)), "hls_expanded_bytes");
}

#[test]
fn a_long_map_uri_in_many_segments_is_shared_and_parses() {
    let long = "m".repeat(60_000);
    let text = format!(
        "#EXTM3U\n#EXT-X-MAP:URI=\"{long}\"\n{}",
        "#EXTINF:1,\ns\n".repeat(1_000)
    );
    let Playlist::Media(m) = parse_in_time(text).expect("shared map should parse") else {
        panic!("media playlist");
    };
    assert_eq!(m.segments.len(), 1_000);
    let first_map = m.segments[0].map.as_ref().expect("map");
    assert!(
        m.segments
            .iter()
            .all(|s| Arc::ptr_eq(s.map.as_ref().expect("map"), first_map))
    );
}

/// 24 h of 2 s segments with a 1 KB `EXT-X-MAP` URI parses with default limits and shares one `Arc`.
#[test]
fn day_long_playlist_with_1kb_map_shares_arc() {
    let query = "q".repeat(1_000);
    let text = format!(
        "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?{query}\"\n{}",
        "#EXTINF:2,\ns.m4s\n".repeat(43_200)
    );
    let Playlist::Media(m) = parse_in_time(text).expect("parse") else {
        panic!("media playlist");
    };
    assert_eq!(m.segments.len(), 43_200);
    let first_map = m.segments[0].map.as_ref().expect("map");
    assert!(
        m.segments
            .iter()
            .all(|s| Arc::ptr_eq(s.map.as_ref().expect("map"), first_map))
    );
}

/// 24 h of 2 s segments with both a 1 KB `EXT-X-MAP` URI and a 1 KB `EXT-X-KEY` URI shares one `Arc` each.
#[test]
fn day_long_playlist_with_1kb_map_and_key_shares_arcs() {
    let query = "q".repeat(1_000);
    let text = format!(
        "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?{query}\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin?{query}\"\n{}",
        "#EXTINF:2,\ns.m4s\n".repeat(43_200)
    );
    let Playlist::Media(m) = parse_in_time(text).expect("parse") else {
        panic!("media playlist");
    };
    assert_eq!(m.segments.len(), 43_200);
    let first_map = m.segments[0].map.as_ref().expect("map");
    let first_key = m.segments[0].key.as_ref().expect("key");
    assert!(m.segments.iter().all(|s| {
        Arc::ptr_eq(s.map.as_ref().expect("map"), first_map)
            && Arc::ptr_eq(s.key.as_ref().expect("key"), first_key)
    }));
}

/// Repeating `EXT-X-MAP` with the same value keeps one `Arc`; a different value allocates a new `Arc`.
#[test]
fn repeated_map_keeps_arc_and_changed_map_starts_new_arc() {
    let text = "\
#EXTM3U
#EXT-X-MAP:URI=\"init0.mp4\"
#EXTINF:2,
seg0.m4s
#EXT-X-MAP:URI=\"init0.mp4\"
#EXTINF:2,
seg1.m4s
#EXT-X-MAP:URI=\"init1.mp4\"
#EXTINF:2,
seg2.m4s
#EXT-X-ENDLIST
";
    let Playlist::Media(m) = parse(text.as_bytes(), URI).expect("parse") else {
        panic!("media playlist");
    };
    let map0 = m.segments[0].map.as_ref().expect("map0");
    let map1 = m.segments[1].map.as_ref().expect("map1");
    let map2 = m.segments[2].map.as_ref().expect("map2");
    assert!(Arc::ptr_eq(map0, map1));
    assert!(!Arc::ptr_eq(map0, map2));
    assert_ne!(map0, map2);
}

/// A 4 h 11 min playlist (5,020 × 3 s) with ~889-byte relative segment URIs parses with default
/// 16 MiB limit and fails when the old 4 MiB limit is set explicitly.
#[test]
fn long_query_string_playlist_parses_at_default_limit_and_fails_at_4mib() {
    let params: String = (0..24)
        .map(|k| format!("param{k:02}=value_{k:02}_0123456789abcdef0123456"))
        .collect::<Vec<_>>()
        .join("&");
    let mut text = String::with_capacity(5_020 * 930);
    text.push_str("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n");
    for i in 0..5_020 {
        text.push_str("#EXTINF:3.000000, nodesc\n");
        text.push_str(&format!("hls1/main/{i}.ts?{params}\n"));
    }
    text.push_str("#EXT-X-ENDLIST\n");
    assert!(text.len() > 4 * 1024 * 1024);

    let Playlist::Media(m) = parse(text.as_bytes(), URI).expect("default 16 MiB limit should pass")
    else {
        panic!("media playlist");
    };
    assert_eq!(m.segments.len(), 5_020);

    let old_limits = Limits {
        max_hls_playlist_bytes: 4 * 1024 * 1024,
        ..Limits::default()
    };
    let err = parse_with_options(text.as_bytes(), URI, None, &old_limits).unwrap_err();
    assert!(matches!(
        err,
        Error::LimitExceeded {
            what: "hls_playlist_bytes",
            ..
        }
    ));
}

/// A ~60 KB playlist base URL with many relative segments exceeds `max_hls_expanded_bytes`, while
/// the same segments with a short base URL parse.
#[test]
fn long_base_uri_with_many_relative_segments_is_limited() {
    let long_dir = "d".repeat(60_000);
    let long_base = format!("https://example.invalid/{long_dir}/index.m3u8");
    let text = format!("#EXTM3U\n{}", "#EXTINF:2,\ns.ts\n".repeat(1_000));

    let err = parse(text.as_bytes(), &long_base).unwrap_err();
    assert!(matches!(
        err,
        Error::LimitExceeded {
            what: "hls_expanded_bytes",
            ..
        }
    ));

    let Playlist::Media(m) = parse(text.as_bytes(), URI).expect("short base should parse") else {
        panic!("media playlist");
    };
    assert_eq!(m.segments.len(), 1_000);
}

/// Removing dot segments was quadratic in the length of the reference.
#[test]
fn many_dot_segments_take_linear_time() {
    let reference = format!("a{}", "/./a".repeat(1_000_000));
    let resolved = in_time(move || resolve_uri(URI, &reference));
    assert_eq!(
        resolved.len(),
        "https://example.invalid/a".len() + 2_000_000
    );
}
