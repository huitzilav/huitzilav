// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::io::{self, BufRead, BufReader, Read};
use ureq::http::{HeaderMap, HeaderName, HeaderValue};
pub(super) type Reader = BufReader<Input>;
pub(super) struct Head {
    pub first_byte: Instant,
    pub code: u16,
    pub headers: HeaderMap,
    pub close: bool,
    pub length: Option<u64>,
    pub chunked: bool,
}
const LIMIT: usize = 64 << 10;
const FIELDS: usize = 128;

// Read through the empty line once, even if the server sends one byte at a time.
fn block(r: &mut impl BufRead, budget: &mut usize, single_line: bool) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    loop {
        let n = r.take(*budget as u64).read_until(b'\n', &mut bytes)?;
        *budget -= n;
        if n == 0 || !bytes.ends_with(b"\r\n") {
            return Err(if *budget == 0 {
                Failure::Malformed
            } else {
                Failure::Lost
            });
        }
        if single_line || n == 2 {
            return Ok(bytes);
        }
    }
}

fn fields(parsed: &[httparse::Header<'_>]) -> Result<HeaderMap, Failure> {
    let mut h = HeaderMap::new();
    for field in parsed {
        let name = HeaderName::from_bytes(field.name.as_bytes()).map_err(|_| Failure::Malformed)?;
        let value = HeaderValue::from_bytes(field.value).map_err(|_| Failure::Malformed)?;
        if matches!(
            name.as_str(),
            "content-length" | "content-range" | "transfer-encoding" | "etag" | "last-modified"
        ) && h.contains_key(&name)
        {
            return Err(Failure::Malformed);
        }
        h.try_append(name, value).map_err(|_| Failure::Malformed)?;
    }
    Ok(h)
}
impl Head {
    pub(super) fn length(headers: &HeaderMap) -> Result<Option<u64>, Failure> {
        Ok(match headers.get("content-length") {
            Some(v) if v.as_bytes().iter().all(u8::is_ascii_digit) => {
                let digits = v.to_str().map_err(|_| Failure::Malformed)?;
                Some(digits.parse().map_err(|_| Failure::Malformed)?)
            }
            Some(_) => return Err(Failure::Malformed),
            None => None,
        })
    }
    pub fn read(r: &mut impl BufRead) -> Result<Self, Failure> {
        let mut budget = LIMIT;
        r.fill_buf()?;
        let first_byte = Instant::now();
        let mut close = false;
        loop {
            let bytes = block(r, &mut budget, false)?;
            let mut slots = [httparse::EMPTY_HEADER; FIELDS];
            let mut response = httparse::Response::new(&mut slots);
            if response.parse(&bytes) != Ok(httparse::Status::Complete(bytes.len())) {
                return Err(Failure::Malformed);
            }
            let code = response.code.ok_or(Failure::Malformed)?;
            let headers = fields(response.headers)?;
            close |= response.version == Some(0)
                || headers.get_all("connection").iter().any(|v| {
                    v.to_str().map_or(true, |v| {
                        v.split(',').any(|s| s.trim().eq_ignore_ascii_case("close"))
                    })
                });
            let length = Self::length(&headers)?;
            let coding = headers.get("transfer-encoding");
            if let Some(v) = coding
                && (length.is_some() || !v.as_bytes().eq_ignore_ascii_case(b"chunked"))
            {
                return Err(Failure::Malformed);
            }
            let chunked = coding.is_some();
            if (100..200).contains(&code) && code != 101 {
                continue;
            }
            return Ok(Self {
                first_byte,
                code,
                headers,
                close: close || (!chunked && length.is_none()),
                length,
                chunked,
            });
        }
    }
    pub fn field(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
    pub fn range(&self) -> Option<(u64, u64, u64)> {
        let (a, b, total) = crate::parse_content_range(self.field("content-range")?)?;
        let total = total?;
        if self.length.is_some_and(|n| n != b + 1 - a)
            || self
                .field("content-encoding")
                .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
        {
            return None;
        }
        Some((a, b + 1, total))
    }
}
pub(super) fn body(
    r: &mut impl BufRead,
    chunked: bool,
    mut remaining: u64,
    stats: &StatsInner,
    mut put: impl FnMut(&[u8]) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut last = None;
    loop {
        let mut budget = LIMIT;
        let mut n = if chunked {
            let v = stats.download(|| block(r, &mut budget, true))?;
            let line = &v[..v.len() - 2];
            let size = line
                .split(|b| *b == b';')
                .next()
                .ok_or(Failure::Malformed)?;
            let count = std::str::from_utf8(size)
                .ok()
                .and_then(|v| u64::from_str_radix(v, 16).ok())
                .ok_or(Failure::Malformed)?;
            if count > remaining {
                return Err(Failure::Malformed);
            }
            if count == 0 {
                let trailers = stats.download(|| block(r, &mut budget, false))?;
                let mut slots = [httparse::EMPTY_HEADER; FIELDS];
                let Ok(httparse::Status::Complete((_, parsed))) =
                    httparse::parse_headers(&trailers, &mut slots)
                else {
                    return Err(Failure::Malformed);
                };
                fields(parsed)?;
                if let Some(byte) = last {
                    return put(&[byte]);
                }
                return if remaining == 0 {
                    Ok(())
                } else {
                    Err(Failure::Lost)
                };
            }
            count
        } else {
            remaining
        };
        while n > 0 {
            let bytes = stats.download(|| r.fill_buf())?;
            if bytes.is_empty() {
                return Err(Failure::Lost);
            }
            let k = bytes.len().min(n as usize);
            // A chunked answer is complete only after the zero chunk and trailers.
            if chunked && k as u64 == remaining {
                if k > 1 {
                    put(&bytes[..k - 1])?;
                }
                last = Some(bytes[k - 1]);
            } else {
                put(&bytes[..k])?;
            }
            r.consume(k);
            n -= k as u64;
            remaining -= k as u64;
        }
        if !chunked {
            return Ok(());
        }
        let mut crlf = [0; 2];
        r.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(Failure::Malformed);
        }
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        if matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            Self::Timeout
        } else {
            Self::Lost
        }
    }
}
