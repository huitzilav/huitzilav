// SPDX-License-Identifier: MPL-2.0
//! PKS-D36. The film of a list reads through the host's calls or over our own network. The worker
//! treats both alike.
use crate::net::{Bridge, Host};
use huitzil::ffi::{self, Allocator, Handle};
use std::time::{Duration, Instant};
#[cfg(feature = "http")]
use std::{cell::Cell, sync::Arc};

/// How late the request for a list may be while the film is paused.
#[cfg(feature = "http")]
const LOOK: Duration = Duration::from_secs(1);

pub enum Network {
    Calls(Host),
    #[cfg(feature = "http")]
    Own(Arc<huitzil::ListDownload>),
}
impl Network {
    /// Serialized under the source's lock, and only the seeking thread takes it back.
    pub fn interrupt(&self, on: bool) {
        match self {
            Self::Calls(host) => host.interrupt(on),
            #[cfg(feature = "http")]
            Self::Own(lists) => lists.interrupt(on),
        }
    }
    /// The worker has ended.
    pub fn released(&self) {
        match self {
            Self::Calls(host) => host.released(),
            #[cfg(feature = "http")]
            Self::Own(lists) => lists.close(),
        }
    }
    pub fn link(&self) -> Link<'_> {
        match self {
            Self::Calls(host) => Link::Calls(Bridge::new(host)),
            #[cfg(feature = "http")]
            Self::Own(lists) => Link::Own {
                lists,
                refreshed: Cell::new(Instant::now()),
            },
        }
    }
}

/// The worker's side. Handles borrow it until they are destroyed.
pub enum Link<'a> {
    Calls(Bridge<'a>),
    #[cfg(feature = "http")]
    Own {
        lists: &'a huitzil::ListDownload,
        refreshed: Cell<Instant>,
    },
}
impl Link<'_> {
    /// # Safety
    /// As for `huitzil_open_hls`. The link has to stay where it is until the handle is destroyed.
    pub unsafe fn open(
        &self,
        separate_audio: bool,
        allocator: &Allocator,
        config: &ffi::Config,
        out: &mut *mut Handle,
    ) -> i32 {
        match self {
            // SAFETY: The descriptors are copied, and the caller keeps the bridge in place.
            Self::Calls(b) => unsafe {
                ffi::huitzil_open_hls(
                    b.uri().as_ptr(),
                    &b.io(separate_audio),
                    allocator,
                    config,
                    out,
                )
            },
            // SAFETY: As above.
            #[cfg(feature = "http")]
            Self::Own { lists, .. } => unsafe { lists.open(allocator, config, out) },
        }
    }
    /// The next requests are for the place where the film begins or goes on.
    pub fn positioning(&self) {
        match self {
            Self::Calls(b) => b.positioning(),
            #[cfg(feature = "http")]
            Self::Own { .. } => {}
        }
    }
    pub fn discard(&self) {
        match self {
            Self::Calls(b) => b.discard(),
            #[cfg(feature = "http")]
            Self::Own { .. } => {}
        }
    }
    pub fn panicked(&self) -> bool {
        match self {
            Self::Calls(b) => b.panic.get(),
            #[cfg(feature = "http")]
            Self::Own { .. } => false,
        }
    }
    /// Why a request failed, for `net_error`.
    pub fn error(&self) -> i64 {
        match self {
            Self::Calls(b) => b.error.get(),
            #[cfg(feature = "http")]
            Self::Own { lists, .. } => lists.error_number(),
        }
    }
    /// Our own network forgets it with the next request that works.
    pub fn clear_error(&self) {
        match self {
            Self::Calls(b) => b.error.set(0),
            #[cfg(feature = "http")]
            Self::Own { .. } => {}
        }
    }
    /// Whether a list was asked for since then, or was at least due.
    pub fn asked_since(&self, start: Instant) -> bool {
        match self {
            Self::Calls(b) => b.last_list.get() >= start,
            #[cfg(feature = "http")]
            Self::Own { lists, .. } => lists.last_list().is_some_and(|asked| asked >= start),
        }
    }
    /// When a paused live film looks for a newer list. Our own network knows itself when the next
    /// request is due (CAPI-D47), and until then a look costs nothing.
    pub fn next_refresh(&self, interval: Duration) -> Instant {
        match self {
            Self::Calls(b) => b.last_list.get() + interval,
            #[cfg(feature = "http")]
            Self::Own { refreshed, .. } => refreshed.get() + interval.min(LOOK),
        }
    }
    pub fn refreshing(&self, now: Instant) {
        match self {
            Self::Calls(b) => b.last_list.set(now),
            #[cfg(feature = "http")]
            Self::Own { refreshed, .. } => refreshed.set(now),
        }
    }
}

#[cfg(all(test, feature = "http"))]
#[test]
fn a_paused_film_looks_soon_enough() {
    use huitzil_transport_http::{HttpClient, HttpConfig, SharedReader};
    let client = HttpClient::new(&Default::default()).unwrap();
    let reader = SharedReader::new(&client, HttpConfig::new("http://localhost/list"));
    let lists = huitzil::ListDownload::new(Arc::new(reader), |_| true);
    let network = Network::Own(Arc::new(lists));
    let link = network.link();
    let now = Instant::now();
    link.refreshing(now);
    for (interval, wait) in [(5000, 1000), (250, 250)] {
        let next = link.next_refresh(Duration::from_millis(interval));
        assert_eq!(next, now + Duration::from_millis(wait));
    }
    assert!(!link.asked_since(now));
}
