// SPDX-License-Identifier: MPL-2.0
//! HTTP-D116. A part whose answer was cut goes on with the first byte that is missing.
use crate::cache::BodyReader;
use crate::http::{
    AuthCoordinator, CancelInner, HttpFailure, StatsInner, Validator, content_length,
    get_with_retry, parse_content_range,
};
use crate::retry::RetryWindow;
use crate::{HttpConfig, HttpErrorKind};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use ureq::http::{HeaderMap, Response};

/// What it takes to ask for the rest. The request goes over HTTP/1.1, whatever the first one took.
pub(crate) struct Resume {
    agent: ureq::Agent,
    pub cfg: HttpConfig,
    /// What the first answer said about the file.
    version: Validator,
    /// One for the whole part: an outage may cut several answers.
    window: RetryWindow,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    /// Where the range of the latest answer ends, if it had one. The file may go on there.
    pub end: Option<u64>,
}

impl Resume {
    /// `headers` are those of the first answer, which has the whole file. `None` if a cut is the
    /// host's business (HTTP-D11).
    pub fn new(
        agent: &ureq::Agent,
        cfg: &HttpConfig,
        headers: &HeaderMap,
        stats: &Arc<StatsInner>,
        cancel: &Arc<CancelInner>,
    ) -> Option<Box<Self>> {
        let part = cancel.part.as_ref()?;
        if !part.resumes.load(Ordering::Acquire) {
            return None;
        }
        let mut cfg = cfg.clone();
        cfg.turn = None;
        let version = Validator::from_headers(headers);
        if let Some(size) = content_length(headers) {
            let _ = version.total_size.set(size);
        }
        Some(Box::new(Self {
            agent: agent.clone(),
            cfg,
            version,
            window: RetryWindow::default(),
            stats: stats.clone(),
            cancel: cancel.clone(),
            end: None,
        }))
    }

    /// The length of the file. A later answer can say it if the first one didn't.
    pub fn size(&self) -> Option<u64> {
        self.version.total_size.get().copied()
    }

    pub fn progress(&mut self, bytes: u64) {
        self.window.progress(&self.cfg.retry, bytes);
    }

    /// What follows from `at`. `None` if the file ends there.
    pub fn go_on(&mut self, at: u64, stop: &AtomicBool) -> Result<Option<BodyReader>, HttpFailure> {
        let range = format!("bytes={at}-");
        loop {
            let (retry, stats) = (&self.cfg.retry, &self.stats);
            // A server may send less than it was asked for, and that is no failure.
            if self.end != Some(at) {
                self.window
                    .wait(retry, stats, &self.cancel, Some(stop), None, None)?;
                stats.reconnects.fetch_add(1, Ordering::Relaxed);
            }
            let answer = match get_with_retry(
                &self.agent,
                &self.cfg,
                Some(&range),
                self.version.if_range.as_deref(),
                &AuthCoordinator::new(),
                stats,
                &self.cancel,
                Some(stop),
                &mut self.window,
                false,
            ) {
                Err(e) if self.version.eof_total(&e, at).is_some() => return Ok(None),
                answer => answer?,
            };
            let start = self.start(&answer, at)?;
            let mut body = answer.into_body().into_reader();
            if self.skip(&mut body, at - start, stop)? {
                return Ok(Some(Box::new(body)));
            }
        }
    }

    /// Where this answer begins. A server without ranges sends everything again.
    fn start(&mut self, answer: &Response<ureq::Body>, at: u64) -> Result<u64, HttpFailure> {
        let headers = answer.headers();
        let whole = answer.status() != 206;
        let range = headers.get("content-range").and_then(|v| v.to_str().ok());
        let range = range.and_then(parse_content_range).filter(|_| !whole);
        let total = match range {
            Some((_, _, total)) => total,
            None => content_length(headers).filter(|_| whole),
        };
        let known = total.is_none_or(|n| *self.version.total_size.get_or_init(|| n) == n);
        if !known || !self.version.matches(headers) {
            return Err(HttpFailure::from_kind(HttpErrorKind::SourceChanged));
        }
        let start = if whole { 0 } else { range.map_or(at, |r| r.0) };
        if !whole && start != at {
            return Err(HttpFailure::from_kind(HttpErrorKind::UnexpectedRange));
        }
        self.end = range.map(|r| r.1.saturating_add(1));
        Ok(start)
    }

    /// Passes over what is here already. False if this answer was cut too.
    fn skip(
        &self,
        body: &mut impl Read,
        mut left: u64,
        stop: &AtomicBool,
    ) -> Result<bool, HttpFailure> {
        let mut chunk = vec![0; left.min(64 << 10) as usize];
        while left > 0 {
            if self.cancel.is_cancelled() || stop.load(Ordering::Acquire) {
                return Err(HttpFailure::from_kind(HttpErrorKind::Aborted));
            }
            let most = left.min(chunk.len() as u64) as usize;
            match self.stats.download(|| body.read(&mut chunk[..most])) {
                // A whole file that is shorter than what came before.
                Ok(0) if self.size().is_none() => {
                    return Err(HttpFailure::from_kind(HttpErrorKind::SourceChanged));
                }
                Ok(0) | Err(_) => return Ok(false),
                Ok(n) => {
                    self.stats
                        .bytes_received
                        .fetch_add(n as u64, Ordering::Relaxed);
                    left -= n as u64;
                }
            }
        }
        Ok(true)
    }
}
