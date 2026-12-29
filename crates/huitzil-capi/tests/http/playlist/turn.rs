// SPDX-License-Identifier: MPL-2.0
//! HTTP-D105 through the C interface: which connection carries what.
use super::*;
use std::{
    io::{BufRead, BufReader},
    net::{Shutdown, TcpListener, TcpStream},
};

type Seen = Arc<Mutex<Vec<(usize, String)>>>;

/// Keeps every connection open and notes its number with each file.
fn keeping(data: Files) -> (String, Seen, impl FnOnce()) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let (seen, data) = (Seen::default(), Arc::new(data));
    let (notes, stop) = (seen.clone(), Arc::new(AtomicBool::new(false)));
    let stopping = stop.clone();
    let accept = thread::spawn(move || {
        let mut open: Vec<(TcpStream, thread::JoinHandle<()>)> = Vec::new();
        for (id, socket) in listener.incoming().enumerate() {
            let socket = socket.unwrap();
            if stopping.load(Ordering::Acquire) {
                break;
            }
            let (data, notes) = (data.clone(), notes.clone());
            let control = socket.try_clone().unwrap();
            let job = thread::spawn(move || {
                let mut out = socket.try_clone().unwrap();
                let mut lines = BufReader::new(socket).lines();
                while let Some(Ok(request)) = lines.next() {
                    while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                    let bytes = &data[path(&request)];
                    notes.lock().unwrap().push((id, path(&request).into()));
                    let head =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", bytes.len());
                    if out
                        .write_all(head.as_bytes())
                        .and(out.write_all(bytes))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            open.push((control, job));
        }
        for (socket, job) in open {
            let _ = socket.shutdown(Shutdown::Both);
            job.join().unwrap();
        }
    });
    let stop = move || {
        stop.store(true, Ordering::Release);
        drop(TcpStream::connect(addr).unwrap());
        accept.join().unwrap();
    };
    (format!("http://{addr}/index.m3u8"), seen, stop)
}

#[test]
fn first_segment_gets_the_open_connection() {
    // Without an order the init segment wins a third of the time or more. With it, only a thread
    // that starts very late on a busy machine can miss its turn.
    let mut missed = Vec::new();
    for _ in 0..40 {
        let (url, seen, stop) = keeping(files("fmp4_vod"));
        let h = download(&url, Default::default());
        let f = film(h);
        // SAFETY: One owner, released in order.
        unsafe {
            assert_eq!(huitzil_destroy(f), 0);
            assert_eq!(huitzil_http_destroy(h), 0);
        }
        stop();
        let seen = seen.lock().unwrap();
        let by = |name| seen.iter().find(|(_, p)| p == name).unwrap().0;
        if by("seg0.m4s") != by("index.m3u8") {
            missed.push(seen.clone());
        }
    }
    assert!(missed.len() <= 4, "{} of 40: {missed:?}", missed.len());
}
