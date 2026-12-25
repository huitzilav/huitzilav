// SPDX-License-Identifier: MPL-2.0
//! Minimal HTTP [`ByteSource`]: ranged GETs in fixed blocks over a keep-alive
//! connection, or one streaming GET read sequentially (forward mode).

use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};

use huitzil_core::{ByteSource, IoError, TransportHint};

use crate::http::read_head;
use crate::server::Mode;

/// Client-side counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCounts {
    pub requests: u64,
    /// Body bytes received from the network.
    pub bytes_received: u64,
    /// Bytes handed to the caller through `read_at`.
    pub bytes_delivered: u64,
    /// Transport hints received from the demuxer.
    pub hints: u64,
}

pub struct HttpSource {
    addr: SocketAddr,
    path: String,
    mode: Mode,
    block: usize,
    conn: Option<BufReader<TcpStream>>,
    size: Option<u64>,
    /// Ranged mode: cached block `[block_start, block_start + data.len())`.
    block_start: u64,
    data: Vec<u8>,
    /// Forward mode: next offset the body stream will yield.
    stream_pos: u64,
    counts: Arc<Mutex<ClientCounts>>,
}

impl HttpSource {
    /// Connects to `addr` and prepares to read `path`. In ranged mode this fetches the
    /// first block (one request) to learn the size; in forward mode it sends the one GET.
    pub fn open(addr: SocketAddr, path: &str, mode: Mode, block: usize) -> io::Result<Self> {
        let mut s = Self {
            addr,
            path: path.to_string(),
            mode,
            block: block.max(1),
            conn: None,
            size: None,
            block_start: 0,
            data: Vec::new(),
            stream_pos: 0,
            counts: Arc::default(),
        };
        match mode {
            Mode::Ranged => s.fetch_block(0)?,
            Mode::Forward => s.start_stream()?,
        }
        Ok(s)
    }

    #[cfg(test)]
    #[must_use]
    pub fn counts(&self) -> ClientCounts {
        *self.counts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Shared handle to the counters, readable after the source moved into a demuxer.
    #[must_use]
    pub fn counts_handle(&self) -> Arc<Mutex<ClientCounts>> {
        Arc::clone(&self.counts)
    }

    fn add(&self, f: impl FnOnce(&mut ClientCounts)) {
        f(&mut self.counts.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn connection(&mut self) -> io::Result<&mut BufReader<TcpStream>> {
        if self.conn.is_none() {
            let s = TcpStream::connect(self.addr)?;
            s.set_nodelay(true)?;
            self.conn = Some(BufReader::with_capacity(64 * 1024, s));
        }
        Ok(self.conn.as_mut().expect("connection set"))
    }

    fn send(&mut self, extra: &str) -> io::Result<crate::http::Head> {
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\n{extra}\r\n",
            self.path, self.addr
        );
        self.add(|c| c.requests += 1);
        let conn = self.connection()?;
        conn.get_mut().write_all(req.as_bytes())?;
        read_head(conn)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before response",
            )
        })
    }

    fn start_stream(&mut self) -> io::Result<()> {
        let head = self.send("")?;
        if !head.first_line.contains(" 200") {
            return Err(io::Error::other(format!(
                "unexpected status: {}",
                head.first_line
            )));
        }
        self.size = head.header("content-length").and_then(|v| v.parse().ok());
        self.stream_pos = 0;
        Ok(())
    }

    fn fetch_block(&mut self, start: u64) -> io::Result<()> {
        let end = start + self.block as u64 - 1;
        let head = match self.send(&format!("Range: bytes={start}-{end}\r\n")) {
            Ok(h) => h,
            Err(_) => {
                // The keep-alive connection may have been closed; retry once on a new one.
                self.conn = None;
                self.send(&format!("Range: bytes={start}-{end}\r\n"))?
            }
        };
        if head.first_line.contains(" 416") {
            self.block_start = start;
            self.data.clear();
            return Ok(());
        }
        if !head.first_line.contains(" 206") {
            return Err(io::Error::other(format!(
                "expected 206, got: {}",
                head.first_line
            )));
        }
        if let Some(total) = head
            .header("content-range")
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse().ok())
        {
            self.size = Some(total);
        }
        let len: usize = head
            .header("content-length")
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| io::Error::other("206 without Content-Length"))?;
        self.data.resize(len, 0);
        let mut data = std::mem::take(&mut self.data);
        let res = self.connection()?.read_exact(&mut data);
        self.data = data;
        res?;
        self.add(|c| c.bytes_received += len as u64);
        self.block_start = start;
        Ok(())
    }

    fn read_ranged(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(size) = self.size
            && offset >= size
        {
            return Ok(0);
        }
        let in_block =
            offset >= self.block_start && offset < self.block_start + self.data.len() as u64;
        if !in_block {
            let start = offset - offset % self.block as u64;
            self.fetch_block(start)?;
            if offset >= self.block_start + self.data.len() as u64 {
                return Ok(0);
            }
        }
        let rel = usize::try_from(offset - self.block_start).map_err(io::Error::other)?;
        let n = buf.len().min(self.data.len() - rel);
        buf[..n].copy_from_slice(&self.data[rel..rel + n]);
        Ok(n)
    }

    fn read_forward(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset < self.stream_pos {
            return Err(io::Error::other(format!(
                "backwards read on a forward-only stream: {offset} < {}",
                self.stream_pos
            )));
        }
        let counts = Arc::clone(&self.counts);
        let add = |n: usize| {
            counts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .bytes_received += n as u64;
        };
        let Some(conn) = self.conn.as_mut() else {
            return Ok(0);
        };
        // Skip forward by reading and discarding.
        let mut skip = offset - self.stream_pos;
        let mut scratch = [0u8; 16 * 1024];
        while skip > 0 {
            let want = usize::try_from(skip.min(scratch.len() as u64)).unwrap_or(scratch.len());
            let n = conn.read(&mut scratch[..want])?;
            if n == 0 {
                return Ok(0);
            }
            add(n);
            self.stream_pos += n as u64;
            skip -= n as u64;
        }
        let want = buf.len().min(self.block);
        let n = conn.read(&mut buf[..want])?;
        add(n);
        self.stream_pos += n as u64;
        Ok(n)
    }
}

impl ByteSource for HttpSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = match self.mode {
            Mode::Ranged => self.read_ranged(offset, buf)?,
            Mode::Forward => self.read_forward(offset, buf)?,
        };
        self.add(|c| c.bytes_delivered += n as u64);
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        self.size
    }

    fn seekable(&self) -> bool {
        self.mode == Mode::Ranged
    }

    fn hint(&mut self, _hint: TransportHint) {
        self.add(|c| c.hints += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::fixture;
    use crate::server::{NetConfig, Server};
    use std::time::Duration;

    fn read_all(src: &mut HttpSource, chunk: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; chunk];
        loop {
            let n = src.read_at(out.len() as u64, &mut buf).unwrap();
            if n == 0 {
                return out;
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    fn server(mode: Mode) -> Server {
        Server::start(
            &fixture(),
            NetConfig {
                mode,
                rtt: Duration::ZERO,
                connect_rtt: false,
                trace_requests: false,
                rate_bps: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn ranged_reads_in_blocks() {
        let data = std::fs::read(fixture()).unwrap();
        let srv = server(Mode::Ranged);
        let block = 4096;
        let mut src = HttpSource::open(srv.addr(), "/media", Mode::Ranged, block).unwrap();
        assert!(src.seekable());
        assert_eq!(src.size(), Some(data.len() as u64));
        assert_eq!(read_all(&mut src, 1000), data);
        let blocks = data.len().div_ceil(block) as u64;
        assert_eq!(src.counts().requests, blocks);
        assert_eq!(srv.counts().requests, blocks);
        // The server adds to its byte counter right after each write; give it a moment.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while srv.counts().bytes < data.len() as u64 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(srv.counts().bytes, data.len() as u64);
        // Random access backwards works and costs one request.
        let mut b = [0u8; 8];
        assert_eq!(src.read_at(3, &mut b).unwrap(), 8);
        assert_eq!(b, data[3..11]);
        assert_eq!(srv.counts().requests, blocks + 1);
        // Past the end.
        assert_eq!(src.read_at(data.len() as u64, &mut b).unwrap(), 0);
    }

    #[test]
    fn forward_reads_one_stream() {
        let data = std::fs::read(fixture()).unwrap();
        let srv = server(Mode::Forward);
        let mut src = HttpSource::open(srv.addr(), "/media", Mode::Forward, 1 << 20).unwrap();
        assert!(!src.seekable());
        assert_eq!(src.size(), None);
        // Skip forward, then read the rest.
        let mut b = [0u8; 4];
        assert_eq!(src.read_at(100, &mut b).unwrap(), 4);
        assert_eq!(b, data[100..104]);
        assert!(src.read_at(0, &mut b).is_err());
        let mut rest = Vec::new();
        let mut buf = vec![0u8; 777];
        loop {
            let n = src.read_at(104 + rest.len() as u64, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&buf[..n]);
        }
        assert_eq!(rest, data[104..]);
        assert_eq!(srv.counts().requests, 1);
        assert_eq!(src.counts().bytes_received, data.len() as u64);
    }
}
