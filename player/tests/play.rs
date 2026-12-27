// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::io::Write;
use std::process::{Command, Stdio};

fn player() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_huitzil-player"));
    cmd.args(["--hidden", "--report"]);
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
