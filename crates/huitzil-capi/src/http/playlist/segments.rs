// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_hls::RequestKind;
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
    uri: String,
    effective: Option<String>,
    imports: Option<BTreeMap<String, String>>,
    reload: Reload,
}
impl Fetcher {
    pub(super) fn new(session: Rc<Session>, loaded: &LoadedPlaylist, reload: Reload) -> Self {
        Self {
            session,
            ahead: None,
            uri: loaded.playlist.uri.clone(),
            effective: None,
            imports: loaded.imports.clone(),
            reload,
        }
    }

    fn fresh(&self, req: &SegmentRequest<'_>) -> Result<Stream, IoError> {
        let pending = self
            .session
            .start(req.uri, req.byte_range.is_some(), false)?;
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
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        if self.ahead.as_ref().is_some_and(|a| a.matches(req)) {
            return;
        }
        self.ahead = None;
        let previous = self.session.failure.take();
        let pending = self.session.start(req.uri, req.byte_range.is_some(), true);
        self.session.failure.set(previous);
        self.ahead = pending.ok().map(|pending| Announcement {
            uri: req.uri.to_owned(),
            range: req.byte_range,
            kind: req.kind,
            pending,
        });
    }
    fn open_init(
        &mut self,
        init: &SegmentRequest<'_>,
        media: &SegmentRequest<'_>,
    ) -> Result<Stream, IoError> {
        self.upcoming(media);
        self.fresh(init)
    }
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Stream, IoError> {
        if let Some(a) = self.ahead.take()
            && a.matches(req)
            && let Ok(source) = self.session.wait(a.pending, true)
        {
            return Ok(Stream {
                session: self.session.clone(),
                source,
                range: req.byte_range,
            });
        }
        self.fresh(req)
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        self.session.poll()?;
        if !self.reload.begin(Instant::now()) {
            return Ok(None);
        }
        let trusted = self.session.trusted.get();
        let response = self.session.fetch(&self.uri, false)?;
        if self.session.trusted.get() != trusted {
            self.ahead = None;
        }
        self.effective = response.effective_uri;
        let parsed = huitzil_hls::parse_with_options(
            &response.bytes,
            self.effective.as_deref().unwrap_or(&self.uri),
            self.imports.as_ref(),
            &Limits::default(),
        )
        .map_err(|e| self.session.fail(e.into()))?;
        let Playlist::Media(list) = parsed.playlist else {
            return Err(self.session.fail(Status::Data));
        };
        self.reload
            .loaded(list.target_duration, list.segments.len());
        Ok(Some(response.bytes))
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
