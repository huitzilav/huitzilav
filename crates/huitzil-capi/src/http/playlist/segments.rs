// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_hls::RequestKind;
use huitzil_transport_http::ConnectionTurn;
use std::collections::BTreeMap;

/// Before a segment that may wait for a new connection (HTTP-D117). Players start with less.
const ENOUGH_FILM: Duration = Duration::from_secs(3);

struct Announcement {
    uri: String,
    range: Option<(u64, u64)>,
    kind: RequestKind,
    pending: Pending,
}
impl Announcement {
    fn matches(&self, req: &SegmentRequest<'_>) -> bool {
        self.uri == req.uri && self.range == req.byte_range && self.kind == req.kind
    }
}

pub(crate) struct Fetcher {
    session: Rc<Session>,
    ahead: Option<Announcement>,
    init: Option<Announcement>,
    beside: Option<Beside>,
    /// Of the file that the segment being read is, if it's that whole file.
    size: Option<u64>,
    uri: String,
    /// Whether that address may see the login.
    own: bool,
    imports: Option<BTreeMap<String, String>>,
    reload: Reload,
    cache: Arc<Mutex<Snapshot>>,
    live: bool,
    origin: u64,
    generation: u64,
}
impl Fetcher {
    pub(super) fn new(
        session: Rc<Session>,
        snapshot: &Snapshot,
        cache: Arc<Mutex<Snapshot>>,
    ) -> Self {
        Self {
            session,
            ahead: None,
            init: None,
            beside: None,
            size: None,
            uri: snapshot.uri.clone(),
            own: snapshot.own,
            imports: snapshot.loaded.imports.clone(),
            reload: snapshot.reload,
            cache,
            live: snapshot.live,
            origin: snapshot.loaded.playlist.media_sequence,
            generation: snapshot.generation,
        }
    }

    fn prepare(
        &self,
        req: &SegmentRequest<'_>,
        needed: Needed,
        turn: Option<ConnectionTurn>,
    ) -> Option<Announcement> {
        let previous = self.session.failure.take();
        let wanted = Wanted::Segment {
            range: req.byte_range.is_some(),
            needed,
            turn,
        };
        let pending = self.session.start(req.uri, wanted);
        self.session.failure.set(previous);
        pending.ok().map(|pending| Announcement {
            uri: req.uri.to_owned(),
            range: req.byte_range,
            kind: req.kind,
            pending,
        })
    }
    /// Announce a segment. An init segment that starts with it takes the returned turn, so that
    /// the segment gets the open connection (HTTP-D105).
    fn announce(&mut self, req: &SegmentRequest<'_>, needed: Needed) -> Option<ConnectionTurn> {
        if self.ahead.as_ref().is_some_and(|a| a.matches(req)) {
            return None;
        }
        let (segment, init) = ConnectionTurn::pair();
        self.ahead = None;
        self.ahead = self.prepare(req, needed, Some(segment));
        self.ahead.is_some().then_some(init)
    }
    /// HLS-D48. Takes the announced request if it is this one. A key leaves the others alone, and so
    /// does the segment before the announced one, which is asked for again after an error.
    fn announced(&mut self, req: &SegmentRequest<'_>) -> Option<Announcement> {
        let RequestKind::Media { sequence } = req.kind else {
            return self.init.take_if(|a| a.matches(req));
        };
        self.init = None;
        let next = RequestKind::Media {
            sequence: sequence.saturating_add(1),
        };
        self.ahead
            .take_if(|a| a.kind != next)
            .filter(|a| a.matches(req))
    }
    fn fresh(
        &self,
        req: &SegmentRequest<'_>,
        turn: Option<ConnectionTurn>,
    ) -> Result<Stream, IoError> {
        let wanted = Wanted::Segment {
            range: req.byte_range.is_some(),
            needed: Needed::Now,
            turn,
        };
        let pending = self.session.start(req.uri, wanted)?;
        let source = self.session.wait(pending, false)?;
        Ok(Stream {
            session: self.session.clone(),
            source,
            range: req.byte_range,
        })
    }
}

impl SegmentFetcher for Fetcher {
    type Source = Stream;
    fn upcoming_run(&mut self, init: Option<&SegmentRequest<'_>>, media: &SegmentRequest<'_>) {
        let known = self
            .init
            .as_ref()
            .is_some_and(|a| init.is_some_and(|i| a.matches(i)));
        if !known {
            self.init = None;
        }
        let turn = self.announce(media, Needed::Soon);
        if !known {
            self.init = init.and_then(|i| self.prepare(i, Needed::Soon, turn));
        }
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        self.announce(req, Needed::Soon);
    }
    fn upcoming_after(&mut self, req: &SegmentRequest<'_>, film: Duration) {
        let needed = if film < ENOUGH_FILM {
            Needed::Soon
        } else {
            Needed::Later
        };
        self.announce(req, needed);
    }
    fn landed(&mut self) {
        self.session.parts.spare.renew();
    }
    fn beside(&mut self, req: Option<&SegmentRequest<'_>>) -> bool {
        self.beside = None;
        let Some((req, (at, len))) = req.and_then(|r| Some((r, r.byte_range?))) else {
            return false;
        };
        if self.session.parts.whole_files.load(Ordering::Relaxed) {
            return false;
        }
        let previous = self.session.failure.take();
        let wanted = Wanted::Piece(at..at.saturating_add(len), self.size);
        let pending = self.session.start(req.uri, wanted);
        self.session.failure.set(previous);
        self.beside = pending.ok().map(|p| Beside::new(p, len));
        self.beside.is_some()
    }
    fn take_beside(&mut self, out: &mut Vec<u8>) -> bool {
        let Some(beside) = &mut self.beside else {
            return false;
        };
        let more = beside.take(out);
        if beside.refused() {
            let parts = &self.session.parts;
            parts.whole_files.store(true, Ordering::Relaxed);
        }
        more
    }
    fn open_init(
        &mut self,
        init: &SegmentRequest<'_>,
        media: &SegmentRequest<'_>,
    ) -> Result<Stream, IoError> {
        let turn = self.announce(media, Needed::Soon);
        if let Some(a) = self.init.take()
            && a.matches(init)
            && let Ok(source) = self.session.wait(a.pending, true)
        {
            return Ok(Stream {
                session: self.session.clone(),
                source,
                range: init.byte_range,
            });
        }
        self.fresh(init, turn)
    }
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Stream, IoError> {
        let stream = if let Some(a) = self.announced(req)
            && let Ok(source) = self.session.wait(a.pending, true)
        {
            Stream {
                session: self.session.clone(),
                source,
                range: req.byte_range,
            }
        } else {
            self.fresh(req, None)?
        };
        if matches!(req.kind, RequestKind::Media { .. }) {
            self.size = stream.source.size().filter(|_| req.byte_range.is_none());
        }
        Ok(stream)
    }
    fn reload(&mut self) -> Result<Option<Reloaded>, IoError> {
        self.session.poll()?;
        let trusted = self.session.trusted.get();
        let result = if self.live {
            let Ok(mut snapshot) = self.cache.try_lock() else {
                return Ok(None);
            };
            if self.generation == snapshot.generation {
                snapshot.update(&self.session)?;
            }
            self.session.trusted.set(trusted && snapshot.trusted);
            if self.generation == snapshot.generation {
                return Ok(None);
            }
            self.generation = snapshot.generation;
            snapshot.latest()
        } else {
            if !self.reload.begin(Instant::now()) {
                return Ok(None);
            }
            let session = &self.session;
            let (list, ok) = session.reload(&self.uri, self.own, self.imports.as_ref())?;
            session.trusted.set(trusted && ok);
            self.reload.loaded(list.target_duration, reload::end(&list));
            if list.media_sequence > self.origin {
                // This film just observed the first slide on a previously growing list.
                let mut snapshot = self.cache.lock().unwrap();
                self.live = true;
                if !snapshot.live {
                    snapshot.reload = self.reload;
                    snapshot.trusted &= ok;
                    snapshot.publish(list);
                    self.generation = snapshot.generation;
                    if self.session.trusted.get() != trusted {
                        self.ahead = None;
                        self.init = None;
                    }
                    return Ok(Some(snapshot.latest()));
                }
            }
            Reloaded::List(Box::new(list))
        };
        if self.session.trusted.get() != trusted {
            self.ahead = None;
            self.init = None;
        }
        Ok(Some(result))
    }
}

pub(crate) struct Stream {
    session: Rc<Session>,
    source: HttpSource,
    range: Option<(u64, u64)>,
}
impl ByteSource for Stream {
    fn size(&self) -> Option<u64> {
        self.range
            .map(|(_, len)| len)
            .or_else(|| self.source.size())
    }
    fn seekable(&self) -> bool {
        self.source.seekable()
    }
    fn aborted(&self) -> bool {
        self.session.poll().is_err()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let (base, length) = self.range.unwrap_or((0, u64::MAX));
        let n = length.saturating_sub(offset).min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let at = base.checked_add(offset).ok_or(IoError::UnexpectedEof)?;
        self.session.read(&mut self.source, at, &mut buf[..n])
    }
}

#[cfg(test)]
mod tests;
