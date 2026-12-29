// SPDX-License-Identifier: MPL-2.0
//! MP4-D37. Walk container headers and pass compacted metadata to the ordinary parser.

use super::paged_index::{Page, Pages};
use super::scout::Scout;
use super::{
    ByteSource, Error, HintPriority, TransportHint, parse_box_header_slice, read_available_at,
    read_exact_at,
};
use std::collections::{HashMap, HashSet};

pub(super) const THRESHOLD: u64 = 1024 * 1024;
const MIN_SKIP: u64 = 256 * 1024;
const WINDOW: u64 = 16 * 1024;
/// So much of an index can be left for a source to bring it whole.
const REST: u64 = 4 * 1024 * 1024;

pub(super) struct Movie {
    pub payload: Vec<u8>,
    pub pages: HashMap<u32, Pages>,
    pub remaining: u64,
}

pub(super) fn walk(
    source: &mut impl ByteSource,
    start: u64,
    len: u64,
    limits: &super::Limits,
    (base, mut probe): (u64, Vec<u8>),
    start_time: Option<i64>,
    after_mdat: bool,
) -> Result<Movie, Error> {
    let limit = limits.max_box_size;
    let end = start.checked_add(len).ok_or_else(truncated)?;
    if source.size().is_some_and(|size| end > size)
        || (source.size().is_none() && !read_exact_at(source, end - 1, &mut [0])?)
    {
        return Err(truncated());
    }
    let probe_end = base + probe.len() as u64;
    let distant = probe_end < end && !source.resident(probe_end, end - probe_end);
    if distant && end - probe_end <= REST {
        // MP4-D52. A source that knows the line may bring it beside the parts.
        source.hint(TransportHint::Keep {
            offset: probe_end,
            len: end - probe_end,
        });
    }
    let scout = distant.then(|| {
        Scout::new(
            source,
            start,
            end,
            base,
            std::mem::take(&mut probe),
            start_time.is_some_and(|t| t > 0),
            after_mdat,
        )
    });
    let mut walker = Walker {
        source,
        start_time,
        prediction: start_time.filter(|&t| t > 0).map(|t| (t, limits)),
        limit,
        remaining: limit,
        end,
        base,
        window: probe,
        scout,
        skip: min_skip(distant),
        announced: 0..0,
        out: Vec::new(),
        id: None,
        seen: HashSet::new(),
        repeated: false,
        pages: HashMap::new(),
        postponed: Vec::new(),
        first: None,
    };
    walker.children(start, end, 0)?;
    walker.announce_guess()?;
    walker.fill_postponed(true)?;
    Ok(Movie {
        payload: walker.out,
        pages: walker.pages,
        remaining: walker.remaining,
    })
}

pub(super) fn min_skip(distant: bool) -> u64 {
    if super::tiny_index() {
        24
    } else if distant {
        32 * 1024
    } else {
        MIN_SKIP
    }
}

fn truncated() -> Error {
    Error::InvalidHeader("truncated moov child".into())
}

struct PostponedTable {
    composition: bool,
    offset: u64,
    destination: std::ops::Range<usize>,
}

struct Walker<'a, S> {
    source: &'a mut S,
    start_time: Option<i64>,
    prediction: Option<(i64, &'a super::Limits)>,
    limit: u64,
    remaining: u64,
    end: u64,
    base: u64,
    window: Vec<u8>,
    scout: Option<Scout>,
    skip: u64,
    /// The last part of the index that the source was told about.
    announced: std::ops::Range<u64>,
    out: Vec<u8>,
    id: Option<u32>,
    seen: HashSet<u32>,
    /// The current trak repeats an earlier id and is left out.
    repeated: bool,
    pages: HashMap<u32, Pages>,
    postponed: Vec<PostponedTable>,
    /// The landing planned without the whole composition offsets of the first track.
    first: Option<(super::start_hint::FirstTrack, (u64, u64))>,
}

impl<S: ByteSource> Walker<'_, S> {
    fn bytes(&mut self, pos: u64, n: usize) -> Result<&[u8], Error> {
        if let Some(scout) = &mut self.scout
            && let Some(data) = scout.bytes(self.source, pos, n)?
        {
            return Ok(&data[..n]);
        }
        if pos < self.base || pos + n as u64 > self.base + self.window.len() as u64 {
            let old_end = self.base + self.window.len() as u64;
            let start = if pos >= old_end && pos - old_end < self.skip {
                old_end
            } else {
                pos
            };
            let len = (self.end - start).min(pos - start + WINDOW.max(n as u64)) as usize;
            // Otherwise a source may take it for a skip and read on from there.
            announce(
                self.source,
                &mut self.announced,
                self.end,
                start,
                len as u64,
            );
            self.window.resize(len, 0);
            // A source can claim more than it has. Only what is asked for has to be there.
            let there = read_available_at(self.source, start, &mut self.window)?;
            self.window.truncate(there);
            self.base = start;
        }
        let i = (pos - self.base) as usize;
        self.window.get(i..i + n).ok_or_else(truncated)
    }

    fn children(&mut self, mut pos: u64, end: u64, depth: usize) -> Result<(), Error> {
        while end - pos >= 8 {
            let h = parse_box_header_slice(self.bytes(pos, (end - pos).min(32) as usize)?, 0)
                .ok_or_else(truncated)?;
            let len = h.total_size.unwrap_or(end - pos);
            if len < h.header_size || len > end - pos {
                return Err(truncated());
            }
            let next = pos + len;
            let kind = &h.box_type;
            if depth == 0 {
                self.id = None;
            }
            let payload = pos + h.header_size;
            if depth == 1 && kind == b"tkhd" {
                self.id = super::boxes::parse_tkhd(
                    self.bytes(payload, (next - payload).min(24) as usize)?,
                )
                .map(|v| v.0);
                // Pages are attached by track id, so only the first trak with an id is kept.
                if self.id.is_some_and(|id| !self.seen.insert(id)) {
                    self.repeated = true;
                    return Ok(());
                }
            }
            if self.out.len() as u64 > self.limit {
                return Err(Error::LimitExceeded {
                    what: "moov metadata",
                    limit: self.limit,
                    actual: self.out.len() as u64,
                });
            }
            let large = len >= self.skip;
            let mut table = false;
            if depth == 4 {
                let can_page = next - payload >= 12 && large && self.id.is_some();
                let header = if can_page {
                    self.bytes(payload, 12)?
                } else {
                    &[]
                };
                match table_plan(kind, payload, next, header, can_page) {
                    Table::Whole => table = true,
                    Table::Other => (),
                    plan => {
                        self.defer(self.id.unwrap(), kind, payload, next, plan)?;
                        if self.start_time.is_some() && self.scout.is_none() {
                            self.announce(next, WINDOW);
                        }
                        pos = next;
                        continue;
                    }
                }
            }
            if kind == b"trak" && self.scout.is_none() {
                self.announce(next, WINDOW);
            }
            if !matches!(kind, b"free" | b"skip") {
                let mark = self.out.len();
                if [b"trak", b"mdia", b"minf", b"stbl"].get(depth) == Some(&kind) {
                    let pending = self.postponed.len();
                    self.out.extend([0; 4]);
                    self.out.extend(kind);
                    self.children(pos + h.header_size, next, depth + 1)?;
                    if std::mem::take(&mut self.repeated) {
                        self.out.truncate(mark);
                        self.postponed.truncate(pending);
                        pos = next;
                        continue;
                    }
                    let size = u32::try_from(self.out.len() - mark).map_err(|_| truncated())?;
                    self.out[mark..mark + 4].copy_from_slice(&size.to_be_bytes());
                    if depth == 0
                        && let Some((time, limits)) = self.prediction.take()
                    {
                        // On a distant source the pages come while the offsets still arrive.
                        self.fill_postponed(self.scout.is_none())?;
                        let first = super::start_hint::plan_first_track(
                            self.source,
                            &self.out,
                            &self.pages,
                            time,
                            limits,
                        );
                        let offsets = self
                            .postponed
                            .first()
                            .map(|t| (t.offset, t.destination.len() as u64));
                        self.first = first.zip(offsets);
                    }
                } else if matches!(
                    (depth, kind),
                    (0, b"mvhd" | b"mvex")
                        | (1, b"tkhd" | b"edts")
                        | (2, b"mdhd" | b"hdlr")
                        | (4, b"stsd")
                ) || table
                {
                    if table {
                        self.charge_table(kind, payload, next)?;
                    }
                    self.copy_box(pos, next, table && large, kind == b"ctts")?;
                }
            }
            pos = next;
        }
        Ok(())
    }

    fn charge(&mut self, cost: u64) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(cost)
            .ok_or(Error::LimitExceeded {
                what: "movie index",
                limit: self.limit,
                actual: (self.limit - self.remaining).saturating_add(cost),
            })?;
        Ok(())
    }
    fn charge_table(&mut self, kind: &[u8; 4], pos: u64, end: u64) -> Result<(), Error> {
        if end - pos < 8 {
            return Ok(());
        }
        let header = self.bytes(pos, 8)?;
        let count = u64::from(u32::from_be_bytes(header[4..8].try_into().unwrap()));
        let (width, retained) = match kind {
            b"stsc" | b"ctts" | b"stts" => return Ok(()), // Charged when packed.
            b"co64" => (8, 8),
            b"stco" | b"stss" => (4, 4),
            b"stsz" if count != 0 => return Ok(()),
            _ => return self.charge((end - pos).saturating_sub(12)),
        };
        self.charge(count.min((end - pos - 8) / width).saturating_mul(retained))
    }

    fn defer(
        &mut self,
        id: u32,
        kind: &[u8; 4],
        pos: u64,
        end: u64,
        plan: Table,
    ) -> Result<(), Error> {
        if let Table::Runs(prefix) = plan {
            let runs = &mut self.pages.entry(id).or_default().runs;
            if kind == b"stsc" {
                runs.chunks = Some(prefix);
            } else {
                runs.composition = Some(prefix);
            }
            if let Some(scout) = &mut self.scout {
                scout.announce(
                    self.source,
                    pos + 8,
                    end.min(pos.saturating_add(8 + super::paged_index::page_size())),
                );
            } else {
                self.source.hint(TransportHint::WillRead {
                    offset: pos + 8,
                    len: (end - pos - 8).min(WINDOW),
                    priority: HintPriority::Now,
                });
            }
            return Ok(());
        }
        let Table::Page(page) = plan else {
            unreachable!()
        };
        self.charge(page.capacity())?;
        if !self.start_time.is_some_and(|t| t > 0) {
            if let Some(scout) = &mut self.scout {
                let (start, len) = page.missing(0).unwrap();
                scout.announce(self.source, start, start + len);
            } else {
                page.hint(self.source, 0, HintPriority::Now);
            }
        }
        let pages = self.pages.entry(id).or_default();
        // Keep the count for the ordinary parser's duration and D19 checks.
        if matches!(kind, b"stsz" | b"stz2") {
            self.out.extend(b"\0\0\0\x14stsz\0\0\0\0\0\0\0\x01");
            self.out.extend(page.count.to_be_bytes());
            pages.sizes = Some(page);
        } else {
            self.out.extend(b"\0\0\0\x14stco\0\0\0\0\0\0\0\x01\0\0\0\0");
            pages.chunks = Some(page);
        }
        Ok(())
    }

    /// Composition offsets can be left for later. The others say where the landing is.
    fn fill_postponed(&mut self, composition: bool) -> Result<(), Error> {
        let ready = |t: &mut PostponedTable| composition || !t.composition;
        for table in self.postponed.extract_if(.., ready) {
            if !read_exact_at(self.source, table.offset, &mut self.out[table.destination])? {
                return Err(truncated());
            }
        }
        Ok(())
    }

    /// MP4-D45 for composition offsets that are read whole.
    fn announce_guess(&mut self) -> Result<(), Error> {
        match self.first.take() {
            Some((first, offsets)) => first.announce_guess(self.source, offsets),
            None => Ok(()),
        }
    }

    fn announce(&mut self, start: u64, len: u64) {
        announce(self.source, &mut self.announced, self.end, start, len)
    }

    fn copy_box(
        &mut self,
        mut pos: u64,
        end: u64,
        postpone: bool,
        composition: bool,
    ) -> Result<(), Error> {
        let actual = self.out.len() as u64 + (end - pos);
        if actual > self.limit {
            return Err(Error::LimitExceeded {
                what: "moov metadata",
                limit: self.limit,
                actual,
            });
        }
        if let Some(scout) = &mut self.scout {
            if let Some(data) = scout.bytes(self.source, pos, 8)? {
                let n = (end - pos).min(data.len() as u64) as usize;
                self.out.extend_from_slice(&data[..n]);
                pos += n as u64;
            }
            if pos == end {
                return Ok(());
            }
            scout.announce(self.source, pos, end);
            let destination = self.out.len()..usize::try_from(actual).map_err(|_| truncated())?;
            self.out.resize(destination.end, 0);
            if postpone {
                self.postponed.push(PostponedTable {
                    composition,
                    offset: pos,
                    destination,
                });
            } else if !read_exact_at(self.source, pos, &mut self.out[destination])? {
                return Err(truncated());
            }
            return Ok(());
        }
        if postpone {
            let size = usize::try_from(actual).map_err(|_| truncated())?;
            self.announce(end, WINDOW);
            self.source.hint(TransportHint::WillRead {
                offset: pos,
                len: end - pos,
                priority: HintPriority::Now,
            });
            self.postponed.push(PostponedTable {
                composition,
                offset: pos,
                destination: self.out.len()..size,
            });
            self.out.resize(size, 0);
            // Don't bridge the unread tail as a short gap on the next header read.
            if self.base + self.window.len() as u64 <= end {
                self.window.clear();
                self.base = end;
            }
            return Ok(());
        }
        // The table and the header behind it take one round trip then, not one for each window.
        if self.base + (self.window.len() as u64) < end {
            self.announce(pos, end - pos + WINDOW);
        }
        while pos < end {
            let n = (end - pos).min(WINDOW) as usize;
            self.bytes(pos, n)?;
            let i = (pos - self.base) as usize;
            self.out.extend_from_slice(&self.window[i..i + n]);
            pos += n as u64;
        }
        Ok(())
    }
}

pub(super) enum Table {
    Other,
    Whole,
    Runs(super::runs::Prefix),
    Page(Page),
}

pub(super) fn table_plan(
    kind: &[u8; 4],
    pos: u64,
    end: u64,
    header: &[u8],
    can_page: bool,
) -> Table {
    if !matches!(
        kind,
        b"stts" | b"stsz" | b"stz2" | b"ctts" | b"stss" | b"stco" | b"co64" | b"stsc"
    ) {
        return Table::Other;
    }
    if !can_page || end - pos < 12 {
        return Table::Whole;
    }
    let word = |i| u32::from_be_bytes(header[i..i + 4].try_into().unwrap());
    if kind == b"stsc" || (kind == b"ctts" && header[0] == 0) {
        let width = if kind == b"stsc" { 12 } else { 8 };
        let count = word(4);
        if count == 0 || end - pos - 8 < width {
            return Table::Whole;
        }
        let prefix = super::runs::Prefix::new(pos + 8, end, count, width);
        return Table::Runs(prefix);
    }
    let (bits, start, count) = match kind {
        b"stsz" if word(4) == 0 => (32, pos + 12, word(8)),
        b"stz2" if matches!(header[7], 4 | 8 | 16) => (u64::from(header[7]), pos + 12, word(8)),
        b"stco" => (32, pos + 8, word(4)),
        b"co64" => (64, pos + 8, word(4)),
        _ => return Table::Whole,
    };
    let page = Page::new(start, end, bits, count);
    if page.count == 0 {
        return Table::Whole;
    }
    Table::Page(page)
}

fn announce(
    source: &mut impl ByteSource,
    announced: &mut std::ops::Range<u64>,
    limit: u64,
    start: u64,
    len: u64,
) {
    let end = start.saturating_add(len).min(limit);
    let known = announced.start <= start && end <= announced.end;
    if start < end && !known {
        *announced = start..end;
        source.hint(TransportHint::WillRead {
            offset: start,
            len: end - start,
            priority: HintPriority::Now,
        });
    }
}
