// SPDX-License-Identifier: MPL-2.0
//! HTTP entry points for the fuzz targets; not a public API.

use std::time::Duration;

use ureq::http::{HeaderMap, HeaderName, HeaderValue};

use crate::http::{self, Validator};

pub fn parse_content_range(val: &str) -> Option<(u64, u64, Option<u64>)> {
    http::parse_content_range(val)
}

pub fn parse_http_date(val: &str) -> Option<u64> {
    http::parse_http_date(val)
}

pub fn parse_retry_after(val: &str, cap_ms: u64) -> Option<Duration> {
    http::parse_retry_after(val, cap_ms)
}

/// Captures validators from the `first` headers and checks a later range response against them.
/// Headers that HTTP itself doesn't allow are left out.
pub fn range_response_matches(
    first: &[(&str, &[u8])],
    later_status: u16,
    later: &[(&str, &[u8])],
) -> bool {
    Validator::from_headers(&header_map(first))
        .matches_range_response(later_status, &header_map(later))
}

fn header_map(headers: &[(&str, &[u8])]) -> HeaderMap {
    headers
        .iter()
        .filter_map(|(name, value)| {
            Some((
                HeaderName::from_bytes(name.as_bytes()).ok()?,
                HeaderValue::from_bytes(value).ok()?,
            ))
        })
        .collect()
}

pub use crate::own::fuzz_answer::http_answer;
pub use crate::own::fuzz_plan::http_plan;

#[cfg(feature = "http3")]
pub use crate::h3::fuzz_answer::Http3;

#[cfg(feature = "http2")]
use crate::h2::pieces;
// Without HTTP/2, this part of it needs only the buffer type of tokio.
#[cfg(not(feature = "http2"))]
#[path = "h2/pieces.rs"]
#[allow(dead_code)]
mod pieces;

/// Input: how much is read at once, four sizes in which the bytes arrive, then three bytes for each
/// frame: kind and flags, stream, length.
pub fn http_pieces(data: &[u8]) {
    let Some((&[room, sizes @ ..], frames)) = data.split_first_chunk::<5>() else {
        return;
    };
    let mut wire = Vec::new();
    for (i, &[kind, stream, len]) in frames.as_chunks::<3>().0.iter().take(64).enumerate() {
        let len = usize::from(len) * [1, 129][usize::from(stream >> 7)];
        wire.extend(&(len as u32).to_be_bytes()[1..]);
        wire.extend([kind >> 4, [0, 1, 4, 8, 9, 0x20][usize::from(kind % 16 % 6)]]);
        wire.extend([0, 0, 0, stream % 4]);
        wire.extend((0..len).map(|n| (n + i) as u8));
    }
    let (mut p, mut out) = (pieces::Pieces::new(0), Vec::new());
    let (mut left, mut buf) = (&wire[..], vec![0; 1 + usize::from(room) * 5]);
    let mut arrived = 0;
    for (step, size) in sizes.iter().cycle().enumerate() {
        if left.is_empty() {
            break;
        }
        let (mut part, rest) = left.split_at(left.len().min(1 + usize::from(*size) * 21));
        (arrived, left) = (arrived + part.len(), rest);
        loop {
            p.ready = part.len();
            let mut buf = tokio::io::ReadBuf::new(&mut buf);
            p.read(&mut part, &mut buf).unwrap();
            if buf.filled().is_empty() {
                break;
            }
            out.extend(buf.filled());
        }
        assert!(part.is_empty());
        let payloads = |wire| {
            let mut found = content(wire);
            // Only the last piece says that the stream ends, and a header alone can wait.
            found.iter_mut().for_each(|f| f.flags = 0);
            found.retain(|f| f.kind != 0 || !f.payload.is_empty());
            found
        };
        // Often enough to see that nothing stays behind.
        if step < 32 {
            assert_eq!(payloads(&out), payloads(&wire[..arrived]));
        }
    }
    assert_eq!(content(&out), content(&wire));
}

#[derive(Debug, PartialEq)]
struct Frame {
    kind: u8,
    flags: u8,
    stream: u8,
    payload: Vec<u8>,
}
/// The frames, where those that follow each other with data for the same stream count as one until
/// it ends. Padded ones stay apart, and so do all others.
fn content(mut wire: &[u8]) -> Vec<Frame> {
    let mut found: Vec<Frame> = Vec::new();
    while let Some((&[_, a, b, kind, flags, _, _, _, stream], rest)) = wire.split_first_chunk::<9>()
    {
        let len = usize::from(a) << 8 | usize::from(b);
        let (payload, rest) = rest.split_at(len.min(rest.len()));
        wire = rest;
        let data = kind == 0 && flags & 8 == 0;
        if data && payload.is_empty() && flags & 1 == 0 {
            continue;
        }
        match found.last_mut() {
            Some(l) if data && l.kind == 0 && l.flags & 9 == 0 && l.stream == stream => {
                l.flags |= flags;
                l.payload.extend(payload);
            }
            _ => found.push(Frame {
                kind,
                flags,
                stream,
                payload: payload.to_vec(),
            }),
        }
    }
    found
}

/// Try the raw field, then check a list with one known first choice.
pub fn http_alt_svc(data: &[u8]) {
    use std::time::{Instant, SystemTime};

    use crate::alternatives::Alternatives;

    let host = "film.example";
    let now = SystemTime::UNIX_EPOCH;
    let store = Alternatives::default();
    store.learn(host, 443, std::iter::once(data), 0, now);

    let Some((&[a, b, c, d, flags], extra)) = data.split_first_chunk::<5>() else {
        return;
    };
    let port = u16::from_be_bytes([a, b]).max(1);
    let ma = u32::from(u16::from_be_bytes([c, d])) + 1;
    let protocol = ["h3", "h%33", "%683", "%68%33"][usize::from(flags & 3)];
    let name = if flags & 4 == 0 { "" } else { "FILM.example" };
    let mut field =
        format!(r#"h3-29=":123", h3="other.example:80", {protocol}="{name}:{port}"; x=""#);
    for &byte in extra {
        match byte {
            b'"' | b'\\' => field.push('\\'),
            32..=126 => (),
            _ => {
                field.push(',');
                continue;
            }
        }
        field.push(char::from(byte));
    }
    field.push_str(&format!(r#""; ma={ma}; persist={}, h3=":443""#, flags >> 7));
    let generated = Alternatives::default();
    generated.learn(host, 443, std::iter::once(field.as_bytes()), 0, now);
    assert_eq!(
        generated
            .find(host, 443, now, Instant::now())
            .map(|o| o.port),
        Some(port)
    );
}
