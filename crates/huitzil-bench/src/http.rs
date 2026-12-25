// SPDX-License-Identifier: MPL-2.0
//! Shared HTTP/1.1 helpers: header parsing, `Range` parsing, and setting values.

use std::io::{self, BufRead};
use std::time::Duration;

/// A requested byte range, before it is resolved against the file size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeSpec {
    /// `bytes=a-b` (inclusive end).
    Closed(u64, u64),
    /// `bytes=a-`.
    From(u64),
    /// `bytes=-n` (last n bytes).
    Suffix(u64),
}

/// Parses a `Range` header value. Only a single range in `bytes` units is supported;
/// anything else returns `None` (the caller then serves the whole file).
#[must_use]
pub fn parse_range(value: &str) -> Option<RangeSpec> {
    let spec = value.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    match (a.is_empty(), b.is_empty()) {
        (true, true) => None,
        (true, false) => b.parse().ok().map(RangeSpec::Suffix),
        (false, true) => a.parse().ok().map(RangeSpec::From),
        (false, false) => {
            let (a, b) = (a.parse().ok()?, b.parse().ok()?);
            (a <= b).then_some(RangeSpec::Closed(a, b))
        }
    }
}

impl RangeSpec {
    /// Resolves against a file of `size` bytes into a half-open `[start, end)` range.
    /// Returns `None` when the range is not satisfiable (HTTP 416).
    #[must_use]
    pub fn resolve(self, size: u64) -> Option<(u64, u64)> {
        match self {
            Self::Closed(a, b) if a < size => Some((a, b.saturating_add(1).min(size))),
            Self::From(a) if a < size => Some((a, size)),
            Self::Suffix(n) if n > 0 && size > 0 => Some((size.saturating_sub(n), size)),
            _ => None,
        }
    }
}

/// A parsed request or response head.
#[derive(Debug, Clone, Default)]
pub struct Head {
    /// Request line or status line.
    pub first_line: String,
    pub headers: Vec<(String, String)>,
}

impl Head {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Reads a message head up to the empty line. Returns `Ok(None)` on a clean EOF
/// before any byte (the peer closed a keep-alive connection).
pub fn read_head(r: &mut impl BufRead) -> io::Result<Option<Head>> {
    let mut head = Head::default();
    let mut line = String::new();
    let mut first = true;
    loop {
        line.clear();
        let n = r.read_line(&mut line)?;
        if n == 0 {
            if first {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed inside a message head",
            ));
        }
        if line.len() > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "header too long",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if first {
            head.first_line = trimmed.to_string();
            first = false;
            continue;
        }
        if trimmed.is_empty() {
            return Ok(Some(head));
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            head.headers
                .push((k.trim().to_string(), v.trim().to_string()));
        }
        if head.headers.len() > 100 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many headers",
            ));
        }
    }
}

/// Parses durations like `50ms`, `1.5s`, `0`, `150` (plain numbers are milliseconds).
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let (num, scale) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1e-3)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1.0)
    } else {
        (s, 1e-3)
    };
    let v: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("bad duration: {s}"))?;
    if !v.is_finite() || v < 0.0 {
        return Err(format!("bad duration: {s}"));
    }
    Duration::try_from_secs_f64(v * scale).map_err(|_| format!("bad duration: {s}"))
}

/// Parses rates like `40mbit`, `500kbit`, `1gbit`, `8000bit` into bits per second.
/// `0`, `none` and `unlimited` mean no cap.
pub fn parse_rate(s: &str) -> Result<Option<u64>, String> {
    let s = s.trim().to_ascii_lowercase();
    if matches!(s.as_str(), "0" | "none" | "unlimited") {
        return Ok(None);
    }
    let (num, scale) = if let Some(n) = s.strip_suffix("gbit") {
        (n, 1e9)
    } else if let Some(n) = s.strip_suffix("mbit") {
        (n, 1e6)
    } else if let Some(n) = s.strip_suffix("kbit") {
        (n, 1e3)
    } else if let Some(n) = s.strip_suffix("bit") {
        (n, 1.0)
    } else {
        return Err(format!("bad rate (use e.g. 40mbit): {s}"));
    };
    let v: f64 = num.trim().parse().map_err(|_| format!("bad rate: {s}"))?;
    if !v.is_finite() || v <= 0.0 {
        return Err(format!("bad rate: {s}"));
    }
    Ok(Some((v * scale) as u64))
}

/// Parses sizes like `1MiB`, `256KiB`, `65536`.
pub fn parse_size(s: &str) -> Result<usize, String> {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    let (num, scale) = if let Some(n) = lower.strip_suffix("mib") {
        (n.to_string(), 1024 * 1024)
    } else if let Some(n) = lower.strip_suffix("kib") {
        (n.to_string(), 1024)
    } else {
        (lower.clone(), 1)
    };
    let v: usize = num.trim().parse().map_err(|_| format!("bad size: {s}"))?;
    let v = v
        .checked_mul(scale)
        .ok_or_else(|| format!("bad size: {s}"))?;
    if v == 0 {
        return Err("size must be > 0".into());
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn range_forms() {
        assert_eq!(parse_range("bytes=0-99"), Some(RangeSpec::Closed(0, 99)));
        assert_eq!(parse_range("bytes=100-"), Some(RangeSpec::From(100)));
        assert_eq!(parse_range("bytes=-10"), Some(RangeSpec::Suffix(10)));
        assert_eq!(parse_range(" bytes= 5 - 6 "), Some(RangeSpec::Closed(5, 6)));
    }

    #[test]
    fn range_rejects_unsupported() {
        assert_eq!(parse_range("bytes=9-1"), None);
        assert_eq!(parse_range("bytes=-"), None);
        assert_eq!(parse_range("bytes=0-1,5-6"), None);
        assert_eq!(parse_range("items=0-1"), None);
        assert_eq!(parse_range("bytes=a-b"), None);
    }

    #[test]
    fn range_resolve() {
        assert_eq!(RangeSpec::Closed(0, 99).resolve(50), Some((0, 50)));
        assert_eq!(RangeSpec::Closed(10, 19).resolve(50), Some((10, 20)));
        assert_eq!(RangeSpec::From(49).resolve(50), Some((49, 50)));
        assert_eq!(RangeSpec::From(50).resolve(50), None);
        assert_eq!(RangeSpec::Suffix(80).resolve(50), Some((0, 50)));
        assert_eq!(RangeSpec::Suffix(0).resolve(50), None);
    }

    #[test]
    fn head_parsing() {
        let mut r = Cursor::new(&b"GET / HTTP/1.1\r\nRange: bytes=1-2\r\nX:y\r\n\r\nbody"[..]);
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.first_line, "GET / HTTP/1.1");
        assert_eq!(h.header("range"), Some("bytes=1-2"));
        assert_eq!(h.header("x"), Some("y"));
        let mut empty = Cursor::new(&b""[..]);
        assert!(read_head(&mut empty).unwrap().is_none());
    }

    #[test]
    fn settings_parsing() {
        assert_eq!(parse_duration("50ms").unwrap(), Duration::from_millis(50));
        assert_eq!(parse_duration("150").unwrap(), Duration::from_millis(150));
        assert_eq!(parse_duration("1.5s").unwrap(), Duration::from_millis(1500));
        assert!(parse_duration("-1ms").is_err());
        assert_eq!(parse_rate("40mbit").unwrap(), Some(40_000_000));
        assert_eq!(parse_rate("0").unwrap(), None);
        assert!(parse_rate("40").is_err());
        assert_eq!(parse_size("1MiB").unwrap(), 1 << 20);
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert!(parse_size("0").is_err());
    }
}
