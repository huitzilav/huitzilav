// SPDX-License-Identifier: MPL-2.0
//! HTTP-D59. Only the automatic reader parks an existing stream.
use crate::{BlockCache, IoError, SIDE_LIMIT, StreamReader, sequential::Run, stream::Start};

#[derive(Default)]
pub(crate) struct Parking {
    parked: Option<StreamReader>,
    visit: Run,
    moved: Run,
    failed: bool,
}

impl Parking {
    fn reset_runs(&mut self) {
        self.visit = Run::default();
        self.moved = Run::default();
    }

    pub(crate) fn discard(&mut self) {
        if let Some(mut old) = self.parked.take() {
            old.discard();
        }
    }

    pub(crate) fn read_at(
        &mut self,
        active: &mut StreamReader,
        cache: &BlockCache,
        offset: u64,
        buf: &mut [u8],
        wait: &mut crate::http::ReadWait<'_>,
        start: impl FnOnce(Start<'_>) -> Result<StreamReader, IoError>,
    ) -> Result<usize, IoError> {
        if let Some(n) = cache.read_cached(offset, buf) {
            self.reset_runs();
            return Ok(n);
        }
        self.select(active, cache, offset, wait, start)?;
        let n = if let Some(n) = active.read_ahead(offset, buf, &mut self.visit) {
            n
        } else {
            self.visit = Run::default();
            let result = active.read_at_with_wait(offset, buf, wait);
            self.failed = matches!(result, Err(ref e) if !matches!(e, IoError::Interrupted));
            result?
        };
        if self.parked.is_some() && self.moved.record(offset, n) >= SIDE_LIMIT {
            self.discard();
            active.promote();
        }
        Ok(n)
    }

    fn select(
        &mut self,
        active: &mut StreamReader,
        cache: &BlockCache,
        offset: u64,
        wait: &mut crate::http::ReadWait<'_>,
        start: impl FnOnce(Start<'_>) -> Result<StreamReader, IoError>,
    ) -> Result<(), IoError> {
        let resume = self
            .parked
            .as_ref()
            .is_some_and(|old| old.buffered_range().contains(&offset));
        if !self.failed && !resume && active.wait_for_offset(offset, wait)? {
            return Ok(());
        }

        self.reset_runs();
        cache.cancel_obsolete_fetches();
        let keep = !self.failed && self.parked.is_none() && !active.buffered_range().is_empty();
        if keep {
            active.park();
        } else {
            active.discard();
        }
        self.failed = true;
        if let Some(old) = self.parked.as_ref().filter(|_| resume) {
            *active = start(Start::Resume(old))?;
            self.parked = None;
        } else {
            let next = start(Start::Jump {
                limited: keep || self.parked.is_some(),
            })?;
            let old = std::mem::replace(active, next);
            if keep {
                self.parked = Some(old);
            }
        }
        self.failed = false;
        Ok(())
    }
}
