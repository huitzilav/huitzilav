// SPDX-License-Identifier: MPL-2.0
//! Observe complete movie children between short reads. Speculation never
//! supplies metadata to the authoritative parser or changes the read span.
use super::*;

pub(super) fn finish_movie(
    source: &mut impl ByteSource,
    mut offset: u64,
    payload: &mut [u8],
    mut filled: usize,
    time: i64,
    limits: &Limits,
) -> Result<bool, Error> {
    let mut pos = 0;
    let mut first_track = true;
    while filled < payload.len() {
        while let Some(header) = parse_box_header_slice(&payload[..filled], pos) {
            let Some(size) = header
                .total_size
                .filter(|&s| s >= header.header_size && s <= (filled - pos) as u64)
            else {
                break;
            };
            let body = pos + header.header_size as usize;
            pos += size as usize;
            if &header.box_type == b"trak" {
                // Predict the first track for audio-only movies. If a video
                // follows, make one correction without reparsing every prefix.
                if !first_track && !video_handler(&payload[body..pos]) {
                    continue;
                }
                let found_video = announce_primary(source, &payload[..pos], time, limits);
                if !first_track || found_video {
                    return read_exact_at(source, offset, &mut payload[filled..]);
                }
                first_track = false;
            }
        }
        if source.aborted() {
            return Err(Error::Io(IoError::Aborted));
        }
        let n = source.read_at(offset, &mut payload[filled..])?;
        if n == 0 {
            return Ok(false);
        }
        filled += n;
        offset = offset.saturating_add(n as u64);
    }
    Ok(true)
}

/// Predict from the tracks complete so far. Returns whether one of them is video.
fn announce_primary(
    source: &mut impl ByteSource,
    prefix: &[u8],
    time: i64,
    limits: &Limits,
) -> bool {
    let mut remaining = limits.max_box_size;
    let Ok(movie) = boxes::parse_movie::<Compact>(prefix, limits, &mut remaining) else {
        return false;
    };
    let video = movie
        .tracks
        .iter()
        .find(|t| t.track.kind == TrackKind::Video);
    if let Some(track) = video.or(movie.tracks.first()) {
        announce_track(source, track, time);
    }
    video.is_some()
}

fn video_handler(track: &[u8]) -> bool {
    let mut children = boxes::Cursor::new(track);
    while let Some((kind, body)) = children.next_box() {
        if &kind == b"mdia" {
            let mut media = boxes::Cursor::new(body);
            while let Some((name, data)) = media.next_box() {
                if &name == b"hdlr" {
                    return boxes::parse_hdlr(data) == Some(TrackKind::Video);
                }
            }
        }
    }
    false
}

fn announce_track(source: &mut impl ByteSource, track: &boxes::MovieTrack<Compact>, time: i64) {
    let table = &track.sample_table;
    let mut cursor = StblCursor::new(table);
    if time > 0 {
        let Some((idx, _)) = table.find_sync_at_or_before(
            us_to_ticks_floor(time, track.track.time_base.den),
            track.edit_offset,
        ) else {
            return;
        };
        cursor.seek_to_sample(table, idx);
    }
    if let Some(sample) = cursor.peek(table, track.edit_offset) {
        seek_index::announce_media(source, sample);
    }
}

impl<S: ByteSource, A: Allocator> Mp4Demuxer<S, A> {
    pub(super) fn predict_seek(&mut self) {
        let (Some(time), Some(primary)) = (self.expected_seek, self.primary_track_id()) else {
            return;
        };
        let mut batch = seek_index::Batch::default();
        for id in std::iter::once(primary)
            .chain(self.track_order.iter().copied().filter(|&id| id != primary))
        {
            let ts = self.track_states.get_mut(&id).unwrap();
            batch.plan(ts, time, id == primary);
            if id == primary
                && !ts.stbl_cursor.paged()
                && let Some((idx, _)) = ts
                    .sample_table
                    .find_sync_at_or_before(us_to_ticks_floor(time, ts.timescale), ts.edit_offset)
            {
                let mut cursor = ts.stbl_cursor.clone();
                cursor.seek_to_sample(&ts.sample_table, idx);
                if let Some(sample) = cursor.peek(&ts.sample_table, ts.edit_offset) {
                    seek_index::announce_media(&mut self.reader.source, sample);
                }
            }
        }
        batch.prefetch(&mut self.reader.source);
    }
}

/// The landing in the first track, planned while the walker still has other tracks to visit.
pub(super) struct FirstTrack {
    batch: seek_index::Batch,
    state: TrackState,
}

impl FirstTrack {
    /// `offsets`: the composition offsets that the walker still has to read whole.
    pub fn announce_guess(
        mut self,
        source: &mut impl ByteSource,
        offsets: (u64, u64),
    ) -> Result<(), Error> {
        if self.state.kind != TrackKind::Video {
            return Ok(());
        }
        self.batch.wait_for(offsets);
        self.batch.announce_guess(source, &self.state)
    }
}

// The primary composition prefix can be the longest read of the seek.
// Schedule it while the walker still has secondary tracks to visit.
pub(super) fn plan_first_track(
    source: &mut impl ByteSource,
    payload: &[u8],
    pages: &HashMap<u32, paged_index::Pages>,
    time: i64,
    limits: &Limits,
) -> Option<FirstTrack> {
    let mut remaining = limits.max_box_size;
    let movie = boxes::parse_movie::<Compact>(payload, limits, &mut remaining).ok()?;
    let pt = movie.tracks.into_iter().next()?;
    let mut page = pages.get(&pt.track.id).cloned()?;
    let mut stbl_cursor = StblCursor::new(&pt.sample_table);
    let runs = std::mem::take(&mut page.runs);
    stbl_cursor.attach(Some(page));
    let mut state = TrackState {
        runs,
        kind: pt.track.kind,
        timescale: pt.track.time_base.den,
        trex: None,
        edit_offset: pt.edit_offset,
        next_decode_time: pt.sample_table.total_duration,
        sample_table: pt.sample_table,
        stbl_cursor,
    };
    // The hints for these pages go out below, so the guess must not start the batch again.
    let mut batch = seek_index::Batch::new(true);
    batch.plan(&mut state, time, true);
    batch.prefetch(source);
    Some(FirstTrack { batch, state })
}
