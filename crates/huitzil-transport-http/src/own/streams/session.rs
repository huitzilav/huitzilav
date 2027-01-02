// SPDX-License-Identifier: MPL-2.0
//! HTTP-D83. A connection speaks HTTP/2 or HTTP/3. Everything above it treats both the same.
use crate::h2::{self, Echo, Sink, StreamError};
use bytes::Bytes;
use http::{Request, Version};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(crate) enum Session {
    H2(Arc<h2::Session>),
    #[cfg(feature = "http3")]
    H3(Arc<crate::h3::Session>),
}

macro_rules! either {
    ($self:ident, $s:ident => $call:expr) => {
        match $self {
            Self::H2($s) => $call,
            #[cfg(feature = "http3")]
            Self::H3($s) => $call,
        }
    };
}

impl Session {
    pub fn quic(&self) -> bool {
        self.version() == Version::HTTP_3
    }
    pub fn version(&self) -> Version {
        match self {
            Self::H2(_) => Version::HTTP_2,
            #[cfg(feature = "http3")]
            Self::H3(_) => Version::HTTP_3,
        }
    }
    pub fn request(
        &self,
        request: Request<()>,
        body: Option<Bytes>,
        sink: Box<dyn Sink>,
    ) -> Result<usize, StreamError> {
        either!(self, s => s.request(request, body, sink))
    }
    pub fn cancel(&self, id: usize) {
        either!(self, s => s.cancel(id))
    }
    pub fn idle(&self, until: Instant) -> bool {
        either!(self, s => s.idle(until))
    }
    /// It was made for another film.
    #[cfg_attr(not(feature = "http3"), allow(unused_variables))]
    pub(in crate::own) fn count_for(&self, film: &crate::own::File) {
        #[cfg(feature = "http3")]
        if let Self::H3(s) = self {
            s.count_for(&film.stats);
        }
    }
    /// Nobody needs the film's next bytes soon (HTTP-D90). HTTP/3 has its own rule.
    pub fn calm(&self, calm: bool) {
        match self {
            Self::H2(s) => s.calm(calm),
            #[cfg(feature = "http3")]
            Self::H3(_) => {}
        }
    }
    pub fn window(&self, bytes: u32) {
        either!(self, s => s.window(bytes))
    }
    /// HTTP-D123.
    pub fn follow(&self) {
        either!(self, s => s.follow())
    }
    pub fn wake(&self) {
        either!(self, s => s.wake())
    }
    pub fn ping(&self) {
        either!(self, s => s.ping())
    }
    pub fn echo(&self) -> Option<Echo> {
        either!(self, s => s.echo())
    }
    /// Only over HTTP/3.
    #[cfg(feature = "http3")]
    pub fn last_ping(&self) -> Option<crate::h3::Answered> {
        match self {
            Self::H2(_) => None,
            Self::H3(s) => s.last_ping(),
        }
    }
    pub fn watch(&self) {
        either!(self, s => s.watch())
    }
    pub fn pause(&self) -> Duration {
        either!(self, s => s.pause())
    }
    pub fn usable(&self) -> bool {
        either!(self, s => s.usable())
    }
    pub fn max_streams(&self) -> usize {
        either!(self, s => s.max_streams())
    }
    pub fn received(&self) -> u64 {
        either!(self, s => s.received())
    }
    pub fn line(&self) -> Arc<crate::part::Line> {
        either!(self, s => s.line())
    }
    #[cfg(feature = "http3")]
    pub fn counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        either!(self, s => s.counter())
    }
    pub fn last_activity(&self) -> Instant {
        either!(self, s => s.last_activity())
    }
    pub fn close(&self) {
        either!(self, s => s.close())
    }
}
