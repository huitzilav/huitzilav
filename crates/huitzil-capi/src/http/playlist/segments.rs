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
    front: Option<Front>,
    /// How much film lay between the last landing and the end of it (HLS-D51).
    film: Duration,
    /// The last segment that was opened.
    current: u64,
    /// The last one that `film` was told for.
    told: Option<u64>,
    /// The last one of those after that, and how many bytes they have together.
    read: Option<(u64, u64)>,
    /// Bytes per second of film.
    pace: u64,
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
            front: None,
            film: Duration::ZERO,
            current: 0,
            told: None,
            read: None,
            pace: 0,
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
        behind: Option<Front>,
    ) -> Option<Announcement> {
        let previous = self.session.failure.take();
        let wanted = Wanted::Segment {
            range: req.byte_range.is_some(),
            needed,
            turn,
            behind,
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
    fn announce(
        &mut self,
        req: &SegmentRequest<'_>,
        needed: Needed,
        behind: Option<Front>,
    ) -> Option<ConnectionTurn> {
        // One that still waits may do that for an answer that nobody reads any more, or was thought to have time.
        let asked = |a: &Announcement| a.matches(req) && a.pending.has_asked();
        if self.ahead.as_ref().is_some_and(asked) {
            return None;
        }
        let (segment, init) = ConnectionTurn::pair();
        self.ahead = None;
        self.ahead = self.prepare(req, needed, Some(segment), behind);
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
            behind: None,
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
        let turn = self.announce(media, Needed::Soon, None);
        if !known {
            self.init = init.and_then(|i| self.prepare(i, Needed::Soon, turn, None));
        }
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        self.announce(req, Needed::Soon, None);
    }
    fn upcoming_after(&mut self, req: &SegmentRequest<'_>, film: Duration) {
        let needed = if film < ENOUGH_FILM {
            Needed::Soon
        } else {
            Needed::Later
        };
        // HLS-D53. The segment being read comes first. After a landing only the rest of it is played.
        let length = film.saturating_sub(self.film);
        if let Some((_, bytes)) = self.read.take()
            && !length.is_zero()
        {
            self.pace = (bytes as f64 / length.as_secs_f64()) as u64;
        }
        if let Some(front) = &mut self.front {
            front.pace = self.pace;
        }
        (self.film, self.told) = (film, Some(self.current));
        self.announce(req, needed, self.front.clone());
    }
    fn landed(&mut self) {
        self.film = Duration::ZERO;
        // The film begins in the last one now, and what is here of it needs no time any more.
        let missing = |f: &Front| f.size.saturating_sub(f.monitor.stats().bytes_received);
        self.read = Some((self.current, self.front.as_ref().map_or(0, missing)));
        self.told = None;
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
        let turn = self.announce(media, Needed::Soon, None);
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
        let mut announced = self.announced(req);
        // One that still waits is asked for afresh, and that may fail once like the announcement.
        let waits = announced.take_if(|a| !a.pending.has_asked()).is_some();
        let stream = if let Some(a) = announced
            && let Ok(source) = self.session.wait(a.pending, true)
        {
            Stream {
                session: self.session.clone(),
                source,
                range: req.byte_range,
            }
        } else {
            let earlier = self.session.request_error.get();
            match self.fresh(req, None) {
                Err(_) if waits => {
                    self.session.request_error.set(earlier);
                    self.fresh(req, None)?
                }
                answer => answer?,
            }
        };
        if let RequestKind::Media { sequence } = req.kind {
            // After an error or a skip that failed, one is opened again that counts already.
            if self.told.is_none_or(|told| sequence > told) {
                let size = stream.size().unwrap_or(0);
                self.read = match self.read {
                    Some((last, bytes)) if sequence == last => Some((last, bytes)),
                    Some((last, bytes)) if sequence > last => Some((sequence, bytes + size)),
                    _ => Some((sequence, size)),
                };
            }
            self.current = sequence;
            self.front = stream.size().map(|size| Front {
                monitor: stream.source.monitor(),
                size,
                pace: 0,
            });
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
