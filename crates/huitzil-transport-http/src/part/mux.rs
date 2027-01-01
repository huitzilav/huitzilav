// SPDX-License-Identifier: MPL-2.0
//! Multiplexed HTTP/2 and HTTP/3 transport for `HttpPart` (HLS playlists and segments), HTTP-D107.
use super::{HttpPart, Resume};
use crate::h2::StreamError;
use crate::http::{HttpFailure, InterruptInner, content_length};
use crate::redirect::{self, MAX_REDIRECTS};
use crate::{Backend, HttpErrorKind, HttpSource, Mode};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use huitzil_core::IoError;
use std::sync::Arc;
#[cfg(feature = "http3")]
use std::sync::atomic::Ordering::Acquire;
use std::sync::atomic::Ordering::Release;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};
use ureq::http::Uri;

mod dial;
mod pool;
mod stream;
use dial::Target;
pub(crate) use pool::MuxPool;
use pool::{PartSession, stream_window};
pub(crate) use stream::MuxReader;
#[cfg(feature = "http3")]
use stream::Rest;
use stream::Stream;

/// How often a request goes to another connection after one that others used before.
const TRIES: usize = 3;
/// How often a request looks after another connection that is being made beside its own.
const CHECK: Duration = Duration::from_millis(25);

/// Try opening an `HttpPart` over a shared multiplexed HTTP/2 or HTTP/3 session.
/// Returns `Ok(None)` when the request should fall back to the HTTP/1.1 `ureq` path, which then
/// starts at the first address again.
pub(super) fn try_open(part: &HttpPart) -> Result<Option<HttpSource>, IoError> {
    if part.mode != Mode::Progressive || !part.cfg.http2 || part.cfg.proxy.is_some() {
        return Ok(None);
    }
    #[cfg(any(debug_assertions, feature = "outage"))]
    if crate::outage::Request::new(&part.cancel).is_none() {
        return Ok(None);
    }
    let Ok(url) = part.cfg.url.parse::<Uri>() else {
        return Ok(None);
    };
    Opening::new(part).follow(url)
}

/// One part on its way to an answer.
struct Opening<'a> {
    part: &'a HttpPart,
    interrupter: Arc<InterruptInner>,
    login: Vec<(String, String)>,
    stream_window: u32,
}

/// What became of a request.
enum Outcome {
    Answer(StatusCode, HeaderMap),
    /// Another connection was there first. True if it has been there for longer.
    Overtaken(Arc<PartSession>, bool),
    /// The connection has ended.
    Gone,
    Failed,
}

impl<'a> Opening<'a> {
    fn new(part: &'a HttpPart) -> Self {
        let interrupter = part.cfg.interrupter.as_ref().map(|i| i.inner.clone());
        let login = if part.cancel.shared {
            part.cancel.request_login().snapshot().1
        } else {
            let auth = part.cfg.auth.as_ref();
            auth.map(|a| a.headers()).unwrap_or_default()
        };
        let buffer = part.cancel.capacity(part.cfg.stream_buffer as usize);
        Self {
            part,
            interrupter: interrupter.unwrap_or_else(|| Arc::new(InterruptInner::new())),
            login,
            stream_window: stream_window(buffer),
        }
    }

    /// Follows redirects (HTTP-D50). Whether the login may still go along is only for this attempt: the
    /// fallback begins at the first address again and finds out by itself.
    fn follow(self, mut uri: Uri) -> Result<Option<HttpSource>, IoError> {
        let shared = self.part.cancel.part.as_ref();
        let origin = shared.map_or_else(|| uri.clone(), |p| p.uri.clone());
        let mut trusted = redirect::allow_hop(&origin, &origin, &uri, true)
            && shared.is_none_or(|p| !p.restricted());
        for _ in 0..=MAX_REDIRECTS {
            self.check()?;
            let Some((stream, status, headers)) = self.ask(&uri, trusted)? else {
                return Ok(None);
            };
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                let location = headers.get("location").and_then(|v| v.to_str().ok());
                let Some(next) = location.and_then(|to| redirect::resolve(&uri, to)) else {
                    return Ok(None);
                };
                trusted &= redirect::allow_hop(&origin, &uri, &next, true);
                uri = next;
                continue;
            }
            let piece = shared.and_then(|p| p.has_piece(status.as_u16(), &headers));
            // The other way renews a login.
            if piece == Some(false) && status != StatusCode::UNAUTHORIZED {
                let error = match status.as_u16() {
                    200..=299 => HttpErrorKind::UnexpectedRange,
                    status => crate::http::refusal(status, true),
                };
                let error = HttpFailure::from_kind(error);
                return Err(error.into_io_and_record(&self.part.stats));
            }
            if piece != Some(true) && status != StatusCode::OK {
                let error = HttpErrorKind::Status(status.as_u16());
                self.part.stats.set_error(error);
                return Ok(None);
            }
            if let Some(p) = shared.filter(|_| !trusted) {
                p.trusted.store(false, Release);
            }
            return Ok(Some(self.source(&uri, stream, &headers)));
        }
        Ok(None)
    }

    fn source(self, uri: &Uri, stream: Stream, headers: &HeaderMap) -> HttpSource {
        let size = content_length(headers);
        let client = &self.part.client;
        let config = &client.config;
        let patience = match config.stall_timeout_ms {
            0 => config.read_timeout_ms,
            ms => ms,
        };
        let (cancel, stats) = (&self.part.cancel, &self.part.stats);
        let resume = Resume::new(&client.agent, &self.part.cfg, headers, stats, cancel);
        HttpSource {
            final_url: uri.to_string(),
            size,
            seekable: false,
            backend: Backend::Multiplexed(MuxReader {
                stream,
                size,
                pos: 0,
                current: Bytes::new(),
                cancel: cancel.clone(),
                interrupter: self.interrupter.clone(),
                patience: Duration::from_millis(patience.into()),
                resume,
                cut: false,
            }),
            stats: stats.clone(),
            cancel: cancel.clone(),
            interrupter: self.interrupter,
        }
    }

    fn check(&self) -> Result<(), IoError> {
        if self.part.cancel.is_cancelled() {
            return Err(IoError::Aborted);
        }
        if self.interrupter.is_interrupted() {
            return Err(IoError::Interrupted);
        }
        Ok(())
    }

    fn request(&self, uri: &Uri, trusted: bool) -> Option<Request<()>> {
        let mut request = Request::builder().method("GET").uri(uri.to_string());
        for (k, v) in self.part.cfg.headers.iter().chain(&self.login) {
            if (trusted || k.eq_ignore_ascii_case("user-agent"))
                && let Ok(name) = HeaderName::from_bytes(k.as_bytes())
                && let Ok(value) = HeaderValue::from_str(v)
            {
                request = request.header(name, value);
            }
        }
        if let Some(range) = self.part.cancel.part.as_ref().and_then(|p| p.range()) {
            request = request.header("range", range);
        }
        request.body(()).ok()
    }

    /// The answer from this address, whatever it says. `None` is for the fallback.
    fn ask(
        &self,
        uri: &Uri,
        trusted: bool,
    ) -> Result<Option<(Stream, StatusCode, HeaderMap)>, IoError> {
        let Some(target) = Target::new(self.part, uri, self.stream_window) else {
            return Ok(None);
        };
        let Some((mut session, mut reused)) = target.session() else {
            return Ok(None);
        };
        let turn = self.part.cfg.turn.as_ref();
        if let Some(turn) = turn {
            turn.share();
        }
        for _ in 0..TRIES {
            let Some(request) = self.request(uri, trusted) else {
                return Ok(None);
            };
            let before = session.received();
            let buffer = self.part.cfg.stream_buffer as usize;
            let (cancel, stats) = (&self.part.cancel, &self.part.stats);
            let interrupter = &self.interrupter;
            #[cfg(feature = "http3")]
            let second = {
                let part = self.part.cancel.part.as_ref();
                let resumes = part.is_some_and(|p| p.resumes.load(Acquire));
                let rest = (session.quic() && resumes).then(|| Rest::new(&target, &request));
                (target.witness(&session), rest)
            };
            let sent = Stream::send(
                session.clone(),
                request,
                cancel,
                interrupter,
                buffer,
                stats,
                #[cfg(feature = "http3")]
                second,
            );
            if let Some(turn) = turn {
                turn.sent();
            }
            let outcome = match &sent {
                Some(stream) if reused => self.wait(stream, Some((&target, before)))?,
                Some(stream) => self.wait(stream, None)?,
                None => Outcome::Gone,
            };
            (session, reused) = match outcome {
                Outcome::Answer(status, headers) => {
                    #[cfg(feature = "http3")]
                    if !session.quic() {
                        target.learn(&headers);
                    }
                    return Ok(sent.map(|stream| (stream, status, headers)));
                }
                Outcome::Overtaken(other, reused) => (other, reused),
                // The server may have closed it just when the request went out.
                Outcome::Gone if reused => {
                    session.retire();
                    match target.session() {
                        Some(next) => next,
                        None => return Ok(None),
                    }
                }
                Outcome::Gone | Outcome::Failed => return Ok(None),
            };
        }
        Ok(None)
    }

    /// Waits for the head of an answer. A connection that others used before may be dead by now
    /// (HTTP-D109). `kept` has what it had received before this request.
    fn wait(&self, stream: &Stream, kept: Option<(&Target, u64)>) -> Result<Outcome, IoError> {
        let start = Instant::now();
        let patience = Duration::from_millis(self.part.client.config.read_timeout_ms.into());
        let session = &stream.session();
        let soon = Duration::from_millis(100).max(4 * session.rtt);
        let mut beside = None;
        #[cfg(feature = "http3")]
        let mut dials = false;
        if kept.is_some() {
            session.ping();
        }
        #[cfg(feature = "http3")]
        let (segment, together) = {
            let part = self.part.cancel.part.as_ref();
            let piece = part.is_some_and(|p| p.is_piece());
            let resumes = part.is_some_and(|p| p.resumes.load(Acquire));
            // Small files may come from somewhere else, and sooner.
            let segment = move |headers: &HeaderMap| {
                let size = content_length(headers);
                piece || (resumes && size.is_none_or(|size| size >= pool::ALONE))
            };
            // A piece is needed together with its segment.
            (segment, kept.filter(|_| piece && session.quic()))
        };
        // Anything that comes, also just the answer to the ping, shows that it is the server that takes
        // its time.
        let doubtful = || kept.filter(|(_, before)| session.received() == *before);
        loop {
            let silent = start.elapsed();
            let mut limit = patience.saturating_sub(silent);
            if doubtful().is_some() {
                limit = limit.min(soon.checked_sub(silent).unwrap_or(CHECK));
            }
            #[cfg(feature = "http3")]
            if together.is_some() {
                limit = limit.min(CHECK);
            }
            match stream.head(limit) {
                Some(Ok((status, headers))) => {
                    #[cfg(feature = "http3")]
                    if matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT)
                        && segment(&headers)
                        && let Some((took, came)) = stream.began()
                    {
                        session.begins(took, came);
                    }
                    return Ok(Outcome::Answer(status, headers));
                }
                Some(Err(StreamError::GoAway | StreamError::Lost)) => return Ok(Outcome::Gone),
                Some(Err(_)) => return Ok(Outcome::Failed),
                None => {}
            }
            self.check()?;
            #[cfg(feature = "http3")]
            if let Some((target, _)) = together.filter(|_| session.waits(start)) {
                if let Some(other) = target.kept(false) {
                    target.answers_in_turn();
                    return Ok(Outcome::Overtaken(other, true));
                }
                if !std::mem::replace(&mut dials, true) {
                    target.dial_tcp();
                }
            }
            let silent = start.elapsed();
            if silent >= patience {
                session.retire();
                return Ok(Outcome::Failed);
            }
            let Some((target, _)) = doubtful() else {
                continue;
            };
            if silent < soon {
                continue;
            }
            if let Some(other) = target.pooled().filter(|s| !Arc::ptr_eq(s, session)) {
                session.retire();
                return Ok(Outcome::Overtaken(other, true));
            }
            let dialed = beside.get_or_insert_with(|| target.beside(session));
            let dialed = match dialed.try_recv() {
                Err(TryRecvError::Empty) => continue,
                other => other.ok().flatten(),
            };
            session.retire();
            return Ok(match dialed {
                Some(other) => {
                    target.keep(&other);
                    Outcome::Overtaken(other, false)
                }
                None => Outcome::Failed,
            });
        }
    }
}
