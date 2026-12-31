// SPDX-License-Identifier: MPL-2.0
//! CAPI-D55. A film from a playlist over a reader of the host's own. Only for Rust: the packet source.
use super::playlist::{Download, Stop};
use super::*;
use huitzil_transport_http::TransportStats;
use std::time::Instant;

/// The lists and segments of one film. The reader's headers, login, retries and buffer count for all
/// of them, and its outage switch cuts them. The reader itself isn't opened.
pub struct ListDownload {
    reader: Arc<SharedReader>,
    download: Download,
    stop: Stop,
}

impl ListDownload {
    /// `allowed` is asked for every address before a request, the reader's own included. It isn't asked
    /// where a redirect leads. There the login stays away from other hosts (HTTP-D50).
    pub fn new(
        reader: Arc<SharedReader>,
        allowed: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            reader,
            download: Download::restricted(allowed),
            stop: Stop::default(),
        }
    }

    /// As `huitzil_open_http`, on one thread at a time. The first call loads the lists. After
    /// `HUITZIL_E_NOT_READY` the next one asks for them again once that is due.
    /// Until the handle is destroyed, interrupt it here instead of with `huitzil_interrupt`.
    ///
    /// # Safety
    /// The pointers are those of `huitzil_open_http`.
    pub unsafe fn open(
        &self,
        allocator: *const Allocator,
        config: *const Config,
        out: *mut *mut Handle,
    ) -> i32 {
        let asked = Instant::now();
        guard(|| {
            check(out)?;
            let mut context = OpenContext::new(allocator, config)?;
            context.flag = self.stop.flag.clone();
            context.network = Some(self.stop.interrupt.clone());
            if !self.download.is_loaded() {
                let (reader, stop) = (self.reader.clone(), self.stop.clone());
                let url = self.reader.url();
                self.download.load(reader, url, HUITZIL_FORMAT_HLS, stop)?;
            }
            self.download.open(self.reader.clone(), context, asked, out)
        })
    }

    /// Ends all waits with `HUITZIL_E_ABORTED` until it is taken back. For one thread at a time.
    pub fn interrupt(&self, on: bool) {
        let Stop { flag, interrupt } = &self.stop;
        if on {
            flag.store(true, Ordering::Relaxed);
            interrupt.interrupt();
        } else {
            interrupt.rearm();
            flag.store(false, Ordering::Relaxed);
        }
    }

    /// Ends all requests for good.
    pub fn close(&self) {
        self.download.close();
    }

    /// The sum of all requests.
    pub fn stats(&self) -> TransportStats {
        self.download.stats()
    }

    /// Why the latest request failed. Clear again after one that worked.
    pub fn last_error(&self) -> Option<HttpErrorKind> {
        self.download.last_error()
    }

    /// The same as a number: an HTTP status, one of `HUITZIL_HTTP_*` as a negative number, or 0.
    pub fn error_number(&self) -> i64 {
        match reason(self.last_error()) {
            (HUITZIL_HTTP_STATUS, status) => status.into(),
            (reason, _) => -i64::from(reason),
        }
    }

    /// When a list was last asked for.
    pub fn last_list(&self) -> Option<Instant> {
        self.download.last_list()
    }
}
