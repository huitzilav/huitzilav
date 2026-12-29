// SPDX-License-Identifier: MPL-2.0
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub const MKV: &[u8] = include_bytes!("../../../../test-media/open/avc.mkv");
pub struct Server {
    pub url: String,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Server {
    pub fn new(
        tls: Option<Arc<rustls::ServerConfig>>,
        respond: impl Fn(&str, &mut dyn Write) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let scheme = if tls.is_some() { "https" } else { "http" };
        let url = format!("{scheme}://{addr}/file");
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let respond = Arc::new(respond);
        let worker = thread::spawn(move || {
            let mut connections = Vec::new();
            for socket in listener.incoming() {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                let socket = socket.unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                let control = socket.try_clone().unwrap();
                let (tls, respond) = (tls.clone(), respond.clone());
                let end = socket.try_clone().unwrap();
                let job = thread::spawn(move || {
                    if let Some(cfg) = tls {
                        let connection = rustls::ServerConnection::new(cfg).unwrap();
                        serve(rustls::StreamOwned::new(connection, socket), &*respond);
                    } else {
                        serve(socket, &*respond)
                    }
                    let _ = end.shutdown(Shutdown::Both);
                });
                connections.push((control, job));
            }
            for (socket, job) in connections {
                let _ = socket.shutdown(Shutdown::Both);
                job.join().unwrap()
            }
        });
        Self {
            url,
            addr,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn serve(socket: impl Read + Write, respond: &impl Fn(&str, &mut dyn Write) -> io::Result<()>) {
    let mut socket = BufReader::new(socket);
    let mut request = String::new();
    while let Ok(n) = socket.read_line(&mut request) {
        if n == 0 {
            break;
        }
        if request.ends_with("\r\n\r\n") {
            let _ = respond(&request.to_ascii_lowercase(), socket.get_mut());
            break;
        }
    }
}

pub fn range(request: &str, data: &[u8], out: &mut dyn Write) -> io::Result<()> {
    let size = data.len();
    let mut body = data;
    if let Some((start, end)) = request
        .lines()
        .find_map(|line| line.strip_prefix("range: bytes=")?.split_once('-'))
    {
        let (start, end) = if start.is_empty() {
            (size.saturating_sub(end.parse().unwrap()), "")
        } else {
            (start.parse::<usize>().unwrap(), end)
        };
        let end = end.parse::<usize>().unwrap_or(size - 1).min(size - 1);
        if start > end {
            return out.write_all(b"HTTP/1.1 416 Range\r\nContent-Length: 0\r\n\r\n");
        }
        write!(
            out,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{size}\r\n"
        )?;
        body = &data[start..=end];
    } else {
        write!(out, "HTTP/1.1 200 OK\r\n")?;
    }
    write!(
        out,
        "ETag: \"v1\"\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )?;
    out.write_all(body)
}
