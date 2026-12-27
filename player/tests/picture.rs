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
