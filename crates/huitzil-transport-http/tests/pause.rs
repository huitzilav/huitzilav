// SPDX-License-Identifier: MPL-2.0
//! HTTP-D89. A program that is paused and goes on gets "interrupted" from a read with a time limit.
//! This has its own test program, because the pause stops everything in it.
#![cfg(target_os = "linux")]
use huitzil_core::ByteSource;
use huitzil_transport_http::{
    HttpClient, HttpClientConfig, HttpConfig, HttpSource, Mode, SharedReader,
};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;
use std::{process::Command, sync::Arc, thread};

const SIZE: usize = 64 << 10;

/// Answers range requests, 1 KiB every 5 ms.
fn answer(stream: TcpStream) -> std::io::Result<()> {
    let mut out = stream.try_clone()?;
    let (mut from, mut to) = (0, SIZE);
    for line in BufReader::new(stream).lines() {
        let line = line?.to_ascii_lowercase();
        if let Some(range) = line.strip_prefix("range: bytes=") {
            let (a, b) = range.split_once('-').unwrap();
            (from, to) = match (a.parse::<usize>(), b.parse::<usize>()) {
                (Ok(a), Ok(b)) => (a, SIZE.min(b + 1)),
                (Ok(a), _) => (a, SIZE),
                (_, b) => (SIZE - b.unwrap(), SIZE),
            };
        } else if line.is_empty() {
            let (length, last) = (to - from, to - 1);
            write!(
                out,
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {length}\r\nContent-Range: bytes {from}-{last}/{SIZE}\r\nETag: \"1\"\r\n\r\n"
            )?;
            for start in (from..to).step_by(1 << 10) {
                thread::sleep(Duration::from_millis(5));
                out.write_all(&[7; 1 << 10][..(to - start).min(1 << 10)])?;
            }
        }
    }
    Ok(())
}

fn server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/film", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            thread::spawn(move || answer(stream.unwrap()));
        }
    });
    url
}

/// Pauses this program a few times while `source` reads the file.
fn read_with_pauses(mut source: impl ByteSource) {
    let pauses = "for i in 1 2 3 4; do sleep 0.03; kill -STOP $0; sleep 0.01; kill -CONT $0; done";
    let id = std::process::id().to_string();
    let mut shell = Command::new("sh")
        .args(["-c", pauses, &id])
        .spawn()
        .unwrap();
    let (mut at, mut part) = (0, [0; 4096]);
    while at < SIZE {
        let n = source.read_at(at as u64, &mut part).unwrap();
        assert!(n > 0 && part[..n].iter().all(|&b| b == 7));
        at += n;
    }
    assert!(shell.wait().unwrap().success());
}

#[test]
fn a_pause_is_not_a_failure() {
    let client = HttpClient::new(&HttpClientConfig::default()).unwrap();
    let source =
        HttpSource::open_with_client(&client, HttpConfig::new(server()), Mode::Progressive)
            .unwrap();
    let monitor = source.monitor();
    read_with_pauses(source);
    let stats = monitor.stats();
    assert_eq!((stats.retries, stats.reconnects), (0, 0), "{stats:?}");

    let mut config = HttpConfig::new(server());
    config.own_connections = true;
    let reader = Arc::new(SharedReader::new(&client, config));
    reader.open().unwrap();
    read_with_pauses(reader.view(0));
    let stats = reader.stats();
    assert_eq!((stats.retries, stats.reconnects), (0, 0), "{stats:?}");
}
