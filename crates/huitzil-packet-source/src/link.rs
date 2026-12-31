// SPDX-License-Identifier: MPL-2.0
//! PKS-D36. The film of a list reads through the host's calls or over our own network. The worker
//! treats both alike.
use crate::net::{Bridge, Host};
use huitzil::ffi::{self, Allocator, Handle};
use std::time::Instant;
#[cfg(feature = "http")]
use std::{cell::Cell, sync::Arc};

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
    /// When a list was last asked for, or when that was last due.
    pub fn last_list(&self) -> Instant {
        match self {
            Self::Calls(b) => b.last_list.get(),
            #[cfg(feature = "http")]
            Self::Own { lists, refreshed } => {
                let due = refreshed.get();
                lists.last_list().map_or(due, |asked| asked.max(due))
            }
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
