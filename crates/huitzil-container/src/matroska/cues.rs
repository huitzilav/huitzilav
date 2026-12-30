// SPDX-License-Identifier: MPL-2.0
//! Loading the cues and finding the place of a time in them (MKV-D31, MKV-D47, MKV-D48).
use super::*;

/// Fuzz inputs are small, so the sizes here are too.
#[allow(unexpected_cfgs)]
const SMALL: bool = cfg!(fuzzing);
pub(super) const CUES_WINDOW: u64 = if SMALL { 96 } else { 64 * 1024 };
/// Cues that begin this close to the end of the file are taken to go up to it.
const CUES_TAIL: u64 = 1024 * 1024;
/// The longest header of an element with a four byte id.
const ELEMENT_HEADER: u64 = 12;
/// How much of the film at most is announced for a landing.
const LANDING_WINDOW: u64 = 512 * 1024;
/// Shorter cues are read whole.
const LONG_CUES: u64 = if SMALL { 64 } else { 32 * 1024 };
/// About what a new connection brings in its first round trip.
const FIRST_PART: u64 = if SMALL { 48 } else { 16 * 1024 };
/// How many parts are looked at before all cues are read.
const PART_TRIES: usize = 3;

#[derive(Debug, Clone, Copy)]
pub(super) struct CueEntry {
    track_number: u32,
    pub(super) time_ticks: i64,
    pub(super) cluster_offset: u64,
    /// Where the block begins in the data of its cluster.
    relative: Option<u32>,
    /// Zero if the cue does not tell.
    duration: u32,
}

/// The cues of a film. They are read once, when a seek first needs them.
#[derive(Default)]
pub(super) struct Cues {
    pub(super) entries: Vec<CueEntry>,
    pub(super) loaded: bool,
    pub(super) location: Option<u64>,
    /// Where the next element begins that a SeekHead lists.
    pub(super) next_element: Option<u64>,
    /// What has been announced and not read yet.
    announced: Option<Range<u64>>,
    /// What a seek found before all cues were read.
    part: Option<Part>,
    /// The long cues of `part`, until the reader has been told to keep them.
    rest: Option<Range<u64>>,
}

/// Two cues of the primary track that follow each other, in the only part that was read.
struct Part {
    primary_id: u32,
    times: Range<i64>,
    place: Place,
    entries: Vec<CueEntry>,
}

/// What a cue says about a landing.
#[derive(Clone)]
pub(super) struct Place {
    /// From where its cluster begins up to where a seek surely reads.
    pub(super) range: Range<u64>,
    pub(super) time_ticks: i64,
    relative: Option<u32>,
}

/// The place in the film that the cues are read for.
#[derive(Clone, Copy)]
pub(super) struct Goal {
    pub(super) primary_id: u32,
    pub(super) ticks: i64,
    pub(super) duration_ticks: Option<i64>,
}

impl Cues {
    /// Announces what `load` reads first: of long cues the part around the goal, else all of
    /// them if it is known about where they end, else their beginning (MKV-D47).
    pub(super) fn announce<S: ByteSource>(
        &mut self,
        reader: &mut StreamReader<S>,
        limits: &Limits,
        goal: Option<Goal>,
    ) {
        let Some(at) = self.location else { return };
        if self.loaded || self.announced.is_some() || !reader.seekable() {
            return;
        }
        let range = match self.extent(reader.size(), limits) {
            Some(all) => goal.and_then(|g| g.window(&all)).unwrap_or(all),
            None => at..at.saturating_add(CUES_WINDOW),
        };
        reader.announce(range.clone());
        self.announced = Some(range);
    }

    fn extent(&self, size: Option<u64>, limits: &Limits) -> Option<Range<u64>> {
        let (at, end) = (self.location?, self.known_end(size)?);
        (end - at <= limits.max_mkv_cues_size.saturating_add(ELEMENT_HEADER)).then_some(at..end)
    }

    /// The cues are usually the last element or close to it. Nothing here is certain.
    fn known_end(&self, size: Option<u64>) -> Option<u64> {
        let at = self.location?;
        let next = self.next_element.filter(|&n| n > at);
        let end = next.map_or(size?, |n| size.map_or(n, |size| n.min(size)));
        (end > at && end - at <= CUES_TAIL).then_some(end)
    }

    /// Whether `landing` can tell where the goal is.
    pub(super) fn know(&self, goal: Goal) -> bool {
        self.loaded || self.part.as_ref().is_some_and(|p| p.has(goal))
    }

    /// Whether `load` finds all that it reads first without waiting.
    pub(super) fn at_hand<S: ByteSource>(
        &self,
        reader: &mut StreamReader<S>,
        limits: &Limits,
    ) -> bool {
        let Some(first) = &self.announced else {
            return false;
        };
        let back = reader.pos();
        reader.seek_to(first.start);
        let here = reader.ready(first.end - first.start);
        reader.seek_to(back);
        here && self.extent(reader.size(), limits).is_some()
    }

    /// Reads the cues, or of long ones that have yet to arrive only the part that has the goal
    /// (MKV-D48).
    pub(super) fn load<S: ByteSource>(
        &mut self,
        reader: &mut StreamReader<S>,
        segment_data_offset: u64,
        limits: &Limits,
        goal: Goal,
    ) -> Result<(), Error> {
        let Some(at) = self.location.filter(|_| reader.seekable()) else {
            self.loaded = true;
            return Ok(());
        };
        let saved_pos = reader.pos();
        let result = self.read(reader, at, segment_data_offset, limits, goal);
        // After a failure they have to be announced again.
        self.announced = None;
        reader.seek_to(saved_pos);
        result
    }

    fn read<S: ByteSource>(
        &mut self,
        reader: &mut StreamReader<S>,
        at: u64,
        segment_data_offset: u64,
        limits: &Limits,
        goal: Goal,
    ) -> Result<(), Error> {
        self.announce(reader, limits, Some(goal));
        let extent = self.extent(reader.size(), limits);
        if let Some(all) = extent.clone() {
            if self.find_part(reader, all.clone(), segment_data_offset, goal)? {
                return Ok(());
            }
            if self.announced.as_ref() != Some(&all) {
                reader.announce(all.clone());
                self.announced = Some(all);
            }
        }
        reader.seek_to(at);
        if let Some(Ok(hdr)) = reader.read_element_header()?
            && hdr.id == ID_CUES
            && let Some(size) = hdr.size.filter(|&n| n <= limits.max_mkv_cues_size)
        {
            let all = hdr.data_offset..hdr.data_offset.saturating_add(size);
            if extent.is_none() && self.find_part(reader, all, segment_data_offset, goal)? {
                return Ok(());
            }
            reader.seek_to(hdr.data_offset);
            self.announce_rest(reader, size);
            self.read_entries(reader, size, segment_data_offset, limits)?;
        }
        self.loaded = true;
        self.part = None;
        Ok(())
    }

    fn announce_rest<S: ByteSource>(&self, reader: &mut StreamReader<S>, size: u64) {
        let here = reader.pos();
        let end = here.saturating_add(size);
        match &self.announced {
            Some(r) if r.contains(&here) && r.end >= end => {}
            _ => reader.announce_next(size),
        }
    }

    /// Looks for the goal in a part of long cues. RFC 9559 only recommends that cues are in
    /// order, so the part counts if two cues that follow each other have the goal between them.
    fn find_part<S: ByteSource>(
        &mut self,
        reader: &mut StreamReader<S>,
        cues: Range<u64>,
        segment_data_offset: u64,
        goal: Goal,
    ) -> Result<bool, Error> {
        let Some(mut window) = goal.window(&cues) else {
            return Ok(false);
        };
        reader.seek_to(cues.start);
        if reader.ready(cues.end - cues.start) {
            return Ok(false);
        }
        if self.announced.as_ref() != Some(&window) {
            reader.announce(window.clone());
        }
        for _ in 0..PART_TRIES {
            match look(reader, &cues, &window, segment_data_offset, goal) {
                Ok(Look::Here(part)) => {
                    self.part = Some(part);
                    self.rest = Some(cues);
                    return Ok(true);
                }
                Ok(Look::Around(place)) => {
                    let next = window_around(&cues, place, CUES_WINDOW);
                    if next == window {
                        break;
                    }
                    reader.announce(next.clone());
                    window = next;
                }
                Err(e) if e.stops() => return Err(e),
                // Reading all of the cues will report it.
                Ok(Look::Nowhere) | Err(_) => break,
            }
        }
        Ok(false)
    }

    /// Reads the `size` bytes of the element behind its header. Returns whether they were read.
    pub(super) fn read_entries<S: ByteSource>(
        &mut self,
        reader: &mut StreamReader<S>,
        size: u64,
        segment_data_offset: u64,
        limits: &Limits,
    ) -> Result<bool, Error> {
        let mut buf = Vec::new();
        if buf.try_reserve_exact(size as usize).is_err() {
            reader.skip(size)?;
            return Ok(false);
        }
        let complete = reader.read_exact_append(&mut buf, size as usize)?;
        if complete {
            self.entries = parse_cues(&buf, segment_data_offset, limits.max_mkv_index_entries);
        }
        Ok(complete)
    }

    /// The next seeks need the rest of the cues. Call this once the landing has been announced,
    /// since the reader would begin with what it hears first.
    pub(super) fn keep_rest<S: ByteSource>(&mut self, reader: &mut StreamReader<S>) {
        let Some(cues) = self.rest.take() else { return };
        let end = reader.size().map_or(cues.end, |size| size.min(cues.end));
        if cues.start < end {
            reader.hint(TransportHint::Keep {
                offset: cues.start,
                len: end - cues.start,
            });
        }
    }

    pub(super) fn landing(&self, goal: Goal) -> Option<Place> {
        match &self.part {
            Some(part) if !self.loaded => part.has(goal).then(|| part.place.clone()),
            _ => landing(&self.entries, goal),
        }
    }

    /// The cues of a track that begin before a landing, in the order of their times. Reading from
    /// there on does not bring their blocks.
    fn before(&self, track: u32, place: &Place) -> Vec<CueEntry> {
        let entries = match &self.part {
            Some(part) if !self.loaded => &part.entries,
            _ => &self.entries,
        };
        let landing = (place.time_ticks, place.range.start, place.relative);
        let earlier = |c: &&CueEntry| {
            c.track_number == track
                && c.relative.is_some()
                && (c.time_ticks, c.cluster_offset, c.relative) < landing
        };
        let mut found: Vec<_> = entries.iter().filter(earlier).copied().collect();
        found.sort_by_key(|c| c.time_ticks);
        found
    }

    /// The cues of a subtitle track that are still on the screen at a landing (MKV-D54). One
    /// without a duration lasts until the next one, if it began at `oldest` or later.
    pub(super) fn on_screen(&self, track: u32, place: &Place, oldest: i64) -> Vec<CueEntry> {
        let mut found = self.before(track, place);
        let last = found.last().map(|c| c.time_ticks);
        found.retain(|c| match c.duration {
            0 => Some(c.time_ticks) == last && c.time_ticks >= oldest,
            d => c.time_ticks.saturating_add(d.into()) > place.time_ticks,
        });
        found
    }

    /// The cues of a track between `oldest` and `time`.
    pub(super) fn leading_to(&self, track: u32, time: i64, oldest: i64) -> Vec<CueEntry> {
        let place = Place {
            range: 0..0,
            time_ticks: time,
            relative: None,
        };
        let mut found = self.before(track, &place);
        found.retain(|c| c.time_ticks >= oldest);
        found
    }
}

impl CueEntry {
    /// The first place at which its block can begin. The header of a cluster takes 5 to 12 bytes,
    /// and the cue does not say how many.
    pub(super) fn earliest(&self) -> u64 {
        let relative = self.relative.unwrap_or_default();
        self.cluster_offset.saturating_add(5 + u64::from(relative))
    }
}

impl Part {
    fn has(&self, goal: Goal) -> bool {
        self.primary_id == goal.primary_id && self.times.contains(&goal.ticks)
    }
}

/// The last cue at or before the goal, else the first one of the track (MKV-D31).
fn landing(entries: &[CueEntry], goal: Goal) -> Option<Place> {
    let mut best: Option<&CueEntry> = None;
    let mut first: Option<&CueEntry> = None;
    for cue in entries.iter().filter(|c| c.track_number == goal.primary_id) {
        first = first.or(Some(cue));
        if cue.time_ticks <= goal.ticks && best.is_none_or(|b| cue.time_ticks >= b.time_ticks) {
            best = Some(cue);
        }
    }
    let cue = best.or(first)?;
    let start = cue.cluster_offset;
    let most = start.saturating_add(LANDING_WINDOW);
    let next = entries.iter().map(|c| c.cluster_offset);
    let end = next.filter(|&at| at > start).fold(most, u64::min);
    Some(Place {
        range: start..end,
        time_ticks: cue.time_ticks,
        relative: cue.relative,
    })
}

/// Announces where the film will be read.
pub(super) fn announce_landing<S: ByteSource>(reader: &mut StreamReader<S>, place: Range<u64>) {
    let end = reader.size().map_or(place.end, |size| place.end.min(size));
    if place.start < end {
        reader.hint(TransportHint::Landing {
            offset: place.start,
            len: end - place.start,
        });
        reader.announce(place);
    }
}

impl Goal {
    /// The part of long cues that probably has the goal, if they are in order and even.
    fn window(self, cues: &Range<u64>) -> Option<Range<u64>> {
        let len = cues.end.saturating_sub(cues.start);
        let duration = self.duration_ticks.filter(|&d| d > 0)?;
        if len <= LONG_CUES {
            return None;
        }
        let ticks = self.ticks.clamp(0, duration) as u128;
        let place = (u128::from(len) * ticks / duration as u128) as u64;
        // The goal is close to the beginning, which comes first.
        let middle = place.saturating_add(FIRST_PART / 4);
        Some(window_around(cues, cues.start + middle, FIRST_PART))
    }
}

fn window_around(cues: &Range<u64>, place: u64, len: u64) -> Range<u64> {
    let last = cues.end.saturating_sub(len).max(cues.start);
    let start = place.saturating_sub(len / 2).clamp(cues.start, last);
    start..cues.end.min(start + len)
}

/// What a part of the cues says about the goal.
enum Look {
    Here(Part),
    /// It is probably around this offset.
    Around(u64),
    Nowhere,
}

fn look<S: ByteSource>(
    reader: &mut StreamReader<S>,
    cues: &Range<u64>,
    window: &Range<u64>,
    segment_data_offset: u64,
    goal: Goal,
) -> Result<Look, Error> {
    let mut buf = Vec::new();
    let len = (window.end - window.start) as usize;
    if buf.try_reserve_exact(len).is_err() {
        return Ok(Look::Nowhere);
    }
    reader.seek_to(window.start);
    let mut times: Vec<i64> = Vec::new();
    // The goal can be in what comes first.
    while buf.len() < len {
        let more = reader.fill_buf(1)?.min(len - buf.len());
        if more == 0 || !reader.read_exact_append(&mut buf, more)? {
            return Ok(Look::Nowhere);
        }
        let entries = entries_within(&buf, segment_data_offset);
        let primary = entries.iter().filter(|c| c.track_number == goal.primary_id);
        times = primary.map(|c| c.time_ticks).collect();
        if !times.is_sorted() {
            return Ok(Look::Nowhere);
        }
        let next = times.partition_point(|&t| t <= goal.ticks);
        // Nothing follows the last cue. Before the first one only all of them can tell.
        let ends = window.end == cues.end && buf.len() == len;
        if next > 0
            && (ends || next < times.len())
            && let Some(place) = landing(&entries, goal)
        {
            let after = times.get(next).copied().unwrap_or(i64::MAX);
            return Ok(Look::Here(Part {
                primary_id: goal.primary_id,
                times: times[next - 1]..after,
                place,
                entries,
            }));
        }
    }
    let (Some(&first), Some(&last)) = (times.first(), times.last()) else {
        return Ok(Look::Nowhere);
    };
    if first == last {
        return Ok(Look::Nowhere);
    }
    // As far from here as the times in this part say.
    let span = i128::from(last) - i128::from(first);
    let middle = i128::from(first) + span / 2;
    let step = (i128::from(goal.ticks) - middle) * len as i128 / span;
    let place = i128::from(window.start) + len as i128 / 2 + step;
    let place = place.clamp(cues.start.into(), cues.end.into()) as u64;
    Ok(Look::Around(place))
}

/// The cue points in a part of the cues that can begin and end anywhere.
fn entries_within(part: &[u8], segment_data_offset: u64) -> Vec<CueEntry> {
    let is_point = |next: Option<Result<(u32, &[u8]), ()>>| {
        matches!(next, Some(Ok((ID_CUE_POINT, [0xb3, ..]))))
    };
    let begins = |&at: &usize| {
        let mut points = EbmlCursor::new(&part[at..]);
        is_point(points.next_element()) && is_point(points.next_element())
    };
    // This runs again whenever more arrives, so most places must cost no more than a comparison.
    let named = |&at: &usize| u32::from(part[at]) == ID_CUE_POINT;
    let Some(at) = (0..part.len()).filter(named).find(begins) else {
        return Vec::new();
    };
    parse_cues(&part[at..], segment_data_offset, usize::MAX)
}

fn parse_cues(data: &[u8], segment_data_offset: u64, max_entries: usize) -> Vec<CueEntry> {
    let mut cur = EbmlCursor::new(data);
    let mut out = Vec::new();
    while let Some(Ok((id, payload))) = cur.next_element() {
        if out.len() >= max_entries {
            break;
        }
        if id != ID_CUE_POINT {
            continue;
        }
        let mut pcur = EbmlCursor::new(payload);
        let mut cue_time: Option<i64> = None;
        let mut positions = Vec::new();
        while let Some(Ok((pid, ppay))) = pcur.next_element() {
            match pid {
                ID_CUE_TIME => cue_time = parse_uint(ppay).ok().and_then(|v| i64::try_from(v).ok()),
                ID_CUE_TRACK_POSITIONS => {
                    let mut tcur = EbmlCursor::new(ppay);
                    let mut track = None;
                    let mut cl_pos = None;
                    let (mut relative, mut duration) = (None, 0);
                    while let Some(Ok((tid, tpay))) = tcur.next_element() {
                        match tid {
                            ID_CUE_TRACK => {
                                track = parse_uint(tpay).ok().and_then(|v| u32::try_from(v).ok());
                            }
                            ID_CUE_CLUSTER_POSITION => {
                                cl_pos = parse_uint(tpay).ok();
                            }
                            ID_CUE_RELATIVE_POSITION => {
                                relative =
                                    parse_uint(tpay).ok().and_then(|v| u32::try_from(v).ok());
                            }
                            ID_CUE_DURATION => {
                                let ticks = parse_uint(tpay).unwrap_or(0);
                                duration = u32::try_from(ticks).unwrap_or(u32::MAX);
                            }
                            _ => {}
                        }
                    }
                    if let (Some(t), Some(cp)) = (track, cl_pos) {
                        let cluster = segment_data_offset.saturating_add(cp);
                        positions.push((t, cluster, relative, duration));
                    }
                }
                _ => {}
            }
        }
        if let Some(t_ticks) = cue_time {
            for (tn, cl_off, relative, duration) in positions {
                if out.len() >= max_entries {
                    break;
                }
                out.push(CueEntry {
                    track_number: tn,
                    time_ticks: t_ticks,
                    cluster_offset: cl_off,
                    relative,
                    duration,
                });
            }
        }
    }
    out
}
