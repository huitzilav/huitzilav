// SPDX-License-Identifier: MPL-2.0
//! HTTP-D54. Only the current read owns the source. Close never waits for it.
use super::*;
use std::sync::{Condvar, Mutex, mpsc};
use std::time::Duration;

impl HttpClient {
    fn file_agent(&self, cfg: &HttpConfig) -> Result<ureq::Agent, HttpErrorKind> {
        match cfg.proxy.as_deref() {
            Some(url) => {
                build_agent(&self.config, Some(url)).map_err(|_| HttpErrorKind::InvalidInput)
            }
            None => Ok(self.agent.clone()),
        }
    }
}

pub(crate) struct ViewRead(Interrupter, u64);
impl ViewRead {
    pub fn interrupted(&self) -> bool {
        self.0.inner.is_interrupted() || self.0.inner.generation() != self.1
    }
}

type Pending<T> = Option<mpsc::Receiver<Result<T, HttpErrorKind>>>;
type Restart = (ureq::http::Response<ureq::Body>, retry::RetryWindow);

enum Opened {
    Standard(Box<HttpSource>),
    Ranged(own::Handle, u64),
}

enum State {
    New,
    Busy,
    Ready(Box<HttpSource>),
    Ranged,
    Closed,
}

/// Share via Arc. Construct before starting the blocking open so another thread can close.
pub struct SharedReader {
    pub(crate) client: HttpClient,
    pub(crate) cfg: HttpConfig,
    state: Mutex<State>,
    ready: Condvar,
    restart: Mutex<Pending<Restart>>,
    pub(crate) cancel: Arc<CancelInner>,
    stats: Arc<StatsInner>,
    error: Mutex<Option<HttpErrorKind>>,
    info: std::sync::OnceLock<(u64, bool)>,
    pipe: std::sync::OnceLock<own::Handle>,
}

impl SharedReader {
    /// Prepare a file without starting a request. Use on_login for header refresh.
    pub fn new(client: &HttpClient, mut cfg: HttpConfig) -> Self {
        cfg.auto_sequential = true;
        cfg.stream_buffer = cfg.stream_buffer.clamp(1, 256 << 20);
        cfg.interrupter = None;
        cfg.auth = None;
        let login = crate::login::Login::new(std::mem::take(&mut cfg.headers));
        Self {
            client: client.clone(),
            cfg,
            state: Mutex::new(State::New),
            ready: Condvar::new(),
            restart: Default::default(),
            cancel: Arc::new(CancelInner {
                shared: true,
                login,
                ..CancelInner::new()
            }),
            stats: Default::default(),
            error: Default::default(),
            info: Default::default(),
            pipe: Default::default(),
        }
    }

    /// The address it was made for. It may contain secrets, so keep it out of logs.
    pub fn url(&self) -> &str {
        &self.cfg.url
    }

    /// Call once. Returns the file length.
    pub fn open(&self) -> Result<u64, HttpErrorKind> {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match *state {
                State::New => *state = State::Busy,
                State::Closed => return Err(HttpErrorKind::Aborted),
                _ => return Err(HttpErrorKind::InvalidInput),
            }
        }
        let client = self.client.clone();
        let cfg = self.cfg.clone();
        let cancel = self.cancel.clone();
        let stats = self.stats.clone();
        let result = self.connect(&mut None, move || {
            Self::open_file(client, cfg, cancel, stats)
        });
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.ready.notify_all();
        if self.cancel.is_cancelled() {
            return Err(HttpErrorKind::Aborted);
        }
        *state = State::Closed;
        let opened = result.inspect_err(|&error| {
            if !matches!(error, HttpErrorKind::Aborted | HttpErrorKind::Interrupted) {
                *self.error.lock().unwrap() = Some(error);
            }
        })?;
        match opened {
            Opened::Ranged(pipe, size) => {
                let pipe = self.pipe.get_or_init(|| pipe);
                pipe.resize(self.cancel.capacity(self.cfg.stream_buffer as usize) as u32);
                *state = State::Ranged;
                let _ = self.info.set((size, true));
                Ok(size)
            }
            Opened::Standard(source) => {
                let size = source.size().ok_or_else(|| {
                    *self.error.lock().unwrap() = Some(HttpErrorKind::NoLength);
                    HttpErrorKind::NoLength
                })?;
                let _ = self.info.set((size, source.seekable()));
                *state = State::Ready(source);
                Ok(size)
            }
        }
    }

    fn open_file(
        client: HttpClient,
        mut cfg: HttpConfig,
        cancel: Arc<CancelInner>,
        stats: Arc<StatsInner>,
    ) -> Result<Opened, HttpErrorKind> {
        if cfg.own_connections
            && cfg.proxy.is_none()
            && cfg.block_size != 0
            && cfg.cache_blocks != 0
        {
            match own::open(client.clone(), cfg.clone(), cancel.clone(), stats.clone())? {
                own::Open::Ranged(p, size) => return Ok(Opened::Ranged(p, size)),
                own::Open::Progressive(resp) => {
                    let size = resp
                        .headers()
                        .get("content-length")
                        .and_then(|v| v.to_str().ok()?.parse().ok())
                        .ok_or(HttpErrorKind::NoLength)?;
                    let interrupter = Arc::new(InterruptInner::new());
                    let stream = StreamReader::from_progressive_response(
                        *resp,
                        Some(size),
                        None,
                        &cfg,
                        stats.clone(),
                        cancel.clone(),
                        interrupter.clone(),
                    )
                    .map_err(|_| HttpErrorKind::InvalidInput)?;
                    let source = HttpSource {
                        final_url: cfg.url.clone(),
                        size: Some(size),
                        seekable: false,
                        backend: Backend::Progressive { stream },
                        stats,
                        cancel,
                        interrupter,
                    };
                    return Ok(Opened::Standard(Box::new(source)));
                }
                own::Open::Fallback => {
                    // The first probe ruled out speculative requests for this file.
                    cfg.warm_open_connection = false;
                    cfg.open_tail_bytes = 0;
                }
            }
        }
        let agent = client.file_agent(&cfg)?;
        let source = HttpSource::open_with_agent(agent, cfg, Mode::Auto, stats.clone(), cancel)
            .map_err(|_| stats.last_error().unwrap_or(HttpErrorKind::InvalidInput))?;
        Ok(Opened::Standard(Box::new(source)))
    }

    // A socket still connecting can outlive its receiver until the client timeout.
    fn connect<T: Send + 'static>(
        &self,
        pending: &mut Pending<T>,
        job: impl FnOnce() -> Result<T, HttpErrorKind> + Send + 'static,
    ) -> Result<T, HttpErrorKind> {
        let rx = if let Some(rx) = pending.take() {
            rx
        } else {
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("hz-http-open".into())
                .spawn(move || {
                    let _ = tx.send(job());
                })
                .map_err(|_| HttpErrorKind::InvalidInput)?;
            rx
        };
        while !self.cancel.is_cancelled() {
            if self.cancel.view_interrupted() {
                *pending = Some(rx);
                return Err(HttpErrorKind::Interrupted);
            }
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err(HttpErrorKind::Aborted),
            }
        }
        Err(HttpErrorKind::Aborted)
    }

    /// Announce upcoming reads without waiting for another reader.
    pub fn hint(&self, hint: TransportHint) {
        if self.info.get().is_none() || self.cancel.is_cancelled() {
            return;
        }
        if let Some(p) = self.pipe.get() {
            p.hint(hint)
        } else if let Ok(mut state) = self.state.try_lock()
            && let State::Ready(source) = &mut *state
        {
            source.hint(hint)
        }
    }
    /// Whether the range is in memory. Standard sources report unknown as ready.
    pub fn resident(&self, offset: u64, len: u64) -> bool {
        self.info.get().is_some()
            && !self.cancel.is_cancelled()
            && self.pipe.get().is_none_or(|p| p.resident(offset, len))
    }
    /// Copy what is in memory from `offset` on, without waiting for another read or for the network.
    /// Zero means that the first byte isn't there, also at the end of the file and after closing.
    /// Standard sources can't look and always say zero, although [`Self::resident`] says yes: use
    /// [`Self::read_at`] there. It doesn't count as a read, so nothing is loaded because of it.
    pub fn peek(&self, offset: u64, buf: &mut [u8]) -> usize {
        self.pipe.get().map_or(0, |p| p.peek(offset, buf))
    }

    /// Block until data, EOF (zero), failure or close. An empty buffer before EOF is invalid.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, HttpErrorKind> {
        self.read_view(offset, buf, None)
    }

    fn read_view(
        &self,
        offset: u64,
        buf: &mut [u8],
        interrupt: Option<&Interrupter>,
    ) -> Result<usize, HttpErrorKind> {
        let view = interrupt.map(|i| ViewRead(i.clone(), i.inner.generation()));
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.cancel.is_cancelled() {
                return Err(HttpErrorKind::Aborted);
            }
            if view.as_ref().is_some_and(ViewRead::interrupted) {
                return Err(HttpErrorKind::Interrupted);
            }
            if !matches!(*state, State::Busy) {
                break;
            }
            state = self
                .ready
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if matches!(*state, State::Closed) {
            return Err(HttpErrorKind::Aborted);
        }
        if matches!(*state, State::New) {
            return Err(HttpErrorKind::InvalidInput);
        }
        let mut current = std::mem::replace(&mut *state, State::Busy);
        drop(state);
        *self.cancel.view.lock().unwrap() = view;
        let result = match &mut current {
            State::Ranged => self
                .pipe
                .get()
                .ok_or(HttpErrorKind::Aborted)
                .and_then(|p| p.read(offset, buf)),
            State::Ready(source) => self.read_source(source, offset, buf),
            _ => unreachable!(),
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancel.is_cancelled() {
            return Err(HttpErrorKind::Aborted);
        }
        self.cancel.view.lock().unwrap().take();
        if !matches!(
            result,
            Err(HttpErrorKind::Interrupted | HttpErrorKind::Aborted)
        ) {
            *self.error.lock().unwrap() = result.err();
        }
        *state = current;
        self.ready.notify_all();
        result
    }

    fn read_source(
        &self,
        source: &mut HttpSource,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, HttpErrorKind> {
        if source.size().is_some_and(|n| offset >= n) {
            Ok(0)
        } else if buf.is_empty() {
            Err(HttpErrorKind::InvalidInput)
        } else if let Backend::Progressive { stream } = &mut source.backend {
            self.read_progressive(stream, source.size, offset, buf)
        } else {
            match source.read_at(offset, buf) {
                Ok(0) => Err(HttpErrorKind::Truncated { at: offset }),
                Ok(n) => Ok(n),
                Err(IoError::Interrupted) => Err(HttpErrorKind::Interrupted),
                Err(_) => Err(self
                    .stats
                    .last_error()
                    .unwrap_or(HttpErrorKind::Truncated { at: offset })),
            }
        }
    }

    // HTTP-D56. Consume retained data before restarting a lost or idle connection.
    fn read_progressive(
        &self,
        stream: &mut StreamReader,
        size: Option<u64>,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, HttpErrorKind> {
        let mut wait = self.stats.read_wait();
        let mut window = retry::RetryWindow::default();
        loop {
            let lost = match stream.read_file(offset, buf, &mut wait) {
                Some(Err(HttpErrorKind::StreamLost { .. })) => true,
                Some(result) => return result,
                None => false,
            };
            wait.start();
            window = self.restart(stream, size, window, lost)?;
        }
    }

    // Replayed bytes do not count as fresh progress in the retry window.
    fn restart(
        &self,
        stream: &mut StreamReader,
        size: Option<u64>,
        mut window: retry::RetryWindow,
        lost: bool,
    ) -> Result<retry::RetryWindow, HttpErrorKind> {
        let cfg = self.cfg.clone();
        let client = self.client.clone();
        let stats = self.stats.clone();
        let cancel = self.cancel.clone();
        let mut pending = self.restart.lock().unwrap().take();
        let result = self.connect(&mut pending, move || {
            if lost {
                window
                    .wait(&cfg.retry, &stats, &cancel, None, None, None)
                    .map_err(|e| e.kind)?;
            }
            let agent = client.file_agent(&cfg)?;
            get_with_retry(
                &agent,
                &cfg,
                None,
                None,
                &AuthCoordinator::new(),
                &stats,
                &cancel,
                None,
                &mut window,
                false,
            )
            .map(|resp| (resp, window))
            .map_err(|e| e.kind)
        });
        let mut slot = self.restart.lock().unwrap();
        if !self.cancel.is_cancelled() {
            *slot = pending;
        }
        drop(slot);
        let (resp, window) = result?;
        let length = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse().ok());
        let next = Validator::from_headers(resp.headers());
        if resp.status().as_u16() != 200
            || length != size
            || stream.version.as_ref().is_none_or(|first| {
                first.strong_etag != next.strong_etag
                    || first.weak_etag_opaque != next.weak_etag_opaque
                    || first.last_modified != next.last_modified
            })
        {
            return Err(HttpErrorKind::SourceChanged);
        }
        stream.stop_and_detach();
        *stream = StreamReader::from_progressive_response(
            resp,
            size,
            None,
            &self.cfg,
            self.stats.clone(),
            self.cancel.clone(),
            Arc::new(InterruptInner::new()),
        )
        .map_err(|_| HttpErrorKind::InvalidInput)?;
        self.stats.reconnects.fetch_add(1, Ordering::Relaxed);
        Ok(window)
    }

    /// Cancel outstanding work and release storage. Safe to repeat from any thread.
    pub fn close(&self) {
        self.cancel.cancel();
        self.restart.lock().unwrap().take();
        let old = std::mem::replace(
            &mut *self.state.lock().unwrap_or_else(|e| e.into_inner()),
            State::Closed,
        );
        self.ready.notify_all();
        if let Some(p) = self.pipe.get() {
            p.close();
        }
        drop(old);
    }

    /// Why opening or the last completed read failed. A successful read clears it.
    /// Closing and interrupting a read leave it unchanged (HTTP-D102).
    pub fn last_error(&self) -> Option<HttpErrorKind> {
        *self.error.lock().unwrap()
    }

    /// Whether opening or the last completed read failed.
    pub fn last_read_failed(&self) -> bool {
        self.last_error().is_some()
    }

    /// Snapshot counters shared by all views of this file.
    pub fn stats(&self) -> TransportStats {
        if let Some(pipe) = self.pipe.get() {
            pipe.update_counts();
        }
        self.stats.snapshot()
    }

    /// Set the read-ahead target in bytes (1 through 256 MiB). Drain unread excess.
    pub fn set_stream_buffer(&self, bytes: u32) {
        self.cancel.resize(bytes);
        if let Some(p) = self.pipe.get() {
            p.resize(bytes);
        }
    }

    /// Create an independent cursor at a byte position.
    pub fn view(self: &Arc<Self>, position: u64) -> ReaderView {
        ReaderView {
            reader: self.clone(),
            interrupt: None,
            position,
        }
    }
}

impl Drop for SharedReader {
    fn drop(&mut self) {
        self.close();
    }
}

/// A cursor over a shared file. Cloning copies the current position.
#[derive(Clone)]
pub struct ReaderView {
    reader: Arc<SharedReader>,
    interrupt: Option<Interrupter>,
    position: u64,
}

impl ReaderView {
    /// Interrupt this cursor independently of the file and other cursors (HTTP-D95).
    pub fn with_interrupter(mut self, interrupt: Interrupter) -> Self {
        self.interrupt = Some(interrupt);
        self
    }
    /// Return the next byte position.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Move the cursor without issuing a request.
    pub fn set_position(&mut self, position: u64) {
        self.position = position;
    }

    /// Read at the cursor and advance by the number of bytes returned.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, HttpErrorKind> {
        let n = self
            .reader
            .read_view(self.position, buf, self.interrupt.as_ref())?;
        self.position += n as u64;
        Ok(n)
    }
}

impl ByteSource for ReaderView {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.reader
            .read_view(offset, buf, self.interrupt.as_ref())
            .map_err(|e| crate::http::HttpFailure::from_kind(e).io)
    }
    fn size(&self) -> Option<u64> {
        self.reader.info.get().map(|i| i.0)
    }
    fn seekable(&self) -> bool {
        self.reader.info.get().is_some_and(|i| i.1)
    }
    fn aborted(&self) -> bool {
        self.reader.cancel.is_cancelled()
    }
    fn hint(&mut self, h: TransportHint) {
        self.reader.hint(h)
    }
    fn resident(&self, offset: u64, len: u64) -> bool {
        self.reader.resident(offset, len)
    }
}
