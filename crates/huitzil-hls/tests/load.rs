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

#[test]
fn sound_selection() {
    use huitzil_hls::{PlaylistFetcher, load_with_sound};
    struct Host(String, Vec<String>);
    impl PlaylistFetcher for Host {
        fn upcoming_sound(&mut self, uri: &str) {
            self.1.push(format!("hint {uri}"))
        }
        fn fetch(&mut self, uri: &str, sound: bool) -> Result<FetchedPlaylist, IoError> {
            self.1.push(uri.into());
            if uri == "root" {
                return Ok(fetched(&self.0, Some("a/master")));
            }
            assert_eq!(sound, uri != "a/video");
            Ok(fetched(
                "#EXTM3U\n#EXT-X-VERSION:bad\n#EXT-X-MEDIA-SEQUENCE:2\n#EXT-X-DEFINE:IMPORT=\"x\"\n#EXTINF:1,\n{$x}",
                Some(if sound { "s/list" } else { "v/list" }),
            ))
        }
    }
    for (tag, want) in [
        (",DEFAULT=YES,URI=\"three\"", Some("three")),
        (",AUTOSELECT=YES,URI=\"three\"", Some("two")),
        (",DEFAULT=YES", None),
        (",DEFAULT=YES,URI=\"./video\"", None),
        ("", Some("one")),
        ("unknown", None),
    ] {
        let mut master = String::from(
            "#EXTM3U\n#EXT-X-START:TIME-OFFSET=-1\n#EXT-X-DEFINE:NAME=\"x\",VALUE=\"seg\"\n",
        );
        if tag != "unknown" {
            for suffix in [
                ",URI=\"one\"",
                if tag.is_empty() {
                    ""
                } else {
                    ",AUTOSELECT=YES,URI=\"two\""
                },
                tag,
            ] {
                master +=
                    &format!("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"main\"{suffix}\n");
            }
        }
        master += "#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nvideo\n#EXT-X-STREAM-INF:BANDWIDTH=2,AUDIO=\"b\"\nvideo\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"other\",URI=\"unused\"";
        let mut host = Host(master, vec![]);
        let (main, sound) = load_with_sound("root", &Limits::default(), &mut host).unwrap();
        assert_eq!(main.playlist.segments[0].uri, "v/seg");
        assert_eq!(
            main.playlist.diagnostics.len(),
            1 + usize::from(want.is_some())
        );
        if let Some(want) = want {
            let sound = sound.unwrap();
            assert_eq!(sound.playlist.segments[0].uri, "s/seg");
            assert_eq!(sound.playlist.start, main.playlist.start);
            assert_eq!(
                host.1,
                [
                    "root",
                    &format!("hint a/{want}"),
                    "a/video",
                    &format!("a/{want}")
                ]
            );
        } else {
            assert!(sound.is_none());
            assert_eq!(host.1, ["root", "a/video"]);
        }
    }
}
