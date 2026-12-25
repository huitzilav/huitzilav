// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
use huitzil_core::{IoError, Limits};
use huitzil_hls::{Error, FetchedPlaylist, load_media_playlist};

fn fetched(text: &str, uri: Option<&str>) -> FetchedPlaylist {
    FetchedPlaylist {
        bytes: text.as_bytes().to_vec(),
        effective_uri: uri.map(str::to_owned),
    }
}

#[test]
fn follow_unique_variant_with_imports_and_redirects() {
    let master = r#"#EXTM3U
#EXT-X-VERSION:bad
#EXT-X-DEFINE:NAME="part",VALUE="seg"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="main"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",NAME="alt",URI="audio"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="text",URI="subs"
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1,URI="frames"
#EXT-X-IMAGE-STREAM-INF:BANDWIDTH=1,URI="images"
#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO="a",SUBTITLES="s"
child
#EXT-X-STREAM-INF:BANDWIDTH=2
./child
"#;
    let child = r#"#EXTM3U
#EXT-X-VERSION:bad
#EXT-X-DEFINE:IMPORT="part"
#EXTINF:2,
{$part}.ts
"#;
    let mut calls = 0;
    let loaded = load_media_playlist("root", &Limits::default(), |uri| {
        calls += 1;
        Ok(match uri {
            "root" => fetched(master, Some("one/master")),
            "one/child" => fetched(child, Some("two/list")),
            _ => panic!(),
        })
    })
    .unwrap();
    assert_eq!(calls, 2);
    assert_eq!(loaded.playlist.segments[0].uri, "two/seg.ts");
    assert_eq!(loaded.imports.unwrap()["part"], "seg");
    assert_eq!(
        loaded
            .playlist
            .diagnostics
            .iter()
            .map(|d| d.rule)
            .collect::<Vec<_>>(),
        ["HLS-D02", "HLS-D25", "HLS-D02"]
    );
}

#[test]
fn reject_unsupported_masters() {
    let variant = "#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nchild\n";
    let mut calls = 0;
    let mut load = |tags: &str| {
        load_media_playlist("root", &Limits::default(), |_| {
            calls += 1;
            Ok(fetched(&format!("#EXTM3U\n{tags}"), None))
        })
    };
    assert!(matches!(
        load("#EXT-X-IMAGE-STREAM-INF:URI=\"x\""),
        Err(Error::InvalidPlaylist(_))
    ));
    assert!(matches!(
        load(&format!("{variant}#EXT-X-STREAM-INF:BANDWIDTH=2\nother")),
        Err(Error::Unsupported("several HLS variants"))
    ));
    assert!(matches!(
        load(&format!(
            "{variant}#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"main\",URI=\"audio\""
        )),
        Err(Error::Unsupported("HLS audio in a separate playlist"))
    ));
    assert!(matches!(load(variant), Err(Error::InvalidPlaylist(_))));
    assert_eq!(calls, 5);
}

#[test]
fn direct_media_and_fetch_errors() {
    let loaded = load_media_playlist("root", &Limits::default(), |_| {
        Ok(fetched("#EXTM3U\n#EXTINF:2,\ns", None))
    })
    .unwrap();
    assert!(loaded.imports.is_none());
    let Err(err) = load_media_playlist("root?private", &Limits::default(), |uri| {
        Err(IoError::Other(uri.into()))
    }) else {
        panic!()
    };
    assert!(!format!("{err:?}").contains("private"));
    assert!(matches!(
        load_media_playlist("root", &Limits::default(), |_| Err(IoError::Interrupted)),
        Err(Error::Io(IoError::Interrupted))
    ));
}
