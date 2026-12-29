// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpListener},
    process::Command,
    thread,
};

const MP4: &str = "../huitzil-container/tests/fixtures/tiny_h264_aac.mp4";
const TS: &str = "../huitzil-container/tests/fixtures/ts/ts_h264_aac.ts";
const MKV: &str = "../huitzil-container/tests/fixtures/mkv/mkv_h264_aac.mkv";
const HLS: &str = "../huitzil-hls/tests/fixtures/ts_vod/index.m3u8";

fn probe(args: &[&str], code: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_huitzil-probe"))
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    for marker in [
        "private-marker",
        "hidden-query",
        "hidden-fragment",
        "secret",
        "?start=",
    ] {
        assert!(!stdout.contains(marker) && !stderr.contains(marker));
    }
    assert_eq!(out.status.code(), Some(code), "{stderr}");
    assert_eq!(stderr.lines().count(), usize::from(code != 0));
    stdout
}

#[test]
fn detect() {
    for (path, kind) in [
        (MP4, "mp4"),
        (TS, "ts"),
        (MKV, "mkv"),
        (HLS, "hls"),
        (
            "../huitzil-container/tests/fixtures/ts/m2ts_h264_ac3.m2ts",
            "ts",
        ),
    ] {
        let s = probe(&["--packets", "2", path], 0);
        assert!(s.starts_with(&format!("container=\"{kind}\"")));
        assert_eq!(s.matches("packet track=").count(), 2);
    }
}

#[test]
fn fragmented_and_master() {
    let dir = std::env::temp_dir().join(format!("probe-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let file = dir.join("fragment.ts");
    let mut data = fs::read("../huitzil-hls/tests/fixtures/fmp4_vod/init.mp4").unwrap();
    data.extend(fs::read("../huitzil-hls/tests/fixtures/fmp4_vod/seg0.m4s").unwrap());
    fs::write(&file, data).unwrap();
    assert!(probe(&["--packets", "1", file.to_str().unwrap()], 0).contains("container=\"mp4\""));
    let master = dir.join("master");
    fs::write(&master,format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\n{}\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nunused\n",std::path::absolute(HLS).unwrap().display().to_string().replace('\\', "/"))).unwrap();
    let s = probe(&[master.to_str().unwrap()], 0);
    assert!(s.contains("selected=0") && s.contains("bandwidth=2000"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sound_in_its_own_playlist() {
    let master = "../huitzil-hls/tests/sound/fmp4-master.m3u8";
    let s = probe(&["--seek", "20", "--packets", "6", master], 0);
    assert_eq!(s.matches("kind=").count(), 2, "{s}");
    assert!(s.contains("\"spa\"") || s.contains("\"es\""), "{s}");
    assert_eq!(s.matches("packet track=").count(), 6, "{s}");
}

#[test]
fn json_seek() {
    let s = probe(
        &["--json", "--seek", "0.2", "--stats", "--packets", "1", MP4],
        0,
    );
    assert!(s.starts_with('{') && s.trim_end().ends_with('}'));
    let mut stack = vec![];
    for c in s.chars() {
        match c {
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => assert_eq!(stack.pop(), Some(c)),
            _ => {}
        }
    }
    assert!(stack.is_empty());
    for key in [
        "tracks",
        "diagnostics",
        "landed_us",
        "needs_reopen",
        "packets",
        "pts_us",
        "pts_s",
        "open_us",
        "seek_us",
    ] {
        assert!(s.contains(&format!("\"{key}\":")));
    }
    assert_eq!(s.matches("\"track\":").count(), 1);
}

#[test]
fn limits_override_errors() {
    let s = probe(
        &["--duration", "0.01", "--packets", "--format", "ts", TS],
        0,
    );
    assert!(s.contains("packet track=") && s.lines().count() < 20);
    probe(&["--format", "mkv", MP4], 2);
    probe(&["-H", "X-Test: private-marker", "Cargo.toml"], 2);
    probe(&["--header", "private-marker", TS], 1);
    probe(&["--seek", "NaN", TS], 1);
    probe(&["--reopen-url", "{foo}", TS], 1);
    probe(&["--reopen-timeline", "unknown", TS], 1);
}

#[test]
fn progressive() {
    assert!(serve(fs::read(TS).unwrap(), 0).contains("requests=1"));
    serve(b"unknown".to_vec(), 2);
}

fn serve(body: Vec<u8>, status: i32) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!(
        "http://{}/clip?hidden-query#hidden-fragment",
        listener.local_addr().unwrap()
    );
    let server = thread::spawn(move || {
        respond(&listener, &body);
    });
    let s = probe(
        &[
            "--progressive",
            "--stats",
            "--packets",
            "1",
            "-H",
            "X-Test: private-marker",
            &url,
        ],
        status,
    );
    server.join().unwrap();
    s
}

#[test]
fn refused_connection_respects_timeout() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!(
        "http://{}/clip?hidden-query#hidden-fragment",
        listener.local_addr().unwrap()
    );
    drop(listener);
    let start = std::time::Instant::now();
    let stdout = probe(
        &["--timeout", "0.25", "-H", "X-Test: private-marker", &url],
        3,
    );
    assert!(stdout.is_empty());
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    for bad in ["0", "-1", "NaN", "5000000"] {
        probe(&["--timeout", bad, MP4], 1);
    }
}

fn respond(listener: &TcpListener, body: &[u8]) -> String {
    let (mut stream, _) = listener.accept().unwrap();
    let headers = BufReader::new(&stream)
        .lines()
        .map_while(Result::ok)
        .take_while(|s| !s.is_empty())
        .collect::<Vec<_>>();
    assert!(headers.iter().any(|h| h.contains("private-marker")));

    write!(
        stream,
        "HTTP/1.1 200 OK\r\nAccept-Ranges: none\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    let _ = stream.write_all(body);

    headers[0].clone()
}

#[test]
fn progressive_reopen() {
    for (input, next, json, code) in [
        ("avc.mkv", "avc.mkv", false, 0),
        ("avc.mp4", "avc.mp4", false, 0),
        ("avc.ts", "avc.ts", false, 0),
        ("avc.mkv", "avc.mkv", true, 0),
        ("avc.mkv", "dts.mkv", false, 2),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // Keep both requests on the same origin so the test header is forwarded.
        let auth = format!("http://user:secret@{}", listener.local_addr().unwrap());
        let url = format!("{auth}/{input}");
        let reopened = format!("{base}/{next}");
        let template = format!("{auth}/{next}?start={{ms}}&token=secret");
        let server = thread::spawn(move || {
            for file in [input, next] {
                let body = fs::read(format!("../../test-media/open/{file}")).unwrap();
                let request = respond(&listener, &body);
                if request.contains('?') {
                    assert!(request.contains(&format!("/{next}?start=1000&")));
                    return;
                }
            }
            panic!("missing reopen query");
        });
        let mut args = vec![
            "--progressive",
            "--seek",
            "1",
            "--reopen-url",
            &template,
            "--packets",
            "3",
            "-H",
            "X-Test: private-marker",
            &url,
        ];
        if json {
            args.push("--json")
        } else {
            args.extend(["--reopen-timeline", "continues"])
        }
        let s = probe(&args, code);
        assert!(!s.contains("user"));
        if code == 0 {
            if json {
                assert!(s.contains("\"reopened\":true"));
                assert!(s.contains(&format!("\"reopen_url\":\"{reopened}\"")));
                assert_eq!(s.matches("\"track\":").count(), 3);
            } else {
                assert!(s.contains("reopened=true"));
                assert!(s.contains(&format!("reopen_url=\"{reopened}\"")));
                assert_eq!(s.matches("packet track=").count(), 3);
            }
        }
        server.join().unwrap();
    }
}

#[test]
fn dts_refinement() {
    let path = "../../test-media/open/dts.mkv";
    assert!(probe(&[path], 0).contains(r#"profile="DtsCore""#));
    assert!(probe(&["--json", path], 0).contains(r#""profile":"DtsCore""#));
    assert!(!probe(&["--no-refine", path], 0).contains("profile="));
}

#[test]
fn eac3_refinement() {
    let path = "../../test-media/open/hevc.mkv";
    assert!(probe(&[path], 0).contains(r#"codec="Eac3" profile="Eac3""#));
    assert!(!probe(&["--no-refine", path], 0).contains("profile="));
}

#[test]
fn ignores_proxy_environment() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}/clip", listener.local_addr().unwrap());
    let server = thread::spawn(move || respond(&listener, &fs::read(TS).unwrap()));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_huitzil-probe"));
    for key in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
        cmd.env(key, "http://127.0.0.1:9")
            .env(key.to_lowercase(), "http://127.0.0.1:9");
    }
    let out = cmd
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .args([
            "--progressive",
            "--packets",
            "1",
            "-H",
            "X-Test: private-marker",
            &url,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    server.join().unwrap();
}

#[test]
fn decode_wav() {
    let output = std::env::temp_dir().join(format!("decoded-{}.wav", std::process::id()));
    let input = "../huitzil-audio/tests/fixtures/6-24.flac";
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_huitzil-probe"))
            .args([
                "--decode",
                output.to_str().unwrap(),
                "--seek",
                "0.01",
                "--duration",
                "0.005",
                input,
            ])
            .output()
            .unwrap()
    };
    let r = run();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let wav = fs::read(&output).unwrap();
    assert_eq!(wav.len(), 80 + 240 * 6 * 4);
    assert_eq!(&wav[40..44], &63u32.to_le_bytes());
    assert_eq!(&wav[68..72], &240u32.to_le_bytes());
    assert!(!run().status.success());
    assert_eq!(fs::read(&output).unwrap(), wav);
    fs::remove_file(output).unwrap();
}

#[test]
fn damaged_audio() {
    let dir = std::env::temp_dir().join(format!("damaged-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let input = dir.join("bad.mp4");
    let output = dir.join("out.wav");
    let mut data = fs::read("../huitzil-audio/tests/fixtures/1-16.mp4").unwrap();
    data[277] ^= 1; // first frame CRC
    fs::write(&input, data).unwrap();
    let r = Command::new(env!("CARGO_BIN_EXE_huitzil-probe"))
        .args(["--track", "1", "--decode"])
        .arg(&output)
        .arg(&input)
        .output()
        .unwrap();
    assert!(r.status.success());
    assert!(String::from_utf8_lossy(&r.stderr).contains("1 damaged"));
    let wav = fs::read(output).unwrap();
    assert_eq!(wav.len(), 80 + 1680 * 4);
    assert!(wav[80..80 + 384 * 4].iter().all(|&v| v == 0));
    assert!(wav[80 + 384 * 4..].iter().any(|&v| v != 0));
    fs::remove_dir_all(dir).unwrap();
}
