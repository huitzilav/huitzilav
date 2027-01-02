// SPDX-License-Identifier: MPL-2.0
//! HTTP-D104. A related request shares the origin login and pool, but has
//! its own lifetime, including while it waits for the first response.
use super::*;
mod behind;
#[cfg(feature = "http2")]
pub(crate) mod mux;
pub(crate) use behind::Line;
mod resume;
pub(crate) use resume::Resume;
use std::ops::Range;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use ureq::http::{HeaderMap, Uri};

pub(crate) struct Origin {
    pub parent: Arc<CancelInner>,
    pub uri: Uri,
    /// The address itself came from a foreign response, so no request shows the login.
    pub restricted: AtomicBool,
    /// Every answer that gave bytes came without a foreign hop.
    pub trusted: AtomicBool,
    /// HTTP-D116.
    pub resumes: AtomicBool,
    /// HTTP-D117. Only for the first request.
    pub spare: Mutex<Option<SpareConnections>>,
    /// HTTP-D118.
    pub piece: OnceLock<Piece>,
    /// HTTP-D122. Whether nothing in front of it holds up the first request any more.
    pub goes: AtomicBool,
    /// The part in front of it and its size.
    pub front: OnceLock<(Arc<StatsInner>, u64)>,
}

/// The only bytes of a file that a part asks for, and the size of that file if it's known.
pub(crate) struct Piece {
    bytes: Range<u64>,
    file: Option<u64>,
}

impl Origin {
    pub fn restricted(&self) -> bool {
        self.restricted.load(Ordering::Acquire)
    }

    pub fn range(&self) -> Option<String> {
        let Piece { bytes, .. } = self.piece.get()?;
        Some(format!("bytes={}-{}", bytes.start, bytes.end - 1))
    }

    #[cfg(feature = "http3")]
    pub fn is_piece(&self) -> bool {
        self.piece.get().is_some()
    }

    /// Whether this answer has exactly the bytes that were asked for. `None` if it was the whole file.
    pub fn has_piece(&self, status: u16, headers: &HeaderMap) -> Option<bool> {
        let Piece { bytes, file } = self.piece.get()?;
        let range = headers.get("content-range").and_then(|v| v.to_str().ok());
        let range = range.and_then(http::parse_content_range);
        Some(
            status == 206
                && range.is_some_and(|(first, last, total)| {
                    (first, last) == (bytes.start, bytes.end - 1)
                        && file.is_none_or(|size| total.is_none_or(|total| total == size))
                }),
        )
    }
}

impl HttpSource {
    /// Whether references from this part may receive origin headers under
    /// HTTP-D50. False after any foreign hop, even if the final URL is local.
    pub fn part_trusted(&self) -> bool {
        self.cancel
            .part
            .as_ref()
            .is_some_and(|part| !part.restricted() && part.trusted.load(Ordering::Acquire))
    }
}

/// A prepared request. The owner can cancel and observe it before starting it.
pub struct HttpPart {
    client: HttpClient,
    cfg: HttpConfig,
    mode: Mode,
    cancel: Arc<CancelInner>,
    stats: Arc<StatsInner>,
    spare: Option<SpareConnections>,
    behind: Option<behind::Behind>,
}

impl SharedReader {
    /// Whether a part for this address would show the login and the app's headers, unless it is
    /// restricted (HTTP-D50).
    pub fn shows_login_to(&self, url: &str) -> bool {
        match (self.cfg.url.parse(), url.parse()) {
            (Ok(origin), Ok(target)) => crate::redirect::trusted(&origin, &target),
            _ => false,
        }
    }

    /// Prepare an HTTP(S) part. Origin headers follow HTTP-D50.
    /// The caller manages cancellation of each part separately from the file.
    pub fn part(
        &self,
        url: &str,
        mode: Mode,
        opening: bool,
        interrupt: Interrupter,
    ) -> Result<HttpPart, HttpErrorKind> {
        let origin: Uri = self
            .cfg
            .url
            .parse()
            .map_err(|_| HttpErrorKind::InvalidInput)?;
        let target: Uri = url.parse().map_err(|_| HttpErrorKind::InvalidInput)?;
        if !matches!(target.scheme_str(), Some("http" | "https"))
            || target.host().is_none_or(str::is_empty)
            || target.authority().is_none_or(|a| {
                a.as_str().contains('@') || (a.as_str() != a.host() && a.port_u16().is_none())
            })
        {
            return Err(HttpErrorKind::InvalidInput);
        }
        let mut cfg = self.cfg.clone();
        cfg.url = url.to_owned();
        cfg.interrupter = Some(interrupt);
        cfg.idle_close_ms = 0;
        cfg.auto_sequential = false;
        cfg.warm_open_connection = false;
        cfg.open_tail_bytes = 0;
        cfg.turn = None;
        cfg.stream_buffer = self.cancel.capacity(cfg.stream_buffer as usize) as u32;
        if !opening {
            cfg.open_retry = None;
        }
        Ok(HttpPart {
            client: self.client.clone(),
            cfg,
            mode,
            cancel: Arc::new(CancelInner {
                shared: true,
                #[cfg(any(debug_assertions, feature = "outage"))]
                outage: self.cancel.outage.clone(),
                part: Some(Origin {
                    parent: self.cancel.clone(),
                    uri: origin,
                    restricted: AtomicBool::new(false),
                    trusted: AtomicBool::new(true),
                    resumes: AtomicBool::new(false),
                    spare: Mutex::default(),
                    piece: OnceLock::new(),
                    goes: AtomicBool::new(true),
                    front: OnceLock::new(),
                }),
                ..CancelInner::new()
            }),
            stats: Default::default(),
            spare: None,
            behind: None,
        })
    }
}

impl HttpPart {
    /// A foreign response supplied this address. Suppress origin headers and login.
    pub fn restrict_origin(&self) {
        if let Some(part) = &self.cancel.part {
            part.restricted.store(true, Ordering::Release);
        }
    }

    /// Which of two parts gets the open connection (HTTP-D105).
    pub fn set_turn(&mut self, turn: ConnectionTurn) {
        self.cfg.turn = Some(turn);
    }

    /// For a part that playback only gets to after some seconds of film. Over HTTP/1.1 it opens a connection of its own
    /// instead of taking the last idle ones, which the next skip then finds open (HTTP-D117).
    pub fn leave_spares(&mut self, spare: &SpareConnections) {
        self.spare = Some(spare.clone());
    }

    /// Ask for this part only when the one that `front` observes, with `size` bytes, is nearly here. The film needs that
    /// one first, and both together would share the line (HTTP-D122). `pace` is how many bytes of it the film needs in a
    /// second. If it comes more slowly, this part doesn't wait any longer. `open` takes that much longer. Only
    /// [`CancelHandle::cancel`] ends that wait early, not an interrupt.
    pub fn after(&mut self, front: &TransportMonitor, size: u64, pace: u64) {
        let front = front.inner.clone();
        if let Some(part) = &self.cancel.part {
            part.goes.store(false, Ordering::Release);
            let _ = part.front.set((front.clone(), size));
        }
        self.behind = Some(behind::Behind { front, size, pace });
    }

    /// Ask only for these bytes of the file, in one request. Offsets in the source then count from `bytes.start`. An
    /// answer with other bytes fails the open with `UnexpectedRange`, also if the file isn't `file` bytes long. No
    /// failure is tried again. Not together with [`Self::resume_after_cut`] (HTTP-D118).
    pub fn only(&mut self, bytes: Range<u64>, file: Option<u64>) {
        if let Some(part) = &self.cancel.part
            && !bytes.is_empty()
        {
            let _ = part.piece.set(Piece { bytes, file });
            self.cfg.retry.max_attempts = 1;
            self.cfg.open_retry = None;
        }
    }

    /// If the answer is cut, ask for the rest within `HttpConfig::retry` instead of reporting
    /// `StreamLost` (HTTP-D116). For files that never change, like segments. A playlist may have
    /// changed by then, and without a length or a tag nobody would notice.
    pub fn resume_after_cut(&mut self) {
        if let Some(part) = &self.cancel.part {
            part.resumes.store(true, Ordering::Release);
        }
    }

    /// Observe this part, including a failed open.
    pub fn monitor(&self) -> TransportMonitor {
        TransportMonitor {
            inner: self.stats.clone(),
        }
    }

    /// Stop this part without cancelling siblings.
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            inner: self.cancel.clone(),
        }
    }

    /// Open over a shared multiplexed HTTP/2 or HTTP/3 session when possible,
    /// falling back to the client's HTTP/1.1 pool.
    pub fn open(self) -> Result<HttpSource, IoError> {
        let mut before = 0;
        if let Some(behind) = &self.behind {
            behind.wait(&self.cancel);
            before = behind.front.answered_us.load(Ordering::Relaxed);
        }
        let (stats, start) = (self.stats.clone(), std::time::Instant::now());
        let source = self.ask()?;
        let took = start.elapsed().as_micros() as u64;
        stats.answered_us.store(took, Ordering::Relaxed);
        stats.slowest_us.store(took.max(before), Ordering::Relaxed);
        Ok(source)
    }

    fn ask(self) -> Result<HttpSource, IoError> {
        #[cfg(feature = "http2")]
        if let Some(source) = mux::try_open(&self)? {
            return Ok(source);
        }
        if let Some(part) = &self.cancel.part {
            *part.spare.lock().unwrap() = self.spare;
        }
        let agent = match self.cfg.proxy.as_deref() {
            Some(url) => build_agent(&self.client.config, Some(url))?,
            None => self.client.agent,
        };
        HttpSource::open_with_agent(agent, self.cfg, self.mode, self.stats, self.cancel)
    }
}

impl CancelHandle {
    /// Resize the current or pending response buffer (HTTP-D53).
    pub fn set_stream_buffer(&self, bytes: u32) {
        self.inner.resize(bytes);
    }

    /// Whether the part waits for no other one any more (HTTP-D122). It goes at once if the one in front is complete
    /// by now. If it still waits and somebody needs it, cancel it and ask with a new one, which then can't be taken for
    /// one that has time.
    pub fn has_asked(&self) -> bool {
        let Some(part) = &self.inner.part else {
            return true;
        };
        let complete = |(front, size): &(Arc<StatsInner>, u64)| {
            front.bytes_received.load(Ordering::Acquire) >= *size
        };
        if !part.goes.load(Ordering::Acquire) && part.front.get().is_some_and(complete) {
            part.goes.store(true, Ordering::Release);
            self.inner.wake();
        }
        part.goes.load(Ordering::Acquire)
    }

    /// Whether the last observer is the only remaining owner, including workers.
    pub fn is_idle(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }
}
