// SPDX-License-Identifier: MPL-2.0
//! HTTP-D119. The rest of an answer that is too slow over HTTP/3 comes over HTTP/2. HTTP/3 goes on until it is there,
//! so nothing is lost if the server doesn't send it.
use super::{MuxSink, Received, Sent};
use crate::http::{Validator, content_length, parse_content_range};
use crate::part::mux::dial::Target;
use http::header::{ACCEPT_RANGES, CONTENT_RANGE, IF_RANGE, RANGE};
use http::{HeaderMap, HeaderValue, Request, StatusCode};

/// What it takes to ask for it.
pub(in crate::part::mux) struct Rest {
    target: Target,
    request: Request<()>,
    /// What the first answer said about the file, and its size.
    version: Validator,
    size: u64,
    /// Where the second answer begins.
    from: u64,
}

impl Rest {
    /// `request` is the one that the first answer is for.
    pub fn new(target: &Target, request: &Request<()>) -> Self {
        Self {
            target: target.clone(),
            request: request.clone(),
            version: Default::default(),
            size: 0,
            from: 0,
        }
    }

    /// Whether the server could send the rest of this answer.
    pub fn starts(&mut self, status: StatusCode, headers: &HeaderMap) -> bool {
        self.version = Validator::from_headers(headers);
        self.size = content_length(headers).unwrap_or(0);
        let ranges = headers.get(ACCEPT_RANGES).is_some_and(|v| v == "bytes");
        ranges && status == StatusCode::OK
    }

    pub fn left(&self, came: u64) -> u64 {
        self.size.saturating_sub(came)
    }

    /// Whether this answer goes on where the other one is or was before.
    pub(super) fn fits(&self, status: StatusCode, headers: &HeaderMap) -> bool {
        let range = headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok());
        let range = range.and_then(parse_content_range);
        status == StatusCode::PARTIAL_CONTENT
            && range.is_some_and(|(first, last, total)| {
                (first, last) == (self.from, self.size - 1) && total.is_none_or(|n| n == self.size)
            })
            && self.version.matches(headers)
    }

    /// Asks for what follows `from`. Waits until there is a connection, but not for the answer.
    fn ask(mut self, from: u64, mut sink: MuxSink) -> Option<()> {
        self.from = from;
        let session = self.target.over_tcp()?;
        // Making one takes a while.
        if !sink.shared.lock().goes_on() {
            return None;
        }
        let mut request = self.request.clone();
        let headers = request.headers_mut();
        let range = format!("bytes={from}-");
        headers.insert(RANGE, HeaderValue::from_str(&range).ok()?);
        if let Some(tag) = &self.version.if_range {
            headers.insert(IF_RANGE, HeaderValue::from_str(tag).ok()?);
        }
        sink.witness = self.target.witness(&session);
        sink.second = Some(self);
        let shared = sink.shared.clone();
        let sent = Sent::new(session.clone(), request, sink)?;
        let mut r = shared.lock();
        if !r.left {
            r.second = Some(sent);
        }
        drop(r);
        // The reader may have made room before it knew whom to tell.
        session.wake();
        Some(())
    }

    /// The same without waiting.
    pub(super) fn fetch(self, from: u64, sink: MuxSink) {
        let _ = std::thread::Builder::new()
            .name("hz-part-rest".into())
            .spawn(move || self.ask(from, sink));
    }
}

impl Received {
    fn goes_on(&self) -> bool {
        !self.left && self.done.is_none()
    }

    /// The second answer is here. Returns how much of it has come over HTTP/3 meanwhile, or nothing if it isn't
    /// needed any more: it may be so late that less is missing than would come again.
    pub(super) fn takes_over(&mut self, rest: &Rest) -> Option<u64> {
        let again = self.came - rest.from;
        self.over_tcp = self.goes_on() && again < rest.left(self.came);
        self.over_tcp.then_some(again)
    }
}
