// SPDX-License-Identifier: MPL-2.0
//! HTTP-D117. Used connections that stay idle while a film plays, for the next skip.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A skip asks for the playlist or init segment and the first media segment.
pub(crate) const COUNT: usize = 2;
/// A film begins with one connection and gets to four: the segment being read and the one after it have one each.
const NEW: usize = 3;

/// Lets a film in parts keep two used HTTP/1.1 connections idle, so that the next skip finds them open
/// (HTTP-D117). Share one between all parts of a film, see
/// [`HttpPart::leave_spares`](crate::HttpPart::leave_spares).
#[derive(Clone, Debug)]
pub struct SpareConnections(Arc<AtomicUsize>);

impl Default for SpareConnections {
    fn default() -> Self {
        Self(Arc::new(AtomicUsize::new(NEW)))
    }
}

impl SpareConnections {
    /// Call when playback begins somewhere else. Up to three more connections may be opened from then on.
    pub fn renew(&self) {
        self.0.store(NEW, Ordering::Relaxed);
    }

    /// Whether one more may be opened, which counts as done.
    pub(crate) fn open_another(&self) -> bool {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
    }
}
