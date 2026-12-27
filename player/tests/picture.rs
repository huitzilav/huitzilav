// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::{fs, process::Command};

fn available() -> bool {
    if cros_codecs::libva::Display::open().is_some() {
        return true;
    }
    eprintln!("Skipping picture test because VA-API is unavailable");
    false
}

#[test]
fn checksums() {
    if !available() {
        return;
    }
    for name in ["avc", "hevc", "main10", "vp9"] {
        let file = std::env::temp_dir().join(format!("pictures-{}-{name}", std::process::id()));
        let output = Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
            .args(["--hidden", "--fast", "--pictures"])
            .arg(&file)
            .arg(format!("tests/fixtures/{name}.mkv"))
            .output()
            .unwrap();
        let text = fs::read_to_string(&file).unwrap_or_default();
        let _ = fs::remove_file(&file);
        assert!(output.status.success(), "{name}: {output:?}");
        let expected = fs::read_to_string(format!("tests/fixtures/{name}.fnv")).unwrap();
        let hashes: Vec<_> = text
            .lines()
            .enumerate()
            .map(|(index, line)| {
                let (time, hash) = line.split_once(' ').unwrap();
                assert!(
                    (time.parse::<f64>().unwrap() - index as f64 / 12.).abs() < 0.001,
                    "{name}: {line}"
                );
                hash
            })
            .collect();
        assert_eq!(
            hashes,
            expected
                .lines()
                .filter(|l| !l.starts_with('#'))
                .collect::<Vec<_>>(),
            "{name}"
        );
    }
}

fn run(file: &str, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
        .args(["--hidden", "--report"])
        .args(args)
        .arg(file)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}
fn numbers<'a>(json: &'a str, key: &str) -> impl Iterator<Item = f64> + 'a {
    json.split(&format!("\"{key}\":"))
        .skip(1)
        .filter_map(|s| s.split([',', '}']).next()?.parse().ok())
        .collect::<Vec<_>>()
        .into_iter()
}
fn value(json: &str, key: &str) -> f64 {
    numbers(json, key)
        .next()
        .unwrap_or_else(|| panic!("{key} missing in {json}"))
}

#[test]
fn sync() {
    if !available() {
        return;
    }
    let json = run("tests/fixtures/sync.mkv", &[]);
    assert_eq!(value(&json, "pictures_shown"), 126., "{json}");
    assert_eq!(value(&json, "pictures_dropped"), 0., "{json}");
    assert!(value(&json, "p95").abs() < 40., "{json}");
}

#[test]
fn seeks() {
    if !available() {
        return;
    }
    let json = run(
        "tests/fixtures/sync.mkv",
        &[
            "--play",
            "wait 0.2; go 3; wait 1.2; go 1; pause 1.2; wait 0.3",
        ],
    );
    assert_eq!(
        numbers(&json, "picture_time").collect::<Vec<_>>(),
        [3., 1.],
        "{json}"
    );
    assert!(
        numbers(&json, "picture_ms").last().unwrap() < numbers(&json, "sound_ms").last().unwrap(),
        "{json}"
    );
}

#[test]
fn late_audio() {
    if !available() {
        return;
    }
    let json = run("tests/fixtures/late-sound.mkv", &["--fast"]);
    assert!(
        (value(&json, "played_seconds") - 1.4).abs() < 0.01,
        "{json}"
    );
    assert_eq!(value(&json, "pictures_shown"), 15., "{json}");
}

#[test]
fn silent() {
    if !available() {
        return;
    }
    let json = run(
        "../test-media/open/lines.mkv",
        &["--play", "wait 0.15; go 1; pause 0.4; wait 0.2"],
    );
    assert!(value(&json, "pictures_shown") > 2., "{json}");
    assert!(
        (1.0..1.05).contains(&value(&json, "picture_time")),
        "{json}"
    );
}

#[test]
fn unsupported_sound() {
    if !available() {
        return;
    }
    let json = run("../test-media/open/hevc.mkv", &["--fast"]);
    assert_eq!(value(&json, "played_seconds"), 0., "{json}");
    assert!(value(&json, "pictures_shown") > 40., "{json}");
}

#[test]
fn short_audio_gap() {
    if !available() {
        return;
    }
    let json = run("tests/fixtures/gap.mkv", &["--fast"]);
    assert!((value(&json, "position") - 1.5).abs() < 0.002, "{json}");
    assert!(
        (value(&json, "played_seconds") - 1.5).abs() < 0.002,
        "{json}"
    );
}

#[test]
fn selected_dolby_track() {
    if !available() {
        return;
    }
    let json = run("../test-media/open/hevc.mkv", &["--fast", "--track", "2"]);
    assert!(value(&json, "pictures_shown") > 40., "{json}");
}
