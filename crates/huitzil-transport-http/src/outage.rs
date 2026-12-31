// SPDX-License-Identifier: MPL-2.0
//! HTTP-D57. Each GET remembers the last outage, including on pooled sockets.
use std::cell::RefCell;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

impl crate::SharedReader {
    /// Simulate a connection loss for this file and its parts until disabled (only with debug assertions or the
    /// feature `outage`).
    pub fn set_outage(&self, enabled: bool) {
        // Odd generations are offline. A toggle invalidates earlier connections.
        let _ = self
            .cancel
            .outage
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                ((n & 1 != 0) != enabled).then(|| n.wrapping_add(1))
            });
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Request(Arc<AtomicU64>, u64);

thread_local! {
    static CURRENT: RefCell<Option<Request>> = const { RefCell::new(None) };
}

pub(crate) struct Guard(Option<Request>);
impl Drop for Guard {
    fn drop(&mut self) {
        CURRENT.replace(self.0.take());
    }
}

impl Request {
    /// `None` during an outage.
    pub fn new(cancel: &crate::http::CancelInner) -> Option<Self> {
        let generation = cancel.outage.load(Ordering::Acquire);
        (generation & 1 == 0).then(|| Self(cancel.outage.clone(), generation))
    }

    pub fn begin(cancel: &crate::http::CancelInner) -> Result<Guard, ureq::Error> {
        let request = Self::new(cancel).ok_or(ureq::Error::ConnectionFailed)?;
        Ok(Guard(CURRENT.replace(cancel.shared.then_some(request))))
    }

    pub fn current() -> Option<Self> {
        CURRENT.with_borrow(Clone::clone)
    }

    pub fn check(&self) -> Result<(), ureq::Error> {
        if self.0.load(Ordering::Acquire) != self.1 {
            return Err(ureq::Error::ConnectionFailed);
        }
        Ok(())
    }
}
