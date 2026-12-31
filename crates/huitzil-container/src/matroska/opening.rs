// SPDX-License-Identifier: MPL-2.0
//! What is read to open a film, and in which order (MKV-D01 to MKV-D09, MKV-D49, MKV-D50).
use super::ebml::READ_BUF_SIZE;
use super::*;

/// The metadata found so far, and the reader that looks for it.
pub(super) struct Opening<S> {
    pub(super) reader: StreamReader<S>,
    pub(super) limits: Limits,
    pub(super) segment_data_offset: u64,
    pub(super) segment_end: Option<u64>,
    pub(super) is_live: bool,
    pub(super) timestamp_scale: u64,
    pub(super) duration_raw: Option<f64>,
    pub(super) title: Option<String>,
    /// The body of `Tracks` and where the element begins.
    pub(super) tracks_raw: Option<(Vec<u8>, u64)>,
    pub(super) chapters: Vec<Chapter>,
    pub(super) attachments: Vec<Attachment>,
    pub(super) cues: Cues,
    pub(super) first_cluster: Option<ElementHeader>,
    header_bytes_used: u64,
    seek_targets: Vec<(u32, u64)>,
    seen_info: bool,
    seen_chapters: bool,
    seen_attachments: bool,
    /// The host doesn't want them (MKV-D57).
    skip_attachments: bool,
    /// Attachments to read when all else is on its way, since each file in them can take a round
    /// trip (MKV-D50).
    postponed: Vec<u64>,
    /// Where the host will seek to first, until its landing has been announced (MKV-D49).
    start_time: Option<i64>,
    /// Never wait for the cues.
    late_index: bool,
    cues_pinned: bool,
}

/// Enough for the names of an attached file and the header of its data.
const ATTACHED_HEADERS: u64 = 4096;
/// With less the film would only get in the way of the files, and the open waits for those.
const LONG_ATTACHMENTS: u64 = 8 * 1024 * 1024;
/// More than a reader brings at once on most lines.
const LARGE_FILE: u64 = 1024 * 1024;
/// Enough to see which element comes next.
const HEADER_WINDOW: u64 = 4096;

impl<S: ByteSource> Opening<S> {
    /// Reads up to the start of the Segment (MKV-D01, MKV-D04).
    pub(super) fn new(
        source: S,
        limits: Limits,
        options: &crate::any::OpenOptions,
    ) -> Result<Self, Error> {
        let mut reader = StreamReader::new(source);
        parse_ebml_header(&mut reader, &limits)?;
        let segment = find_segment_header(&mut reader, &limits)?;
        let start_time = (options.start_time_us).filter(|&t| t > 0 && reader.seekable());
        Ok(Self {
            reader,
            limits,
            segment_data_offset: segment.data_offset,
            segment_end: segment.end_offset(),
            is_live: segment.size.is_none(),
            timestamp_scale: 1_000_000,
            duration_raw: None,
            title: None,
            tracks_raw: None,
            chapters: Vec::new(),
            attachments: Vec::new(),
            cues: Cues::default(),
            first_cluster: None,
            header_bytes_used: 0,
            seek_targets: Vec::new(),
            seen_info: false,
            seen_chapters: false,
            seen_attachments: false,
            skip_attachments: options.skip_attachments,
            postponed: Vec::new(),
            start_time,
            late_index: options.late_index,
            cues_pinned: false,
        })
    }

    /// Goes through the level-1 elements up to the first Cluster (MKV-D05).
    pub(super) fn walk(&mut self) -> Result<(), Error> {
        while self.segment_end.is_none_or(|end| self.reader.pos() < end) {
            if self.start_time.is_some() && !self.reader.ready(16) {
                // Something long was jumped over. Meanwhile find the start.
                self.reader.announce_next(HEADER_WINDOW);
                self.find_start(false)?;
            }
            let Some(Ok(hdr)) = self.reader.read_element_header()? else {
                break;
            };
            if hdr.id == ID_CLUSTER {
                self.is_live |= hdr.size.is_none();
                self.first_cluster = Some(hdr);
                break;
            }
            if hdr.id == ID_EBML {
                // Concatenated segment before any cluster.
                self.reader.seek_to(hdr.header_offset);
                break;
            }
            let Some(size) = hdr.size else {
                return Err(Error::InvalidData(
                    "unknown size on non-Cluster level-1 element".into(),
                ));
            };
            match hdr.id {
                ID_ATTACHMENTS if self.skip_attachments => self.reader.skip(size)?,
                ID_ATTACHMENTS
                    if self.start_time.is_some()
                        && size >= LONG_ATTACHMENTS
                        && !self.reader.ready(size) =>
                {
                    self.postpone_attachments(hdr.header_offset);
                    self.reader.skip(size)?;
                }
                ID_SEEK_HEAD | ID_INFO | ID_TRACKS | ID_CHAPTERS | ID_ATTACHMENTS => {
                    self.read_metadata(&hdr, size)?;
                    if self.seen_info
                        && let Some(goal) = self.goal()
                    {
                        self.cues
                            .announce(&mut self.reader, &self.limits, Some(goal));
                    }
                }
                ID_CUES => self.read_front_cues(&hdr, size)?,
                // Tags, Void, CRC32, unknown bounded elements.
                _ => self.reader.skip(size)?,
            }
        }
        Ok(())
    }

    fn read_front_cues(&mut self, hdr: &ElementHeader, size: u64) -> Result<(), Error> {
        self.cues.location = Some(hdr.header_offset);
        self.cues_pinned = true;
        self.reader.hint(TransportHint::IndexAt {
            offset: hdr.header_offset,
            len: (hdr.data_offset - hdr.header_offset).saturating_add(size),
        });
        if size > self.limits.max_mkv_cues_size {
            return Ok(self.reader.skip(size)?);
        }
        if self.reader.seekable() && !self.reader.ready(size) {
            self.reader.announce_next(size);
        }
        self.cues.loaded |= self.cues.read_entries(
            &mut self.reader,
            size,
            self.segment_data_offset,
            &self.limits,
        )?;
        Ok(())
    }

    /// Reads the body of an element that describes the film.
    fn read_metadata(&mut self, hdr: &ElementHeader, size: u64) -> Result<(), Error> {
        if hdr.id == ID_ATTACHMENTS {
            // Also after a failure. It would fail again.
            self.seen_attachments = true;
            return parse_attachments_streaming(
                &mut self.reader,
                hdr.data_offset,
                size,
                &mut self.attachments,
                self.limits.max_mkv_attachments,
            );
        }
        if size > READ_BUF_SIZE as u64
            && size <= self.limits.max_mkv_header_bytes
            && self.reader.seekable()
            && !self.reader.ready(size)
        {
            self.reader.announce_next(size);
        }
        let Some(buf) = read_bounded_header(
            &mut self.reader,
            size,
            &mut self.header_bytes_used,
            &self.limits,
        )?
        else {
            return Ok(());
        };
        match hdr.id {
            ID_SEEK_HEAD => {
                parse_seek_head(
                    &buf,
                    self.segment_data_offset,
                    &mut self.seek_targets,
                    self.limits.max_mkv_seekhead_entries,
                );
                self.locate_cues();
            }
            ID_INFO => {
                parse_info(
                    &buf,
                    &mut self.timestamp_scale,
                    &mut self.duration_raw,
                    &mut self.title,
                );
                self.seen_info = true;
            }
            ID_TRACKS => self.tracks_raw = Some((buf, hdr.header_offset)),
            ID_CHAPTERS => {
                self.chapters = parse_chapters(&buf);
                self.seen_chapters = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn locate_cues(&mut self) {
        let listed = self.seek_targets.iter().find(|t| t.0 == ID_CUES);
        if self.cues.location.is_none() {
            self.cues.location = listed.map(|t| t.1);
        }
        if let Some(at) = self.cues.location {
            self.cues.next_element = self.element_after(at);
        }
    }

    /// Where the next element begins that a SeekHead lists.
    fn element_after(&self, at: u64) -> Option<u64> {
        let places = self.seek_targets.iter().map(|t| t.1);
        places.chain(self.segment_end).filter(|&p| p > at).min()
    }

    fn postpone_attachments(&mut self, at: u64) {
        self.seen_attachments = true;
        self.postponed.push(at);
    }

    /// Reads what the walk did not come across where the SeekHead says it is (MKV-D05).
    pub(super) fn follow_seek_heads(&mut self) -> Result<(), Error> {
        if !self.reader.seekable() {
            return Ok(());
        }
        let mut followed = 0;
        let mut next = 0;
        let mut announced = 0;
        while let Some(&(id, at)) = self.seek_targets.get(next)
            && followed < self.limits.max_mkv_seekhead_entries
        {
            if announced < self.seek_targets.len() {
                self.announce_missing(announced);
                announced = self.seek_targets.len();
            }
            next += 1;
            if id == ID_CUES {
                self.pin_cues();
            }
            if !self.needs(id) {
                continue;
            }
            followed += 1;
            if id == ID_ATTACHMENTS {
                self.postpone_attachments(at);
                continue;
            }
            self.reader.seek_to(at);
            if self.start_time.is_some() && !self.reader.ready(16) {
                self.find_start(false)?;
            }
            self.read_listed(id, at)?;
        }
        Ok(())
    }

    /// Reads an element where a SeekHead says it is. Only the host can make this fail.
    fn read_listed(&mut self, id: u32, at: u64) -> Result<(), Error> {
        self.reader.seek_to(at);
        let result = match self.reader.read_element_header() {
            Ok(Some(Ok(hdr))) if hdr.id == id => match hdr.size {
                Some(size) => self.read_metadata(&hdr, size),
                None => Ok(()),
            },
            Ok(_) => Ok(()),
            Err(e) => Err(e.into()),
        };
        result.or_else(|e| if e.stops() { Err(e) } else { Ok(()) })
    }

    /// Announces all missing elements at once, from entry `from` of the SeekHeads on (MKV-D50).
    fn announce_missing(&mut self, from: usize) {
        for i in from..self.seek_targets.len() {
            let (id, at) = self.seek_targets[i];
            let again = self.seek_targets[from..i].iter().any(|t| t.0 == id);
            if !self.needs(id) || (again && id != ID_SEEK_HEAD) {
                continue;
            }
            let len = if id == ID_ATTACHMENTS {
                ATTACHED_HEADERS
            } else {
                let next = self.element_after(at).map_or(u64::MAX, |next| next - at);
                next.min(READ_BUF_SIZE as u64)
            };
            self.reader.announce(at..at.saturating_add(len));
        }
    }

    /// What is left when everything else is known or on its way.
    pub(super) fn finish(&mut self) -> Result<(), Error> {
        self.find_start(true)?;
        if self.postponed.is_empty() {
            return Ok(());
        }
        let back = self.reader.pos();
        for at in std::mem::take(&mut self.postponed) {
            self.read_listed(ID_ATTACHMENTS, at)?;
        }
        self.reader.seek_to(back);
        Ok(())
    }

    /// The place that the host will seek to, once the tracks are known.
    fn goal(&self) -> Option<Goal> {
        let ticks = us_to_ticks(self.start_time?, self.timestamp_scale);
        let (tracks, at) = self.tracks_raw.as_ref()?;
        let states = parse_tracks(
            tracks,
            self.timestamp_scale,
            time_base(self.timestamp_scale),
            None,
            *at,
            &self.limits,
            false,
            &mut Vec::new(),
        );
        Some(Goal {
            primary_id: primary_track(states.ok()?.iter().map(|s| &s.track))?,
            ticks,
            duration_ticks: self.duration_raw.map(|d| d.round() as i64),
        })
    }

    /// Announces where the first seek will land, before the host asks for it (MKV-D49). Unless
    /// this is the `last` chance, waits until all that it needs is known.
    fn find_start(&mut self, last: bool) -> Result<(), Error> {
        if self.start_time.is_none() || !(self.seen_info || last) {
            return Ok(());
        }
        let goal = self.goal();
        self.cues.announce(&mut self.reader, &self.limits, goal);
        let Some(goal) = goal else { return Ok(()) };
        if self.cues.location.is_none() {
            return Ok(());
        }
        let known = self.cues.know(goal);
        if self.late_index && !known && !self.cues.at_hand(&mut self.reader, &self.limits) {
            // Maybe at the next chance, else the first seek waits for them.
            return Ok(());
        }
        self.start_time = None;
        if !known {
            let (reader, limits) = (&mut self.reader, &self.limits);
            let result = self
                .cues
                .load(reader, self.segment_data_offset, limits, goal);
            if let Err(e) = result
                && e.stops()
            {
                return Err(e);
            }
        }
        if let Some(place) = self.cues.landing(goal) {
            cues::announce_landing(&mut self.reader, place.range);
            self.cues.keep_rest(&mut self.reader);
        }
        Ok(())
    }

    /// Whether an element that a SeekHead lists is still missing.
    fn needs(&self, id: u32) -> bool {
        match id {
            ID_INFO => !self.seen_info,
            ID_TRACKS => self.tracks_raw.is_none(),
            ID_CHAPTERS => !self.seen_chapters,
            ID_ATTACHMENTS => !(self.seen_attachments || self.skip_attachments),
            ID_SEEK_HEAD => true,
            _ => false,
        }
    }

    fn pin_cues(&mut self) {
        let Some(at) = self.cues.location.filter(|_| !self.cues_pinned) else {
            return;
        };
        self.cues_pinned = true;
        let len = self.reader.size().map_or(cues::CUES_WINDOW, |size| {
            size.saturating_sub(at).min(cues::CUES_WINDOW)
        });
        if len > 0 && !self.cues.loaded {
            self.reader.hint(TransportHint::IndexAt { offset: at, len });
        }
    }
}

fn parse_ebml_header<S: ByteSource>(
    reader: &mut StreamReader<S>,
    limits: &Limits,
) -> Result<(), Error> {
    let Some(hdr_res) = reader.read_element_header()? else {
        return Err(Error::InvalidData("empty input".into()));
    };
    let Ok(hdr) = hdr_res else {
        return Err(Error::InvalidData("malformed EBML header".into()));
    };
    if hdr.id != ID_EBML {
        return Err(Error::InvalidData("missing EBML header".into()));
    }
    let Some(size) = hdr.size else {
        return Err(Error::InvalidData("unknown-size EBML header".into()));
    };
    if size > limits.max_mkv_ebml_header_size {
        return Err(Error::LimitExceeded {
            what: "EBML header",
            limit: limits.max_mkv_ebml_header_size,
            actual: size,
        });
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(size as usize)
        .map_err(|_| AllocError::OutOfMemory {
            requested: size as usize,
        })?;
    if !reader.read_exact_append(&mut buf, size as usize)? {
        return Err(Error::InvalidData("truncated EBML header".into()));
    }

    let mut cur = EbmlCursor::new(&buf);
    let mut doc_type = String::from("matroska");
    let mut max_id_len: u64 = 4;
    let mut max_size_len: u64 = 8;

    while let Some(elem) = cur.next_element() {
        let (id, payload) = elem.map_err(|()| Error::InvalidData("malformed EBML child".into()))?;
        match id {
            ID_DOC_TYPE => doc_type = parse_string(payload),
            ID_EBML_MAX_ID_LENGTH => {
                max_id_len = parse_uint(payload).unwrap_or(4);
            }
            ID_EBML_MAX_SIZE_LENGTH => {
                max_size_len = parse_uint(payload).unwrap_or(8);
            }
            _ => {}
        }
    }

    if max_id_len > 4 || max_size_len > 8 {
        return Err(Error::Unsupported(format!(
            "EBMLMaxIDLength={max_id_len}, EBMLMaxSizeLength={max_size_len}"
        )));
    }
    if doc_type != "matroska" && doc_type != "webm" {
        return Err(Error::InvalidData(format!(
            "unsupported DocType: {doc_type}"
        )));
    }
    Ok(())
}

pub(super) fn find_segment_header<S: ByteSource>(
    reader: &mut StreamReader<S>,
    limits: &Limits,
) -> Result<ElementHeader, Error> {
    let mut skipped: u64 = 0;
    loop {
        let Some(hdr_res) = reader.read_element_header()? else {
            return Err(Error::InvalidData("no Segment element found".into()));
        };
        let Ok(hdr) = hdr_res else {
            return Err(Error::InvalidData("malformed top-level element".into()));
        };
        if hdr.id == ID_SEGMENT {
            return Ok(hdr);
        }
        let Some(size) = hdr.size else {
            return Err(Error::InvalidData("unknown-size leading element".into()));
        };
        skipped = skipped.saturating_add(size);
        if skipped > limits.max_mkv_header_bytes {
            return Err(Error::LimitExceeded {
                what: "leading elements before Segment",
                limit: limits.max_mkv_header_bytes,
                actual: skipped,
            });
        }
        reader.skip(size)?;
    }
}

fn read_bounded_header<S: ByteSource>(
    reader: &mut StreamReader<S>,
    size: u64,
    used: &mut u64,
    limits: &Limits,
) -> Result<Option<Vec<u8>>, Error> {
    let new_used = used.saturating_add(size);
    if new_used > limits.max_mkv_header_bytes {
        return Err(Error::LimitExceeded {
            what: "Matroska header bytes",
            limit: limits.max_mkv_header_bytes,
            actual: new_used,
        });
    }
    *used = new_used;
    let mut buf = Vec::new();
    buf.try_reserve_exact(size as usize)
        .map_err(|_| AllocError::OutOfMemory {
            requested: size as usize,
        })?;
    if !reader.read_exact_append(&mut buf, size as usize)? {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn parse_seek_head(
    data: &[u8],
    segment_data_offset: u64,
    out: &mut Vec<(u32, u64)>,
    max_entries: usize,
) {
    let mut cur = EbmlCursor::new(data);
    while let Some(Ok((id, payload))) = cur.next_element() {
        if out.len() >= max_entries {
            break;
        }
        if id != ID_SEEK {
            continue;
        }
        let mut scur = EbmlCursor::new(payload);
        let mut seek_id: Option<u32> = None;
        let mut seek_pos: Option<u64> = None;
        while let Some(Ok((sid, spay))) = scur.next_element() {
            match sid {
                ID_SEEK_ID => {
                    if let Ok((v, _)) = ebml::read_element_id(spay) {
                        seek_id = Some(v);
                    }
                }
                ID_SEEK_POSITION => {
                    seek_pos = parse_uint(spay).ok();
                }
                _ => {}
            }
        }
        if let (Some(sid), Some(spos)) = (seek_id, seek_pos) {
            out.push((sid, segment_data_offset.saturating_add(spos)));
        }
    }
}

fn parse_info(
    data: &[u8],
    timestamp_scale: &mut u64,
    duration_raw: &mut Option<f64>,
    title: &mut Option<String>,
) {
    let mut cur = EbmlCursor::new(data);
    while let Some(Ok((id, payload))) = cur.next_element() {
        match id {
            ID_TIMESTAMP_SCALE => {
                if let Ok(v) = parse_uint(payload)
                    && v > 0
                {
                    *timestamp_scale = v;
                }
            }
            ID_DURATION => {
                if let Ok(f) = parse_float(payload)
                    && f.is_finite()
                    && f > 0.0
                {
                    *duration_raw = Some(f);
                }
            }
            ID_TITLE => {
                let s = parse_string(payload);
                if !s.is_empty() {
                    *title = Some(s);
                }
            }
            _ => {}
        }
    }
}

fn parse_chapters(data: &[u8]) -> Vec<Chapter> {
    let mut cur = EbmlCursor::new(data);
    let mut out = Vec::new();
    while let Some(Ok((id, payload))) = cur.next_element() {
        if id == ID_EDITION_ENTRY {
            // MKV-B07: read chapters from the first EditionEntry only.
            let mut ecur = EbmlCursor::new(payload);
            while let Some(Ok((eid, epay))) = ecur.next_element() {
                if eid == ID_CHAPTER_ATOM {
                    out.push(parse_chapter_atom(epay));
                }
            }
            break;
        }
    }
    out
}

fn parse_chapter_atom(data: &[u8]) -> Chapter {
    let mut cur = EbmlCursor::new(data);
    let mut uid: u64 = 0;
    let mut start_ns: u64 = 0;
    let mut end_ns: Option<u64> = None;
    let mut title: Option<String> = None;

    while let Some(Ok((id, payload))) = cur.next_element() {
        match id {
            ID_CHAPTER_UID => uid = parse_uint(payload).unwrap_or(0),
            ID_CHAPTER_TIME_START => start_ns = parse_uint(payload).unwrap_or(0),
            ID_CHAPTER_TIME_END => end_ns = parse_uint(payload).ok(),
            ID_CHAPTER_DISPLAY if title.is_none() => {
                let mut dcur = EbmlCursor::new(payload);
                while let Some(Ok((did, dpay))) = dcur.next_element() {
                    if did == ID_CHAP_STRING {
                        title = Some(parse_string(dpay));
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    Chapter {
        uid,
        start_ns,
        end_ns,
        title,
    }
}

/// Streams through an `Attachments` element, recording `FileData` byte ranges without
/// loading attachment payloads into memory (MKV-B08, Decision 6).
fn parse_attachments_streaming<S: ByteSource>(
    reader: &mut StreamReader<S>,
    data_offset: u64,
    size: u64,
    out: &mut Vec<Attachment>,
    max_attachments: usize,
) -> Result<(), Error> {
    let end = data_offset.saturating_add(size);
    let mut after_large_file = false;
    while reader.pos() < end {
        // The next file is probably large too. Only its names are needed (MKV-D50). Through small
        // files a reader gets faster by reading on.
        if after_large_file && reader.seekable() && !reader.ready(16) {
            reader.announce_next(ATTACHED_HEADERS.min(end - reader.pos()));
        }
        let Some(Ok(hdr)) = reader.read_element_header()? else {
            break;
        };
        let Some(esize) = hdr.size else {
            break;
        };
        let child_end = hdr.data_offset.saturating_add(esize).min(end);
        if hdr.id == ID_ATTACHED_FILE && out.len() < max_attachments {
            let mut name = String::new();
            let mut media_type = String::new();
            let mut file_off = 0u64;
            let mut file_len = 0u64;
            while reader.pos() < child_end {
                let Some(Ok(fhdr)) = reader.read_element_header()? else {
                    break;
                };
                let Some(fsize) = fhdr.size else {
                    break;
                };
                match fhdr.id {
                    ID_FILE_NAME if fsize <= 4096 => {
                        let mut b = vec![0u8; fsize as usize];
                        if reader.read_exact(&mut b)? {
                            name = parse_string(&b);
                        }
                    }
                    ID_FILE_MEDIA_TYPE if fsize <= 1024 => {
                        let mut b = vec![0u8; fsize as usize];
                        if reader.read_exact(&mut b)? {
                            media_type = parse_string(&b);
                        }
                    }
                    ID_FILE_DATA => {
                        file_off = fhdr.data_offset;
                        file_len = fsize;
                        after_large_file = fsize >= LARGE_FILE;
                        reader.skip(fsize)?;
                    }
                    _ => {
                        reader.skip(fsize)?;
                    }
                }
            }
            if file_len > 0 {
                out.push(Attachment {
                    name,
                    media_type,
                    offset: file_off,
                    length: file_len,
                });
            }
        }
        if reader.pos() < child_end {
            reader.skip(child_end - reader.pos())?;
        }
    }
    if reader.pos() < end {
        reader.skip(end - reader.pos())?;
    }
    Ok(())
}
