// SPDX-License-Identifier: MPL-2.0
//! Observe opening, playing and abandoned requests without waiting on sockets.
use super::*;
use huitzil_transport_http::{
    CancelHandle, ConnectionTurn, HttpSource, Mode, TransportMonitor, TransportStats,
};
use std::sync::mpsc::{self, RecvTimeoutError};

#[derive(Default)]
pub(super) struct Parts {
    pub closed: AtomicBool,
    pub playlist: AtomicBool,
    /// The sound has a playlist of its own.
    pub sound: AtomicBool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    active: Vec<(CancelHandle, TransportMonitor)>,
    done: HttpInfo,
    error: Option<HttpErrorKind>,
}

fn add(info: &mut HttpInfo, s: TransportStats) {
    info.bytes_received += s.bytes_received;
    info.requests += s.requests;
    info.reconnects += s.reconnects;
    info.retries += s.retries;
    info.waits += s.waited_reads;
    info.wait_us += s.read_wait_time.as_micros() as u64;
    info.longest_wait_us = info
        .longest_wait_us
        .max(s.longest_read_wait.as_micros() as u64);
    info.download_us += s.download_time.as_micros() as u64;
}

impl State {
    fn collect(&mut self) {
        self.active.retain(|(cancel, monitor)| {
            if !cancel.is_idle() {
                return true;
            }
            add(&mut self.done, monitor.stats());
            false
        });
    }
}

impl Parts {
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
    pub fn info(&self, info: &mut HttpInfo, file: TransportStats) {
        let mut state = self.state.lock().unwrap();
        state.collect();
        let mut total = state.done;
        add(&mut total, file);
        for (cancel, monitor) in &state.active {
            let s = monitor.stats();
            if !cancel.is_cancelled() {
                total.buffered_bytes += s.buffered_bytes;
            }
            add(&mut total, s);
        }
        let (error, http_status) = reason(state.error);
        *info = HttpInfo {
            struct_size: info.struct_size,
            state: info.state,
            size: u64::MAX,
            error,
            http_status,
            ..total
        };
    }
    pub fn error(&self, error: Option<HttpErrorKind>) {
        self.state.lock().unwrap().error = error;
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
        /// Nobody waits for it yet.
        ahead: bool,
        turn: Option<ConnectionTurn>,
    },
}

impl Session {
    pub(super) fn start(&self, uri: &str, wanted: Wanted) -> Result<Pending, IoError> {
        self.poll()?;
        let same = matches!(wanted, Wanted::Segment { .. });
        let (range, ahead, turn) = match wanted {
            Wanted::Segment { range, ahead, turn } => (range, ahead, turn),
            Wanted::List => (false, false, None),
        };
        let mode = if range { Mode::Auto } else { Mode::Progressive };
        let mut state = self.parts.state.lock().unwrap();
        state.collect();
        // Reserve room before announcing. Even if all films abandon their
        // current hints together, at most four such calls per list can still be running.
        let lists = 1 + usize::from(self.parts.sound.load(Ordering::Acquire));
        if ahead && state.active.len() >= 4 * lists {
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
