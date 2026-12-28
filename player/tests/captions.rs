// SPDX-License-Identifier: MPL-2.0
use std::process::Command;

fn play(file: &str, args: &[&str], code: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
        .args(["--hidden", "--report"])
        .args(args)
        .arg(file)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn wrong_choice() {
    play(
        "../test-media/open/languages.mkv",
        &["--subtitle", "cc1"],
        4,
    );
    play("tests/fixtures/vp9.mkv", &["--subtitle", "cc3"], 4);
    play(
        "../test-media/open/avc.mkv",
        &["--no-picture", "--subtitle", "cc2"],
        4,
    );
}

#[test]
fn both_fields() {
    if cros_codecs::libva::Display::open().is_none() {
        eprintln!("Skipping caption playback because VA-API is unavailable");
        return;
    }
    for file in [
        "captions.mkv",
        "captions.mp4",
        "captions.ts",
        "captions-hevc.mkv",
    ] {
        for (channel, count) in [("cc1", 3), ("cc3", 1)] {
            let json = play(
                &format!("../test-media/open/{file}"),
                &["--fast", "--subtitle", channel],
                0,
            );
            assert!(
                json.contains(r#""captions":["CC1","CC3"]"#),
                "{file} {json}"
            );
            assert!(json.contains(r#""subtitle_codec":"Cea608""#), "{json}");
            assert!(
                json.contains(&format!("\"subtitles_shown\":{count},")),
                "{file} {json}"
            );
        }
    }
}

#[test]
fn a_track_of_its_own() {
    if cros_codecs::libva::Display::open().is_none() {
        return;
    }
    let json = play(
        "../test-media/open/captions.mov",
        &["--fast", "--subtitle", "2"],
        0,
    );
    assert!(
        json.contains(r#""subtitle_codec":"Cea608""#) && json.contains(r#""subtitles_shown":4,"#),
        "{json}"
    );
}

#[test]
fn cycle_and_seek() {
    if cros_codecs::libva::Display::open().is_none() {
        return;
    }
    let file = "../test-media/open/captions.mkv";
    let json = play(
        file,
        &[
            "--play",
            "wait 0.2; subtitle next; go 0.8; pause 2; subtitle next; pause 2; subtitle next; pause 0.1",
        ],
        0,
    );
    assert!(
        json.contains(r#""subtitle_codec":null"#) && json.contains(r#""subtitles_shown":2,"#),
        "{json}"
    );
    let json = play(file, &["--play", "subtitle cc3; go 0.8; pause 2"], 0);
    assert!(json.contains(r#""subtitles_shown":1,"#), "{json}");
}

#[test]
fn playlist_names() {
    if cros_codecs::libva::Display::open().is_none() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("caption-groups-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::copy("../test-media/open/captions.ts", dir.join("clip.ts")).unwrap();
    std::fs::write(
        dir.join("video.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nclip.ts\n#EXT-X-ENDLIST\n",
    )
    .unwrap();
    std::fs::write(dir.join("master.m3u8"),concat!("#EXTM3U\n",
        "#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"other\",NAME=\"Unused\",INSTREAM-ID=\"CC1\"\n",
        "#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"shown\",NAME=\"One\tTwo\",LANGUAGE=\"en\",INSTREAM-ID=\"CC1\"\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=100000,CLOSED-CAPTIONS=\"shown\"\nvideo.m3u8\n")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
        .args(["--hidden", "--fast", "--report"])
        .arg(dir.join("master.m3u8"))
        .output()
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(out.status.success(), "{out:?}");
    let notes = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        notes.matches(r#"CC1: "One\tTwo" "en""#).count(),
        1,
        "{notes}"
    );
    assert!(!notes.contains("Unused"));
}
