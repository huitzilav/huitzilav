// SPDX-License-Identifier: MPL-2.0
//! Observe opening, playing and abandoned requests without waiting on sockets.
use super::*;
use huitzil_transport_http::{
    CancelHandle, ConnectionTurn, HttpSource, Mode, SpareConnections, TransportMonitor,
    TransportStats,
};
use std::sync::mpsc::{self, RecvTimeoutError};

pub(super) type Allowed = Box<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Default)]
pub(super) struct Parts {
    /// Which addresses may be asked for. Without it, all of them.
    allowed: Option<Allowed>,
    pub closed: AtomicBool,
    pub playlist: AtomicBool,
    /// The sound has a playlist of its own.
    pub sound: AtomicBool,
    pub spare: SpareConnections,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    active: Vec<(CancelHandle, TransportMonitor)>,
    done: TransportStats,
    error: Option<HttpErrorKind>,
    last_list: Option<Instant>,
}

impl State {
    fn collect(&mut self) {
        self.active.retain(|(cancel, monitor)| {
            if !cancel.is_idle() {
                return true;
            }
            self.done += TransportStats {
                buffered_bytes: 0,
                cached_bytes: 0,
                ..monitor.stats()
            };
            false
        });
    }
}

impl Parts {
    pub fn restricted(allowed: Allowed) -> Self {
        Self {
            allowed: Some(allowed),
            ..Self::default()
        }
    }
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        for (cancel, _) in &self.state.lock().unwrap().active {
            cancel.cancel();
        }
    }
    pub fn resize(&self, bytes: u32) {
        for (cancel, _) in &self.state.lock().unwrap().active {
            cancel.set_stream_buffer(bytes);
        }
    }
    /// Everything so far, and what is in memory now.
    pub fn stats(&self) -> TransportStats {
        let mut state = self.state.lock().unwrap();
        state.collect();
        let mut total = state.done;
        for (cancel, monitor) in &state.active {
            let mut s = monitor.stats();
            if cancel.is_cancelled() {
                (s.buffered_bytes, s.cached_bytes) = (0, 0);
            }
            total += s;
        }
        total
    }
    pub fn error(&self, error: Option<HttpErrorKind>) {
        self.state.lock().unwrap().error = error;
    }
    pub fn last_error(&self) -> Option<HttpErrorKind> {
        self.state.lock().unwrap().error
    }
    /// When a list was last asked for.
    pub fn last_list(&self) -> Option<Instant> {
        self.state.lock().unwrap().last_list
    }
}

pub(super) struct Pending {
    rx: mpsc::Receiver<Result<HttpSource, IoError>>,
    cancel: Option<CancelHandle>,
    monitor: TransportMonitor,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}

pub(super) enum Wanted {
    /// May be different the next time.
    List,
    /// Always the same, so it can go on after a cut (HTTP-D116).
    Segment {
        /// Only a part of a file.
        range: bool,
        needed: Needed,
        turn: Option<ConnectionTurn>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Needed {
    /// Somebody waits for it.
    Now,
    /// With something that somebody waits for, or shortly after it.
    Soon,
    /// There is enough film before it.
    Later,
}

impl Session {
    pub(super) fn start(&self, uri: &str, wanted: Wanted) -> Result<Pending, IoError> {
        self.poll()?;
        let same = matches!(wanted, Wanted::Segment { .. });
        let (range, needed, turn) = match wanted {
            Wanted::Segment {
                range,
                needed,
                turn,
            } => (range, needed, turn),
            Wanted::List => (false, Needed::Now, None),
        };
        let mode = if range { Mode::Auto } else { Mode::Progressive };
        if self.parts.allowed.as_ref().is_some_and(|ok| !ok(uri)) {
            return Err(self.fail(Status::Unsupported));
        }
        let mut state = self.parts.state.lock().unwrap();
        state.collect();
        if !same {
            state.last_list = Some(Instant::now());
        }
        // Reserve room before announcing. Even if all films abandon their
        // current hints together, at most four such calls per list can still be running.
        let lists = 1 + usize::from(self.parts.sound.load(Ordering::Acquire));
        if needed != Needed::Now && state.active.len() >= 4 * lists {
            return Err(IoError::Interrupted);
        }
        self.poll()?;
        let mut part = self
            .reader
            .part(uri, mode, self.opening.get(), self.interrupt.clone())
            .map_err(|_| self.fail(Status::Unsupported))?;
        if !self.trusted.get() {
            part.restrict_origin();
        }
        if same {
            part.resume_after_cut();
        }
        if let Some(turn) = turn {
            part.set_turn(turn);
        }
        if needed == Needed::Later {
            part.leave_spares(&self.parts.spare);
        }
        let cancel = part.cancel_handle();
        let monitor = part.monitor();
        state.active.push((cancel.clone(), monitor.clone()));
        drop(state);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("hz-c-part".into())
            .spawn(move || {
                let _ = tx.send(part.open());
            })
            .map_err(|_| self.fail(Status::Memory))?;
        Ok(Pending {
            rx,
            cancel: Some(cancel),
            monitor,
        })
    }

    pub(super) fn wait(
        &self,
        mut pending: Pending,
        speculative: bool,
    ) -> Result<HttpSource, IoError> {
        loop {
            self.poll()?;
            let result = pending.rx.recv_timeout(Duration::from_millis(5));
            self.poll()?;
            match result {
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(self.fail(Status::Internal)),
                Ok(result) => {
                    if result.is_ok() {
                        pending.cancel = None;
                        self.parts.error(None);
                    } else if !speculative {
                        self.record_error(pending.monitor.last_error());
                    }
                    return result;
                }
            }
        }
    }
}
