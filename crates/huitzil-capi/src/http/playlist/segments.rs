// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_hls::RequestKind;
use huitzil_transport_http::ConnectionTurn;
use std::collections::BTreeMap;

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
    uri: String,
    effective: Option<String>,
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
            uri: snapshot.uri.clone(),
            effective: None,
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
        turn: Option<ConnectionTurn>,
    ) -> Option<Announcement> {
        let previous = self.session.failure.take();
        let pending = self
            .session
            .start(req.uri, req.byte_range.is_some(), true, turn);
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
    fn announce(&mut self, req: &SegmentRequest<'_>) -> Option<ConnectionTurn> {
        if self.ahead.as_ref().is_some_and(|a| a.matches(req)) {
            return None;
        }
        let (segment, init) = ConnectionTurn::pair();
        self.ahead = None;
        self.ahead = self.prepare(req, Some(segment));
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
        let pending = self
            .session
            .start(req.uri, req.byte_range.is_some(), false, turn)?;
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
        let turn = self.announce(media);
        if !known {
            self.init = init.and_then(|i| self.prepare(i, turn));
        }
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        self.announce(req);
    }
    fn open_init(
        &mut self,
        init: &SegmentRequest<'_>,
        media: &SegmentRequest<'_>,
    ) -> Result<Stream, IoError> {
        let turn = self.announce(media);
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
        if let Some(a) = self.announced(req)
            && let Ok(source) = self.session.wait(a.pending, true)
        {
            return Ok(Stream {
                session: self.session.clone(),
                source,
                range: req.byte_range,
            });
        }
        self.fresh(req, None)
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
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
            let response = snapshot.latest.as_ref().ok_or(IoError::UnexpectedEof)?;
            self.effective = response.effective_uri.clone();
            Some(response.bytes.clone())
        } else {
            if !self.reload.begin(Instant::now()) {
                return Ok(None);
            }
            let response = self.session.fetch(&self.uri, false)?;
            let list = self
                .session
                .parse_reload(&response, &self.uri, self.imports.as_ref())?;
            self.reload.loaded(list.target_duration, reload::end(&list));
            self.effective = response.effective_uri.clone();
            if list.media_sequence > self.origin {
                // This film just observed the first slide on a previously growing list.
                let mut snapshot = self.cache.lock().unwrap();
                self.live = true;
                if !snapshot.live {
                    snapshot.reload = self.reload;
                    snapshot.trusted &= self.session.trusted.get();
                    let bytes = response.bytes.clone();
                    snapshot.publish(response, list);
                    self.generation = snapshot.generation;
                    if self.session.trusted.get() != trusted {
                        self.ahead = None;
                        self.init = None;
                    }
                    return Ok(Some(bytes));
                }
            }
            Some(response.bytes)
        };
        if self.session.trusted.get() != trusted {
            self.ahead = None;
            self.init = None;
        }
        Ok(result)
    }
    fn reload_uri(&self) -> Option<&str> {
        self.effective.as_deref()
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
