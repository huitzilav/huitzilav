// SPDX-License-Identifier: MPL-2.0
//! Compare the same replies across different read boundaries.
use super::*;
use std::io::{self, BufRead, Read, Write};

struct Pieces<'a> {
    data: &'a [u8],
    pattern: &'a [u8],
    pos: usize,
}

impl BufRead for Pieces<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let left = &self.data[self.pos..];
        if self.pattern.is_empty() {
            return Ok(left);
        }
        let n = 1 + usize::from(self.pattern[self.pos % self.pattern.len()]);
        Ok(&left[..n.min(left.len())])
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
    }
}

impl Read for Pieces<'_> {
    fn read(&mut self, mut out: &mut [u8]) -> io::Result<usize> {
        let n = out.write(self.fill_buf()?)?;
        self.consume(n);
        Ok(n)
    }
}

#[derive(Debug, PartialEq)]
struct Reply {
    code: u16,
    range: Option<(u64, u64, u64)>,
    length: Option<u64>,
    chunked: bool,
    close: bool,
    body: Vec<u8>,
    end: usize,
    failure: Option<std::mem::Discriminant<Failure>>,
}

fn replies(data: &[u8], pattern: &[u8]) -> Vec<Reply> {
    let mut r = Pieces {
        data,
        pattern,
        pos: 0,
    };
    let mut replies = Vec::new();
    let stats = StatsInner::default();
    while r.pos < data.len() && replies.len() < 8 {
        let start = r.pos;
        let head = Head::read(&mut r);
        assert!(r.pos - start <= 64 << 10);
        let mut reply = Reply {
            code: 0,
            range: None,
            length: None,
            chunked: false,
            close: false,
            body: vec![],
            end: 0,
            failure: None,
        };
        let result = head.and_then(|h| {
            reply.code = h.code;
            reply.range = h.range();
            reply.length = h.length;
            reply.chunked = h.chunked;
            reply.close = h.close;
            let n = h
                .length
                .or_else(|| h.range().map(|(a, b, _)| b - a))
                .unwrap_or(0);
            let result = answer::body(&mut r, h.chunked, n, &stats, |bytes| {
                reply.body.extend_from_slice(bytes);
                assert!(reply.body.len() as u64 <= n);
                Ok(())
            });
            if result.is_ok() {
                assert_eq!(reply.body.len() as u64, n);
            }
            result
        });
        reply.end = r.pos;
        reply.failure = result.as_ref().err().map(std::mem::discriminant);
        replies.push(reply);
        if result.is_err() {
            break;
        }
        assert!(r.pos > start);
    }
    replies
}

pub fn http_answer(data: &[u8]) {
    let Some((pattern, raw)) = data.split_first_chunk::<4>() else {
        return;
    };
    assert_eq!(replies(raw, &[]), replies(raw, pattern));

    let body = &raw[..raw.len().min(4096)];
    let n = body.len();
    let mut wire =
        format!("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n")
            .into_bytes();
    wire.extend_from_slice(body);
    let first = wire.len();
    wire.extend_from_slice(b"HTTP/1.1 103 Early Hints\r\n\r\n");
    if n > 0 {
        write!(
            wire,
            "HTTP/1.1 206 OK\r\nContent-Range: bytes 1-{n}/{}\r\n",
            n + 1
        )
        .unwrap();
    } else {
        wire.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
    }
    wire.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
    for part in body.chunks(1 + usize::from(pattern[0]) + n / 16) {
        write!(wire, "{:x};key=value\r\n", part.len()).unwrap();
        wire.extend_from_slice(part);
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"0\r\nX-End: yes\r\n\r\n");
    let got = replies(&wire, pattern);
    assert_eq!(got, replies(&wire, &[]));
    assert_eq!(got.len(), 2);
    assert_eq!((got[0].end, got[1].end), (first, wire.len()));
    for reply in got {
        assert!(reply.failure.is_none());
        assert_eq!(reply.body, body);
    }
}
