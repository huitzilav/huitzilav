// SPDX-License-Identifier: MPL-2.0
use super::*;

fn wide(d: &[u8]) -> u64 {
    u64::from_le_bytes(d[..8].try_into().unwrap())
}
impl<S: ByteSource, A: Allocator> AviDemuxer<S, A> {
    fn push(&mut self, mut e: Entry) -> Result<(), Error> {
        check(
            "entries",
            self.index.len() as u64 + 1,
            self.r.limits.max_mkv_index_entries as u64,
        )?;
        let Some(track) = stream(e.tag).filter(|&i| i < self.tracks.len()) else {
            return Err(Error::NoSync);
        };
        e.track = track as u8;
        let k = self.movies.partition_point(|&(start, _)| start <= e.pos);
        if k == 0
            || e.end() > self.movies[k - 1].1
            || self.r.source.size().is_some_and(|n| e.end() > n)
        {
            return Err(Error::NoSync);
        }
        self.index.push(e);
        Ok(())
    }
    pub(super) fn matches_header(&mut self, e: Entry) -> Result<bool, Error> {
        if self.r.source.size().is_some_and(|n| e.end() > n) {
            return Ok(false);
        }
        self.forward_or_jump(e.pos)?;
        self.r.fill(8)?;
        let d = self.r.bytes();
        Ok(d.len() >= 8 && id(d) == e.tag && long(&d[4..]) == e.n)
    }
    // AVI-D05. Establish one offset convention per idx1.
    fn old(&mut self, base: u64, d: &[u8]) -> Result<(), Error> {
        if !d.len().is_multiple_of(16) {
            return Err(Error::NoSync);
        }
        let mut origin = None;
        for row in d.as_chunks::<16>().0 {
            let offset = u64::from(long(&row[8..]));
            let mut e = Entry {
                tag: id(row),
                pos: offset,
                n: long(&row[12..]),
                key: long(&row[4..]) & 16 != 0,
                track: u8::MAX,
            };
            if origin.is_none() {
                for candidate in [base, 0, base + 4, base - 8] {
                    e.pos = candidate.saturating_add(offset);
                    if self.matches_header(e)? {
                        origin = Some(candidate);
                        break;
                    }
                }
            }
            e.pos = origin.ok_or(Error::NoSync)?.saturating_add(offset);
            self.push(e)?
        }
        Ok(())
    }
    // AVI-D06. Standard indexes point eight bytes past each RIFF header.
    fn standard(&mut self, d: &[u8]) -> Result<(), Error> {
        if d.len() < 24 || word(d) != 2 || d[2..4] != [0, 1] {
            return Err(Error::NoSync);
        }
        let base = wide(&d[12..]);
        let count = long(&d[4..]) as usize;
        if count > (d.len() - 24) / 8 {
            return Err(Error::NoSync);
        }
        for v in d[24..].as_chunks::<8>().0.iter().take(count) {
            let size = long(&v[4..]);
            let pos = base
                .checked_add(long(v).into())
                .and_then(|p| p.checked_sub(8))
                .ok_or(Error::NoSync)?;
            self.push(Entry {
                tag: id(&d[8..]),
                pos,
                n: size & 0x7fff_ffff,
                key: size >> 31 == 0,
                track: u8::MAX,
            })?
        }
        Ok(())
    }
    fn odml(&mut self) -> Result<(), Error> {
        let mut budget = self.r.limits.max_box_size;
        for d in std::mem::take(&mut self.super_indexes) {
            if d.len() < 24 {
                return Err(Error::NoSync);
            }
            if d[3] == 1 {
                self.standard(&d)?;
                continue;
            }
            let count = long(&d[4..]) as usize;
            if word(&d) != 4 || d[2..4] != [0, 0] || count > (d.len() - 24) / 16 {
                return Err(Error::NoSync);
            }
            for v in d[24..].as_chunks::<16>().0.iter().take(count) {
                let pos = wide(v);
                let size = u64::from(long(&v[8..]));
                if pos.checked_add(size).is_none()
                    || size < 32
                    || size > budget
                    || self
                        .r
                        .source
                        .size()
                        .is_some_and(|n| pos.saturating_add(size) > n)
                {
                    return Err(Error::NoSync);
                }
                budget -= size;
                self.forward_or_jump(pos)?;
                let h = self.r.take(8)?;
                if !h.starts_with(b"ix")
                    || h[2..4] != d[8..10]
                    || u64::from(long(&h[4..])) + 8 != size
                {
                    return Err(Error::NoSync);
                }
                let body = self.r.take(size as usize - 8)?;
                if body[8..12] != d[8..12] {
                    return Err(Error::NoSync);
                }
                self.standard(&body)?
            }
        }
        Ok(())
    }
    fn validate(&mut self) -> Result<(), Error> {
        self.index.sort_unstable_by_key(|e| e.pos);
        if self.index.is_empty() || self.index.windows(2).any(|w| w[0].end() > w[1].pos) {
            return Err(Error::NoSync);
        }
        let mut seen = vec![false; self.tracks.len()];
        for k in 0..self.index.len() {
            let e = self.index[k];
            let i = stream(e.tag).ok_or(Error::NoSync)?;
            if !seen[i] && !self.matches_header(e)? {
                return Err(Error::NoSync);
            }
            seen[i] = true
        }
        if self
            .tracks
            .iter()
            .zip(seen)
            .any(|(t, s)| !s && t.kind != TrackKind::Other && t.duration.is_some())
        {
            return Err(Error::NoSync);
        }
        Ok(())
    }
    pub(super) fn load_index(&mut self) -> Result<(), Error> {
        self.ends.clear();
        self.done = false;
        if !self.super_indexes.is_empty() {
            match self.odml().and_then(|()| self.validate()) {
                Ok(()) => return Ok(()),
                Err(Error::NoSync) => self.r.warn("AVI-D06"),
                Err(e) => return Err(e),
            }
            self.index.clear()
        }
        if !self.legacy.is_empty() && self.movies.len() == 1 {
            let result = std::mem::take(&mut self.legacy)
                .into_iter()
                .try_for_each(|(base, d)| self.old(base, &d));
            match result.and_then(|()| self.validate()) {
                Ok(()) => return Ok(()),
                Err(Error::NoSync) => self.r.warn("AVI-D05"),
                Err(e) => return Err(e),
            }
            self.index.clear()
        }
        self.r.warn("AVI-D07");
        let mut budget = self.r.limits.max_raw_index_scan_bytes;
        let mut seen = vec![false; self.tracks.len()];
        for (start, end) in self.movies.clone() {
            check("movie scan", end - start, budget)?;
            budget -= end - start;
            self.r.jump(start);
            self.ends = vec![end];
            while self.r.pos < end {
                let Some(mut e) = self.next_media()? else {
                    break;
                };
                if e.pos >= end {
                    break;
                }
                let i = stream(e.tag).ok_or(Error::NoSync)?;
                if e.n > 0 && !seen[i] {
                    e.key = true;
                    seen[i] = true
                }
                self.push(e)?;
                self.forward(e.end())?;
            }
        }
        Ok(())
    }
    // AVI-D08. Restore the per-stream counters at the selected packets,
    // including audio interleaved before the chosen video chunk.
    pub fn seek(&mut self, us: i64) -> Result<SeekOutcome, Error> {
        if !self.r.source.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: us });
        }
        let primary = self
            .tracks
            .iter()
            .position(|t| t.kind == TrackKind::Video)
            .or_else(|| self.tracks.iter().position(|t| t.kind == TrackKind::Audio))
            .ok_or(Error::NoSync)?;
        let mut clocks = self.clocks.clone();
        for c in &mut clocks {
            c.next = 0
        }
        let mut landed = None;
        let p_track = &self.tracks[primary];
        let p_audio = p_track.kind == TrackKind::Audio;
        let p_tb = p_track.time_base;
        let p_idx = primary as u8;
        for e in &self.index {
            if e.track != p_idx {
                continue;
            }
            let (ts, _) = clocks[primary].stamp(e.n, p_audio);
            if e.n > 0 && (p_audio || e.key) {
                let time = rescale(ts, p_tb, 1_000_000);
                if time > us && landed.is_some() {
                    break;
                }
                landed = Some(time)
            }
        }
        let landed_us = landed.ok_or(Error::NoSync)?;
        for c in &mut clocks {
            c.next = 0
        }
        self.skip.fill(u64::MAX);
        // Track per-stream approximate upper tick bound so we avoid 128-bit divisions
        // in the inner loop and stop as soon as all streams have passed `landed_us`.
        let n_tracks = self.tracks.len();
        let mut done_tracks = vec![false; n_tracks];
        let mut remaining = n_tracks;
        let max_ts: Vec<Option<i64>> = self
            .tracks
            .iter()
            .map(|t| {
                let num = i128::from(t.time_base.num) * 1_000_000;
                let den = i128::from(t.time_base.den);
                if num > 0 && den > 0 && landed_us >= 0 {
                    let bound = (i128::from(landed_us) + 1) * den / num;
                    i64::try_from(bound).ok()
                } else {
                    None
                }
            })
            .collect();
        for e in &self.index {
            let i = usize::from(e.track);
            if i >= n_tracks {
                return Err(Error::NoSync);
            }
            if done_tracks[i] {
                continue;
            }
            let t = &self.tracks[i];
            let audio = t.kind == TrackKind::Audio;
            let before = clocks[i];
            let (ts, _) = clocks[i].stamp(e.n, audio);
            if e.n != 0 && (audio || e.key) {
                let le = if self.skip[i] == u64::MAX {
                    true
                } else if let Some(bound) = max_ts[i]
                    && ts < bound.saturating_sub(1)
                {
                    true
                } else {
                    rescale(ts, t.time_base, 1_000_000) <= landed_us
                };
                if le {
                    self.clocks[i] = before;
                    self.skip[i] = e.pos;
                } else {
                    done_tracks[i] = true;
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
        self.cursor = self
            .index
            .partition_point(|e| e.pos < *self.skip.iter().min().unwrap_or(&u64::MAX));
        if let Some(e) = self.index.get(self.cursor) {
            self.r.seek_to(e.pos)
        }
        Ok(SeekOutcome::Done { landed_us })
    }
}
