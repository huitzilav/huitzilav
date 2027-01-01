// SPDX-License-Identifier: MPL-2.0
//! One demuxer and packet path for callback and HTTP films.
use super::*;
#[cfg(feature = "http")]
use crate::http::playlist;
use std::time::Duration;

pub(crate) enum Owner {
    Host(Rc<Host>),
    #[cfg(feature = "http")]
    Network(Rc<playlist::Session>),
}
impl Owner {
    pub(super) fn poll(&self) -> Result<(), IoError> {
        match self {
            Self::Host(h) => h.poll(),
            #[cfg(feature = "http")]
            Self::Network(s) => s.poll(),
        }
    }
    pub(super) fn result<T>(&self, result: Result<T, HlsError>) -> Result<T, Status> {
        match self {
            Self::Host(h) => h.result(result),
            #[cfg(feature = "http")]
            Self::Network(s) => s.result(result),
        }
    }
}

pub(crate) enum Parts {
    Host(Box<Fetcher>),
    #[cfg(feature = "http")]
    Network(Box<playlist::Fetcher>),
}
impl SegmentFetcher for Parts {
    type Source = Part;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Part, IoError> {
        match self {
            Self::Host(h) => h.open(req).map(Part::Host),
            #[cfg(feature = "http")]
            Self::Network(s) => s.open(req).map(|s| Part::Network(Box::new(s))),
        }
    }
    fn open_init(
        &mut self,
        init: &SegmentRequest<'_>,
        media: &SegmentRequest<'_>,
    ) -> Result<Part, IoError> {
        match self {
            Self::Host(h) => h.open_init(init, media).map(Part::Host),
            #[cfg(feature = "http")]
            Self::Network(s) => s.open_init(init, media).map(|s| Part::Network(Box::new(s))),
        }
    }
    fn upcoming_run(&mut self, init: Option<&SegmentRequest<'_>>, media: &SegmentRequest<'_>) {
        match self {
            Self::Host(h) => h.upcoming_run(init, media),
            #[cfg(feature = "http")]
            Self::Network(s) => s.upcoming_run(init, media),
        }
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        match self {
            Self::Host(h) => h.upcoming(req),
            #[cfg(feature = "http")]
            Self::Network(s) => s.upcoming(req),
        }
    }
    fn upcoming_after(&mut self, req: &SegmentRequest<'_>, film: Duration) {
        match self {
            Self::Host(h) => h.upcoming_after(req, film),
            #[cfg(feature = "http")]
            Self::Network(s) => s.upcoming_after(req, film),
        }
    }
    fn landed(&mut self) {
        match self {
            Self::Host(h) => h.landed(),
            #[cfg(feature = "http")]
            Self::Network(s) => s.landed(),
        }
    }
    fn beside(&mut self, req: Option<&SegmentRequest<'_>>) -> bool {
        match self {
            Self::Host(h) => h.beside(req),
            #[cfg(feature = "http")]
            Self::Network(s) => s.beside(req),
        }
    }
    fn take_beside(&mut self, out: &mut Vec<u8>) -> bool {
        match self {
            Self::Host(h) => h.take_beside(out),
            #[cfg(feature = "http")]
            Self::Network(s) => s.take_beside(out),
        }
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        match self {
            Self::Host(h) => h.reload_playlist(),
            #[cfg(feature = "http")]
            Self::Network(s) => s.reload_playlist(),
        }
    }
    fn reload(&mut self) -> Result<Option<huitzil_hls::Reloaded>, IoError> {
        match self {
            Self::Host(h) => h.reload(),
            #[cfg(feature = "http")]
            Self::Network(s) => s.reload(),
        }
    }
    fn reload_uri(&self) -> Option<&str> {
        match self {
            Self::Host(h) => h.reload_uri(),
            #[cfg(feature = "http")]
            Self::Network(s) => s.reload_uri(),
        }
    }
}
pub(crate) enum Part {
    Host(Stream),
    #[cfg(feature = "http")]
    Network(Box<playlist::Stream>),
}
impl Part {
    fn source(&self) -> &dyn ByteSource {
        match self {
            Self::Host(h) => h,
            #[cfg(feature = "http")]
            Self::Network(s) => s.as_ref(),
        }
    }
}
impl ByteSource for Part {
    fn size(&self) -> Option<u64> {
        self.source().size()
    }
    fn seekable(&self) -> bool {
        self.source().seekable()
    }
    fn aborted(&self) -> bool {
        self.source().aborted()
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        match self {
            Self::Host(h) => h.read_at(off, buf),
            #[cfg(feature = "http")]
            Self::Network(s) => s.read_at(off, buf),
        }
    }
}
