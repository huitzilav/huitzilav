// SPDX-License-Identifier: MPL-2.0
use std::process::Command;

fn run(file: &str, args: &[&str], code: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
        .args(["--hidden", "--report"])
        .args(args)
        .arg(format!("../test-media/open/{file}.mkv"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn reject_audio_and_missing_tracks() {
    run("languages", &["--subtitle", "3"], 4);
    run("languages", &["--play", "subtitle 99"], 4);
}

#[test]
fn tracks_of_each_kind() {
    if cros_codecs::libva::Display::open().is_none() {
        eprintln!("Skipping subtitle playback because VA-API is unavailable");
        return;
    }
    let off = run("lines", &["--fast"], 0);
    assert!(
        off.contains("\"subtitle_codec\":null") && off.contains("\"subtitles_shown\":0,"),
        "{off}"
    );
    for (file, codec) in [("lines", "SubRip"), ("styled", "Ass"), ("signs", "HdmvPgs")] {
        let json = run(file, &["--fast", "--subtitle", "2"], 0);
        assert!(
            json.contains(&format!("\"subtitle_codec\":\"{codec}\"")),
            "{json}"
        );
        assert!(json.contains("\"subtitles_shown\":2,"), "{json}");
    }
}

/// The second line begins a moment before the keyframe that the skip lands at.
#[test]
fn skip_into_a_line() {
    if cros_codecs::libva::Display::open().is_none() {
        eprintln!("Skipping subtitle playback because VA-API is unavailable");
        return;
    }
    for file in ["lines", "styled", "signs"] {
        let play = ["--subtitle", "2", "--play", "go 1.8; pause 3; quit"];
        let json = run(file, &play, 0);
        assert!(json.contains("\"subtitles_shown\":1,"), "{json}");
    }
}

#[test]
fn switch_and_seek_while_paused() {
    if cros_codecs::libva::Display::open().is_none() {
        eprintln!("Skipping subtitle playback because VA-API is unavailable");
        return;
    }
    // The first pause is longer, for looking at the fonts of the system.
    let json = run(
        "lines",
        &[
            "--subtitle",
            "2",
            "--play",
            "go 0.3; pause 3; subtitle off; go 0.5; pause 0.4; subtitle 2; pause 0.4; go 0.3; pause 0.4",
        ],
        0,
    );
    assert!(json.contains("\"subtitles_shown\":3,"), "{json}");
    assert!(json.contains("\"subtitle_late_ms\":0.000"), "{json}");
}
