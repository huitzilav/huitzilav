// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::io::Write;
use std::process::{Command, Stdio};

fn player() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_huitzil-player"));
    cmd.args(["--hidden", "--report", "--no-picture"]);
    cmd
}

fn report(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let mut json = Command::new("python3")
        .args([
            "-c",
            "import json,sys; assert isinstance(json.load(sys.stdin),dict)",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    json.stdin
        .take()
        .unwrap()
        .write_all(&output.stdout)
        .unwrap();
    assert!(json.wait().unwrap().success());
    String::from_utf8(output.stdout).unwrap()
}

fn number(json: &str, key: &str) -> f64 {
    json.split_once(&format!("\"{key}\":"))
        .unwrap()
        .1
        .split([',', '}'])
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn fast_decode() {
    let json = report(player().args(["--fast", "../test-media/open/pcm.wav"]));
    assert!((number(&json, "played_seconds") - 0.32).abs() < 0.001);
    assert_eq!(number(&json, "damaged_packets"), 0.);
}

#[test]
fn errors_do_not_echo_input() {
    for (name, code) in [
        ("--invalid", 1),
        ("missing-file", 2),
        ("../test-media/open/lines.mkv", 4),
        ("../test-media/open/dts.mkv", 4),
    ] {
        let out = player()
            .args(["-H", "Private: secret", name])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code));
        for stream in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(name) && !text.contains("secret"));
        }
        if name.ends_with("dts.mkv") {
            assert!(String::from_utf8_lossy(&out.stderr).contains("Dts"))
        }
    }
}

#[test]
fn audio_formats() {
    for file in [
        "avc.mp4",
        "avc.ts",
        "tone.opus",
        "tone.flac",
        "vorbis.ogg",
        "pcm24.wav",
    ] {
        let json = report(player().args(["--fast", &format!("../test-media/open/{file}")]));
        assert!(number(&json, "played_seconds") > 0.2, "{file}: {json}");
        assert_eq!(number(&json, "damaged_packets"), 0., "{file}: {json}");
    }
}

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new(name: &str, data: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("huitzil-{}-{name}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn damaged_frame_is_concealed() {
    let mut data = *include_bytes!("../../crates/huitzil-audio/tests/fixtures/1-24.mkv");
    let clean =
        report(player().args(["--fast", "../crates/huitzil-audio/tests/fixtures/1-24.mkv"]));
    // Break the second FLAC frame's sync word, leaving its block intact.
    assert_eq!(data[1300..1302], [255, 248]);
    data[1300] = 0;
    let file = Fixture::new("broken.mkv", &data);
    let json = report(player().arg("--fast").arg(&file.0));
    assert_eq!(number(&json, "damaged_packets"), 1.);
    assert!(
        (number(&json, "played_seconds") - number(&clean, "played_seconds")).abs() < 0.001,
        "{json}"
    );
}

#[test]
fn gap_follows_packet_time() {
    let mut data = *include_bytes!("../../crates/huitzil-audio/tests/fixtures/1-24.mkv");
    // Move the last block forward by 256 ms.
    assert_eq!(data[2098..2100], [0, 24]);
    data[2098] = 1;
    let file = Fixture::new("gap.mkv", &data);
    let json = report(player().arg(&file.0));
    assert_eq!(number(&json, "jumps"), 1.);
    assert!(
        (number(&json, "position") - number(&json, "played_seconds") - 0.256).abs() < 0.001,
        "{json}"
    );
}

/// The position counts from the first picture, 0.6 s before the first sound. Made with FFmpeg 9.0.2:
/// `ffmpeg -f lavfi -i color=black:s=32x32:r=10:d=1.5 -itsoffset 0.6 -f lavfi -i sine=d=0.8:r=8000 -fflags +bitexact
/// -flags +bitexact -c:v libx264 -c:a flac late-sound.mkv`
#[test]
fn position_counts_from_the_start_of_the_film() {
    let file = "tests/fixtures/late-sound.mkv";
    let json = report(player().args(["--fast", file]));
    assert!(
        (number(&json, "played_seconds") - 0.8).abs() < 0.01,
        "{json}"
    );
    assert!((number(&json, "position") - 1.4).abs() < 0.01, "{json}");
    let json = report(player().args(["--play", "go 1; wait 0.1", file]));
    assert!((number(&json, "landed") - 1.).abs() < 0.001, "{json}");
}

mod support;

#[test]
fn slow_http() {
    let out = support::serve(false, |url| {
        player().args(["-H", "X-Test: yes", &url]).output().unwrap()
    });
    let json = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{json}");
    assert!(
        number(&json, "underruns") >= 1. && number(&json, "underrun_seconds") > 0.1,
        "{json}"
    );
    assert!(
        (number(&json, "played_seconds") - 4.).abs() < 0.001,
        "{json}"
    );
}

#[test]
fn read_failure() {
    let out = support::serve(true, |url| {
        player()
            .args(["-H", "X-Test: yes", "--fast", &url])
            .output()
            .unwrap()
    });
    assert_eq!(out.status.code(), Some(3), "{out:?}");
}

fn scripted(name: &str, script: &str) -> String {
    scripted_at(48000, name, script)
}
fn scripted_at(rate: u32, name: &str, script: &str) -> String {
    let file = Fixture::new(name, &support::wave(rate, 1, 14));
    report(player().args(["--play", script]).arg(&file.0))
}

#[test]
fn clock() {
    let json = scripted("clock.wav", "wait 5");
    check_wall(&json, 0.);
}

/// SDL's silent device waits whole milliseconds for each block.
#[test]
fn clock_at_other_rates() {
    std::thread::scope(|scope| {
        for rate in [11025, 44100, 96000] {
            scope.spawn(move || {
                let json = scripted_at(rate, &format!("clock-{rate}.wav"), "wait 5");
                check_wall(&json, 0.);
            });
        }
    });
}

#[test]
fn pause_and_seek() {
    let json = scripted(
        "pause.wav",
        "wait 0.3; pause 0.4; skip 3; wait 0.3; skip -2; wait 0.5",
    );
    assert_eq!(json.matches("\"landed\"").count(), 2, "{json}");
    assert!((number(&json, "position") - 2.1).abs() < 0.05, "{json}");
    assert!(
        (number(&json, "played_seconds") - 1.1).abs() < 0.05,
        "{json}"
    );
}

#[test]
fn coalesce() {
    let json = scripted(
        "burst.wav",
        "go 2; skip 1; go 1; go 4; skip -1; go 6; go 3; go 1; skip 5; go 2.123; wait 0.25",
    );
    assert_eq!(json.matches("\"landed\"").count(), 1, "{json}");
    assert_eq!(number(&json, "landed"), 2.123);
}

#[test]
fn change_track() {
    let json = report(player().args([
        "--play",
        "wait 0.1; track 3; wait 0.25",
        "../test-media/open/languages.mkv",
    ]));
    assert!(json.contains("\"codec\":\"Opus\""), "{json}");
    assert!(json.contains("\"landed\""), "{json}");
}

#[test]
fn other_decoders_and_hls() {
    for file in [
        "huitzil-audio/tests/fixtures/mpa/joint.mp3",
        "huitzil-audio/tests/fixtures/alac/2-16.mkv",
        "huitzil-audio-adapters/tests/fixtures/he-2.mkv",
        "huitzil-hls/tests/fixtures/ts_vod/index.m3u8",
        "huitzil-hls/tests/fixtures/fmp4_vod/index.m3u8",
        "huitzil-hls/tests/sound/fmp4-master.m3u8",
    ] {
        let json = report(player().args(["--fast", &format!("../crates/{file}")]));
        assert!(number(&json, "played_seconds") > 0., "{file}: {json}");
        assert_eq!(number(&json, "damaged_packets"), 0., "{file}: {json}");
    }
}

#[test]
fn script_arguments() {
    for invalid in [
        "pause -1", "wait NaN", "skip inf", "track -2", "go", "wait 1 2", "",
    ] {
        let out = player()
            .args(["--play", invalid, "missing"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
    }
    let out = player()
        .args(["--fast", "--play", "wait 1", "missing"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn clock_after_changes() {
    let json = scripted(
        "resume.wav",
        "go 8; wait 0.3; go 1; wait 0.3; pause 0.3; wait 5",
    );
    assert_eq!(json.matches("\"landed\"").count(), 2, "{json}");
    check_wall(&json, 1.);
    assert_eq!(number(&json, "underruns"), 0., "{json}");
}

fn check_wall(json: &str, start: f64) {
    let wall = number(json, "wall_seconds");
    assert!(wall >= 4.98, "{json}");
    assert!(
        (number(json, "position") - start - wall).abs() <= 0.020,
        "{json}"
    );
}

#[test]
fn reads_both_tracks_once() {
    if cros_codecs::libva::Display::open().is_none() {
        eprintln!("Skipping picture test because VA-API is unavailable");
        return;
    }
    // Null packets make the stream large enough for the early request of the file's end not to matter.
    let mut null = [0xff; 188];
    null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    let mut data = vec![];
    for packet in include_bytes!("../../test-media/open/avc.ts").chunks_exact(188) {
        data.extend_from_slice(packet);
        data.extend(std::iter::repeat_n(null, 60).flatten());
    }
    let (out, sent) = support::serve_bytes(&data, false, std::time::Duration::ZERO, |url| {
        Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
            .args(["--hidden", "--fast", "--report", "-H", "X-Test: yes", &url])
            .output()
            .unwrap()
    });
    assert!(out.status.success(), "{out:?}");
    let json = String::from_utf8(out.stdout).unwrap();
    assert!(number(&json, "pictures_shown") > 40., "{json}");
    assert!(number(&json, "played_seconds") > 1., "{json}");
    let size = data.len();
    assert!(
        sent >= size && sent * 2 < size * 3,
        "{sent} bytes sent of {size}"
    );
}
