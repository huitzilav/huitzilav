// SPDX-License-Identifier: MPL-2.0
use super::*;

impl<S: ByteSource, A: Allocator> Mp4Demuxer<S, A> {
    /// MP4-D46. Use sample zero in each table or the first fragments.
    /// Times are in track ticks, with audio before the edit removed.
    pub fn first_times(&mut self) -> Result<crate::FirstTimes, Error> {
        if let Some(times) = &self.first_times {
            return Ok(times.clone());
        }
        let mut starts: Vec<_> = self
            .tracks
            .iter()
            .map(|t| {
                let state = self.track_states.get(&t.id)?;
                state.sample_table.pts_at(0, state.edit_offset)
            })
            .collect();
        if starts.iter().all(Option::is_none) {
            let start = self.first_fragment_offset;
            let end = start.saturating_add(self.limits.max_box_size);
            let mut r = StreamReader::new(crate::first_times::Head {
                source: &mut self.reader.source,
                offset: self.reader.buf_offset,
                bytes: &self.reader.buf,
                end,
            });
            r.seek_to(start);
            // Some files give each track a fragment of its own.
            let mut last = end;
            while r.pos < last
                && let Some((at, h)) = r.read_box_header()?
            {
                let Some(size) = h.total_size else { break };
                if size < h.header_size || size > end.saturating_sub(at) {
                    break;
                }
                if &h.box_type == b"moof" {
                    if let Some(bytes) = r.read_payload((size - h.header_size) as usize)?
                        && let Ok(m) = parse_moof(&bytes, &self.limits)
                    {
                        for (t, v) in self.tracks.iter().zip(&mut starts) {
                            let edit = self.track_states[&t.id].edit_offset;
                            *v = v.or_else(|| Self::moof_primary_first_pts(&m, t.id, edit));
                        }
                    }
                    let played = |t: &Track| matches!(t.kind, TrackKind::Audio | TrackKind::Video);
                    if !(self.tracks.iter().zip(&starts)).any(|(t, v)| played(t) && v.is_none()) {
                        break;
                    }
                    last = last.min(at.saturating_add(1 << 20));
                }
                r.seek_to(at + size);
            }
        }
        for (t, v) in self.tracks.iter().zip(&mut starts) {
            if t.kind == TrackKind::Audio
                && let Some(pts) = v
            {
                *pts = (*pts).max(0);
            }
        }
        let times = crate::FirstTimes::new(&self.tracks, starts);
        self.first_times = Some(times.clone());
        Ok(times)
    }
}
