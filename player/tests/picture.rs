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
    for name in ["avc", "hevc", "rows", "main10", "vp9"] {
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
    let dropped = value(&json, "pictures_dropped");
    assert_eq!(value(&json, "pictures_shown") + dropped, 126., "{json}");
    // A busy computer can hold up the program for a few frames.
    assert!(dropped < 10., "{json}");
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

#[test]
fn damaged_picture() {
    if !available() {
        return;
    }
    let mut data = include_bytes!("fixtures/avc.mkv").to_vec();
    // The sixth Matroska block has a four-byte SimpleBlock header and
    // 740 bytes of H.264 payload, immediately before the next key frame.
    let start = 5748 + 4;
    assert_eq!(&data[start..start + 4], &736u32.to_be_bytes());
    data[start..start + 740].fill(0);
    data[start] = 0xff;
    let file = std::env::temp_dir().join(format!("damage-{}.mkv", std::process::id()));
    let hashes = file.with_extension("fnv");
    fs::write(&file, data).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
        .args(["--hidden", "--fast", "--report", "--pictures"])
        .arg(&hashes)
        .arg(&file)
        .output()
        .unwrap();
    let text = fs::read_to_string(&hashes).unwrap_or_default();
    let _ = fs::remove_file(file);
    let _ = fs::remove_file(hashes);
    assert!(out.status.success(), "{out:?}");
    let json = String::from_utf8(out.stdout).unwrap();
    assert_eq!(value(&json, "damaged_pictures"), 1., "{json}");
    let expected = include_str!("fixtures/avc.fnv");
    let reference: Vec<_> = expected.lines().filter(|l| !l.starts_with('#')).collect();
    assert!(
        text.starts_with(&format!("0.000000 {}", reference[0])),
        "{text}"
    );
    assert!(text.trim_end().ends_with(reference[11]), "{text}");
    assert_eq!(
        value(&json, "pictures_shown") as usize,
        text.lines().count()
    );
}

#[test]
fn unsupported_picture() {
    let out = Command::new(env!("CARGO_BIN_EXE_huitzil-player"))
        .args(["--hidden", "--fast", "../test-media/open/mpeg2-tff.mkv"])
        .output()
        .unwrap();
    let message = String::from_utf8(out.stderr).unwrap();
    assert!(
        message.contains("Mpeg2Video") && message.contains("no decoder"),
        "{message}"
    );
}
