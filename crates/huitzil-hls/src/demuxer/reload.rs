// SPDX-License-Identifier: MPL-2.0
use super::*;

#[derive(Default)]
pub(super) struct Diagnostics(pub(super) Vec<Diagnostic>);
impl From<Vec<Diagnostic>> for Diagnostics {
    fn from(mut v: Vec<Diagnostic>) -> Self {
        v.truncate(1024);
        Self(v)
    }
}
impl std::ops::Deref for Diagnostics {
    type Target = [Diagnostic];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Diagnostics {
    pub(super) fn truncate(&mut self, n: usize) {
        self.0.truncate(n);
    }
    pub(super) fn push(&mut self, d: Diagnostic) {
        if self.len() < 1024 {
            self.0.push(d);
        }
    }
    pub(super) fn extend(&mut self, v: Vec<Diagnostic>) {
        self.0.extend(v.into_iter().take(1024 - self.len()));
    }
}

impl<F: SegmentFetcher> SharedChain<F> {
    // Preserve the HLS error through the container's ByteSource interface.
    pub(super) fn signal(&mut self, error: Error) -> IoError {
        if let Error::Io(e) = error {
            return e;
        }
        let msg = error.to_string();
        self.pending_event = Some(error);
        IoError::Other(msg)
    }

    pub(super) fn refresh(&mut self) -> Result<bool, Error> {
        if self.playlist.end_list {
            return Ok(false);
        }
        let Some(reloaded) = self.fetcher.reload()? else {
            return Ok(false);
        };
        self.reloads += 1;
        let mut p = match reloaded {
            Reloaded::Bytes(bytes) => self.parse(&bytes)?,
            Reloaded::List(list) => *list,
        };
        let diagnostics = std::mem::take(&mut p.diagnostics);
        let end = self.playlist.end();
        let changed = self.playlist.merge(p, self.seg_idx)?;
        self.diagnostics.extend(diagnostics);
        if self.seg_idx == end
            && let Some(run) = self.playlist.run(end)
        {
            self.run_ended = run != self.run;
        }
        Ok(changed)
    }

    fn parse(&self, bytes: &[u8]) -> Result<MediaPlaylist, IoError> {
        let uri = self.fetcher.reload_uri().unwrap_or(&self.playlist.uri);
        let parsed = parse_with_options(bytes, uri, self.imports.as_ref(), &self.limits)
            .map_err(|e| IoError::Other(e.to_string()))?;
        match parsed.playlist {
            Playlist::Media(list) => Ok(list),
            _ => Err(IoError::Other(
                "reloaded playlist is not a media playlist".into(),
            )),
        }
    }

    pub(super) fn try_reload_event(&mut self) -> Result<bool, IoError> {
        let end = self.playlist.end();
        self.refresh().map_err(|e| self.signal(e))?;
        if self.playlist.end() > end {
            Ok(true)
        } else if self.playlist.end_list {
            Ok(false)
        } else {
            self.hint_boundary().map(|_| false)
        }
    }

    // HLS-D37. Only a missing segment outside the window changes HLS-D17.
    pub(super) fn segment_error(&mut self, error: IoError) -> IoError {
        // What is wrong with the segment itself stays so with a newer list.
        if matches!(error, IoError::Interrupted | IoError::Aborted) || self.pending_event.is_some()
        {
            return error;
        }
        if self.seg_idx >= self.playlist.first() && self.playlist.rolling() {
            match self.refresh() {
                // Without a list the segment's own error stands.
                Ok(_) => {}
                Err(Error::Io(e)) if !matches!(e, IoError::Interrupted | IoError::Aborted) => {}
                Err(e) => return self.signal(e),
            }
        }
        if self.seg_idx < self.playlist.first() {
            self.signal(Error::BehindWindow)
        } else {
            error
        }
    }
}
