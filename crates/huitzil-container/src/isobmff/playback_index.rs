// SPDX-License-Identifier: MPL-2.0
//! MP4-D37. Prepare initial cursors and schedule index reads during playback.
use super::{
    Allocator, ByteSource, Error, HintPriority, IoError, Mp4Demuxer, TransportHint, runs::Context,
};
use super::{Diagnostic, StblCursor, TrackKind, boxes::MovieTrack, paged_index::Pages, runs::Runs};
use std::collections::HashMap;

pub(super) const STEP: u64 = 64 * 1024;
const START: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    id: u32,
    composition: bool,
    offset: u64,
    len: u64,
}

enum Preparation {
    All,
    One(u32),
    Ready,
}

pub(super) struct Playback {
    preparation: Preparation,
    due: u64,
    pending: Option<Request>,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            preparation: Preparation::All,
            due: START,
            pending: None,
        }
    }
}

impl Playback {
    pub fn schedule(&mut self, id: u32) {
        self.preparation = Preparation::One(id);
    }
}

impl<S: ByteSource, A: Allocator> Mp4Demuxer<S, A> {
    // MP4-D43. Pages can be evicted, but decoded run prefixes stay in memory.
    pub(super) fn keep_index(&mut self) {
        let Some(primary) = self.primary_track_id() else {
            return;
        };
        let order =
            std::iter::once(&primary).chain(self.track_order.iter().filter(|&&id| id != primary));
        for id in order {
            let ts = &self.track_states[id];
            let Some(pages) = ts.stbl_cursor.pages() else {
                continue;
            };
            let mut ranges = [
                pages.sizes.as_ref().and_then(|p| p.keep_range()),
                pages.chunks.as_ref().and_then(|p| p.keep_range()),
                ts.runs
                    .composition
                    .as_ref()
                    .and_then(|r| r.remaining_range(8)),
                ts.runs.chunks.as_ref().and_then(|r| r.remaining_range(12)),
            ];
            ranges.sort_unstable();
            let mut ranges = ranges.into_iter().flatten();
            let Some((mut offset, len)) = ranges.next() else {
                continue;
            };
            let mut end = offset + len;
            for (start, len) in ranges {
                if start.saturating_sub(end) > 256 * 1024 {
                    self.reader.emit_hint(TransportHint::Keep {
                        offset,
                        len: end - offset,
                    });
                    offset = start;
                }
                end = end.max(start + len);
            }
            self.reader.emit_hint(TransportHint::Keep {
                offset,
                len: end - offset,
            });
        }
    }

    pub(super) fn prepare_playback(&mut self) -> Result<(), Error> {
        match self.playback.preparation {
            Preparation::Ready => return Ok(()),
            Preparation::One(id) => self.prepare_track(id)?,
            Preparation::All => {
                let allowance = self
                    .track_states
                    .values()
                    .map(|ts| ts.runs.growth_allowance())
                    .sum();
                let available = self.remaining.saturating_sub(allowance);
                let mut spare = available;
                for id in &self.track_order {
                    self.track_states
                        .get_mut(id)
                        .unwrap()
                        .stbl_cursor
                        .reserve_playback(&mut spare);
                }
                self.remaining -= available - spare;
                for i in 0..self.track_order.len() {
                    self.prepare_track(self.track_order[i])?;
                }
            }
        }
        // Leave the request pending on error so no peek can skip a missing page.
        self.playback.preparation = Preparation::Ready;
        Ok(())
    }

    fn prepare_track(&mut self, id: u32) -> Result<(), Error> {
        let ts = self.track_states.get_mut(&id).unwrap();
        if ts.stbl_cursor.is_exhausted() || !ts.stbl_cursor.paged() {
            return Ok(());
        }
        let mut ctx = Context {
            background: false,
            batch: None,
            source: &mut self.reader.source,
            diagnostics: &mut self.diagnostics,
            remaining: &mut self.remaining,
            limit: self.limits.max_box_size,
            id,
        };
        let idx = ts.stbl_cursor.next_index();
        ts.runs
            .composition_to(&mut ctx, &mut ts.sample_table, idx)?;
        ts.runs.chunks_to(&mut ctx, &mut ts.sample_table, idx)?;
        ts.stbl_cursor.prepare(ctx.source, false)?;
        ts.stbl_cursor.schedule_check(&ts.runs);
        Ok(())
    }

    fn next_prefix(&self) -> Option<Request> {
        for &id in &self.track_order {
            let ts = self.track_states.get(&id)?;
            for (composition, run, width) in [
                (true, &ts.runs.composition, 8),
                (false, &ts.runs.chunks, 12),
            ] {
                if let Some((offset, len)) =
                    run.as_ref().and_then(|run| run.background_range(width))
                {
                    return Some(Request {
                        id,
                        composition,
                        offset,
                        len,
                    });
                }
            }
        }
        None
    }

    fn extend_prefix(&mut self, request: Request) -> Result<(), Error> {
        let ts = self.track_states.get_mut(&request.id).unwrap();
        let mut ctx = Context {
            batch: None,
            background: true,
            source: &mut self.reader.source,
            diagnostics: &mut self.diagnostics,
            remaining: &mut self.remaining,
            limit: self.limits.max_box_size,
            id: request.id,
        };
        if request.composition {
            ts.runs.composition_to(&mut ctx, &mut ts.sample_table, 0)
        } else {
            ts.runs.chunks_to(&mut ctx, &mut ts.sample_table, 0)
        }
    }

    pub(super) fn playback_index(&mut self) -> Result<(), Error> {
        if self.stbl_done || self.bytes_since_reset < self.playback.due {
            return Ok(());
        }
        let next = self.next_prefix();
        if let Some(request) = self.playback.pending
            && Some(request) == next
        {
            if !self.reader.source.resident(request.offset, request.len) {
                self.playback.due = self.bytes_since_reset.saturating_add(256 * 1024);
                return Ok(());
            }
            match self.extend_prefix(request) {
                Err(e @ Error::Io(IoError::Aborted)) => return Err(e),
                Err(Error::LimitExceeded { .. } | Error::Alloc(_)) => {
                    self.playback.pending = None;
                    self.playback.due = u64::MAX;
                    return Ok(());
                }
                // Failed reads leave the prefix intact. Announce the same bytes again.
                _ => {}
            }
        }
        self.playback.pending = self.next_prefix();
        if let Some(Request { offset, len, .. }) = self.playback.pending {
            self.reader.emit_hint(TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Soon,
            });
            self.playback.due = self.bytes_since_reset.saturating_add(4 * len);
        } else {
            self.playback.due = u64::MAX;
        }
        Ok(())
    }
}

pub(super) fn open_cursors(
    tracks: &mut [MovieTrack<super::Compact>],
    mut pages: HashMap<u32, Pages>,
    source: &mut impl ByteSource,
    diagnostics: &mut Vec<Diagnostic>,
    remaining: &mut u64,
    limit: u64,
    defer_pages: bool,
) -> Result<HashMap<u32, (StblCursor, Runs)>, Error> {
    let mut cursors = HashMap::new();
    if pages.is_empty() || tracks.is_empty() {
        return Ok(cursors);
    }
    // The structure walk has already announced all initial pages. Consume the
    // primary first without changing the track order used for packet ties.
    let primary = tracks
        .iter()
        .position(|pt| pt.track.kind == TrackKind::Video)
        .unwrap_or(0);
    for i in std::iter::once(primary).chain((0..tracks.len()).filter(|&i| i != primary)) {
        let pt = &mut tracks[i];
        let id = pt.track.id;
        let mut page = pages.remove(&id);
        let mut runs = page
            .as_mut()
            .map(|p| std::mem::take(&mut p.runs))
            .unwrap_or_default();
        let mut ctx = Context {
            background: false,
            batch: None,
            source,
            diagnostics,
            remaining,
            limit,
            id,
        };
        runs.chunks_to(&mut ctx, &mut pt.sample_table, 0)?;
        runs.composition_to(&mut ctx, &mut pt.sample_table, 0)?;
        let mut cursor = StblCursor::new(&pt.sample_table);
        cursor.attach(page);
        if !defer_pages {
            cursor.prepare(source, false)?;
        }
        if !defer_pages
            && i == primary
            && !pages.is_empty()
            && let Some(sample) = cursor.peek(&pt.sample_table, pt.edit_offset)
        {
            super::seek_index::announce_media(source, sample);
        }
        cursors.insert(id, (cursor, runs));
    }
    Ok(cursors)
}
