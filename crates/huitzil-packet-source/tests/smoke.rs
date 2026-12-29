// SPDX-License-Identifier: MPL-2.0
#![cfg(all(target_os = "linux", feature = "hls"))]
use std::{fs, path::PathBuf, process::Command};

fn library() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if !dir.ends_with("out") {
        return dir.join("libhuitzil_packet_source.so");
    }
    // Match the dependency of this test even with isolated Cargo artifact directories.
    let fingerprint = fs::read_to_string(
        dir.parent()
            .unwrap()
            .join("fingerprint/test-integration-test-smoke.json"),
    )
    .unwrap();
    let hash: u64 = fingerprint
        .split_once(r#","huitzil_packet_source",false,"#)
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0
        .parse()
        .unwrap();
    let expected = format!("{:016x}", hash.swap_bytes());
    fs::read_dir(dir.ancestors().nth(2).unwrap())
        .unwrap()
        .flatten()
        .filter(|e| {
            fs::read_to_string(e.path().join("fingerprint/lib-huitzil_packet_source"))
                .is_ok_and(|s| s == expected)
        })
        .map(|e| e.path().join("out/libhuitzil_packet_source.so"))
        .find(|p| p.is_file())
        .expect("shared library")
}
#[test]
fn c_host() {
    let exe = std::env::temp_dir().join(format!("packet-smoke-{}", std::process::id()));
    assert!(
        Command::new("cc")
            .args(cfg!(target_arch = "x86").then_some("-m32"))
            .args([
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Iinclude",
                "tests/smoke.c"
            ])
            .arg(library())
            .args(["-pthread", "-o"])
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    let status = Command::new(&exe)
        .current_dir("../huitzil-hls/tests/fixtures/fmp4_vod")
        .status()
        .unwrap();
    fs::remove_file(exe).unwrap();
    assert!(status.success())
}
