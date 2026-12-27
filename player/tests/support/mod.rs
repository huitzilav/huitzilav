// SPDX-License-Identifier: MPL-2.0
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub fn wave(rate: u32, channels: u16, seconds: u32) -> Vec<u8> {
    let width = channels * 2;
    let bytes = rate * u32::from(width);
    let len = bytes * seconds;
    let mut data = b"RIFF".to_vec();
    data.extend((len + 36).to_le_bytes());
    data.extend(b"WAVEfmt \x10\0\0\0\x01\0");
    data.extend(channels.to_le_bytes());
    data.extend(rate.to_le_bytes());
    data.extend(bytes.to_le_bytes());
    data.extend(width.to_le_bytes());
    data.extend(b"\x10\0data");
    data.extend(len.to_le_bytes());
    for frame in 0..rate * seconds {
        for _ in 0..channels {
            data.extend((frame as i16).to_le_bytes());
        }
    }
    data
}

fn answer(
    mut socket: TcpStream,
    data: &[u8],
    until: Instant,
    fail: bool,
    sent: &AtomicUsize,
) -> io::Result<()> {
    let size = data.len();
    let (mut from, mut end) = (0, size);
    let mut header = false;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    for line in BufReader::new(&socket).lines() {
        let line = line?.to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        header |= line == "x-test: yes";
        if let Some(value) = line.strip_prefix("range: bytes=") {
            let (a, b) = value.split_once('-').unwrap();
            (from, end) = match (a.parse::<usize>(), b.parse::<usize>()) {
                (Ok(a), Ok(b)) => (a, size.min(b + 1)),
                (Ok(a), _) => (a, size),
                (_, Ok(b)) => (size.saturating_sub(b), size),
                _ => unreachable!(),
            };
        }
    }
    if !header {
        return Ok(());
    }
    const BARRIER: usize = 1 << 20;
    if fail && from >= BARRIER {
        return socket
            .write_all(b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    write!(
        socket,
        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{size}\r\nETag: \"1\"\r\nConnection: close\r\n\r\n",
        end - from,
        from,
        end - 1
    )?;
    if from < BARRIER {
        socket.write_all(&data[from..end.min(BARRIER)])?;
        sent.fetch_add(end.min(BARRIER) - from, Ordering::Relaxed);
        from = BARRIER;
    }
    if from < end && !fail {
        thread::sleep(until.saturating_duration_since(Instant::now()));
        socket.write_all(&data[from..end])?;
        sent.fetch_add(end - from, Ordering::Relaxed);
    }
    Ok(())
}

pub fn serve<T>(fail: bool, run: impl FnOnce(String) -> T) -> T {
    let pause = Duration::from_secs(3);
    serve_bytes(&wave(96000, 4, 4), fail, pause, run).0
}

/// Holds back everything after the first mebibyte for `pause`. Also returns how many bytes it sent.
pub fn serve_bytes<T>(
    data: &[u8],
    fail: bool,
    pause: Duration,
    run: impl FnOnce(String) -> T,
) -> (T, usize) {
    let sent = AtomicUsize::new(0);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = AtomicBool::new(false);
    let until = Instant::now() + pause;
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            for socket in listener.incoming() {
                let socket = socket.unwrap();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                scope.spawn(|| {
                    let _ = answer(socket, data, until, fail, &sent);
                });
            }
        });
        let result = run(format!("http://{addr}/audio"));
        stop.store(true, Ordering::Release);
        TcpStream::connect(addr).unwrap();
        result
    });
    (result, sent.into_inner())
}
