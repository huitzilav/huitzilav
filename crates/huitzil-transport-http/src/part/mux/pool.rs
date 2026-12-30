// SPDX-License-Identifier: MPL-2.0
//! The connections that parts share (HTTP-D107), and how much may be under way on them (HTTP-D108).
use crate::h2::START;
use crate::own::Session;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const MAX_ORIGINS: usize = 8;

/// How much of one answer may be under way if its reader keeps up to `buffer` bytes: half of them, as
/// a power of two. The other half is for what has arrived. At 150 ms a round trip, the 8 MiB of the
/// usual buffer allow 440 Mbit/s.
pub(super) fn stream_window(buffer: usize) -> u32 {
    let half = (buffer / 2).clamp(64 << 10, 8 << 20) as u32;
    1 << half.ilog2()
}

pub(crate) struct PartSession {
    session: Session,
    pub rtt: Duration,
    pub stream_window: u32,
    answers: Mutex<u32>,
    retired: AtomicBool,
}

impl PartSession {
    pub fn new(session: Session, rtt: Duration, stream_window: u32) -> Arc<Self> {
        Arc::new(Self {
            session,
            rtt,
            stream_window,
            answers: Mutex::new(0),
            retired: AtomicBool::new(false),
        })
    }

    /// It let a request down, so the next ones don't get it. Other answers on it may still go on, and
    /// the last one closes it.
    pub fn retire(&self) {
        self.retired.store(true, Relaxed);
        if *self.count() <= 1 {
            self.session.close();
        }
    }

    fn count(&self) -> MutexGuard<'_, u32> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Another answer, or one less. Each has its whole window, so one that nobody reads never holds up
    /// the others.
    pub fn answers(&self, change: i32) {
        let mut n = self.count();
        *n = n.saturating_add_signed(change);
        let all = n.max(1).saturating_mul(self.stream_window);
        // The largest window of HTTP/2 (RFC 9113, section 6.9.1).
        self.session.window(all.clamp(START, i32::MAX as u32));
        if *n == 0 && self.retired.load(Relaxed) {
            self.session.close();
        }
    }
}

impl Deref for PartSession {
    type Target = Session;
    fn deref(&self) -> &Session {
        &self.session
    }
}

struct Entry {
    host: String,
    port: u16,
    session: Arc<PartSession>,
}
impl Entry {
    fn fits(&self, host: &str, port: u16, stream_window: u32) -> bool {
        self.host.eq_ignore_ascii_case(host)
            && self.port == port
            && self.session.stream_window == stream_window
    }
}

/// Live HTTP/2 and HTTP/3 connections for parts, at most one for each origin and window.
#[derive(Default)]
pub(crate) struct MuxPool(Mutex<Vec<Entry>>);

impl MuxPool {
    /// Without those that take no more requests.
    fn entries(&self) -> MutexGuard<'_, Vec<Entry>> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.session.usable() && !e.session.retired.load(Relaxed));
        entries
    }

    pub fn clear(&self) {
        self.entries().clear();
    }

    pub(super) fn get(
        &self,
        host: &str,
        port: u16,
        stream_window: u32,
    ) -> Option<Arc<PartSession>> {
        let entries = self.entries();
        let entry = entries.iter().find(|e| e.fits(host, port, stream_window))?;
        Some(entry.session.clone())
    }

    pub(super) fn put(&self, host: String, port: u16, session: Arc<PartSession>) {
        let mut entries = self.entries();
        entries.retain(|e| !e.fits(&host, port, session.stream_window));
        if entries.len() >= MAX_ORIGINS {
            entries.remove(0);
        }
        entries.push(Entry {
            host,
            port,
            session,
        });
    }
}
