// SPDX-License-Identifier: MPL-2.0
//! MP4-D44. Follow box boundaries ahead of the walk. Only the walk reports bad input.
use super::moov_walk::{Table, table_plan};
use super::{ByteSource, Error, HintPriority, IoError, TransportHint, parse_box_header_slice};
use std::collections::{BTreeMap, VecDeque};

struct Window {
    start: u64,
    filled: usize,
    bytes: Vec<u8>,
}

impl Window {
    fn next(&self) -> u64 {
        self.start + self.filled as u64
    }

    fn fill(&mut self, source: &mut impl ByteSource) -> Result<bool, Error> {
        if source.aborted() {
            return Err(IoError::Aborted.into());
        }
        let offset = self.next();
        let n = match source.read_at(offset, &mut self.bytes[self.filled..]) {
            Ok(n) => n,
            Err(IoError::Aborted) => return Err(IoError::Aborted.into()),
            Err(_) => 0,
        };
        self.filled += n;
        Ok(n != 0)
    }
}

struct Lead {
    pos: u64,
    ends: Vec<u64>,
    window: usize,
    tkhd: bool,
    samples: Option<u64>,
    saw_sizes: bool,
}

impl Lead {
    fn top(pos: u64, end: u64) -> Self {
        Self {
            pos,
            ends: vec![end],
            window: 0,
            tkhd: false,
            samples: None,
            saw_sizes: false,
        }
    }

    fn guess(&mut self, kind: &[u8; 4], header: &[u8], len: u64) -> Option<u64> {
        match kind {
            b"stts" if len <= header.len() as u64 => {
                let header = &header[..len as usize];
                let runs = u32::from_be_bytes(header.get(4..8)?.try_into().ok()?);
                if runs <= 1024 {
                    let entries = header.get(8..8 + runs as usize * 8)?;
                    self.samples = Some(
                        entries
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(|r| u64::from(u32::from_be_bytes(r[..4].try_into().unwrap())))
                            .sum(),
                    );
                }
            }
            b"stsz" => self.saw_sizes = true,
            b"ctts" | b"stsc" if !self.saw_sizes && len >= super::moov_walk::min_skip(true) => {
                return self.pos.checked_add(20 + 4 * self.samples?);
            }
            _ => (),
        }
        None
    }

    fn need(&self) -> u64 {
        (self.ends.last().unwrap() - self.pos).min(32)
    }
}

pub(super) struct Scout {
    windows: Vec<Window>,
    announced: BTreeMap<u64, u64>,
    queue: VecDeque<Lead>,
    end: u64,
    late: bool,
    first_picture: bool,
    left: usize,
}

impl Scout {
    pub fn new(
        source: &mut impl ByteSource,
        start: u64,
        end: u64,
        base: u64,
        probe: Vec<u8>,
        late: bool,
        after_mdat: bool,
    ) -> Self {
        let window = Window {
            start: base,
            filled: probe.len(),
            bytes: probe,
        };
        let mut scout = Self {
            announced: BTreeMap::from([(base, window.next())]),
            windows: vec![window],
            queue: VecDeque::new(),
            end,
            late,
            first_picture: !late && !after_mdat,
            left: 4096,
        };
        scout.schedule(source, Lead::top(start, end), 0);
        scout
    }

    fn find(&self, pos: u64, n: u64) -> Option<usize> {
        self.windows
            .iter()
            .position(|w| w.start <= pos && pos + n <= w.start + w.bytes.len() as u64)
    }

    fn finish(&mut self, source: &mut impl ByteSource) {
        if self.first_picture {
            let end = self
                .end
                .saturating_add(64 * 1024)
                .min(source.size().unwrap_or(u64::MAX));
            self.announce(source, self.end, end);
        }
    }

    fn schedule(&mut self, source: &mut impl ByteSource, mut lead: Lead, back: u64) {
        if lead.need() < 8 && lead.ends.len() == 1 {
            self.finish(source);
            return;
        }
        if self.left == 0 {
            return;
        }
        if let Some(i) = self.find(lead.pos, lead.need()) {
            lead.window = i;
        } else {
            if self.windows.len() == 64 {
                return;
            }
            let len = super::paged_index::page_size() + 64;
            let start = lead
                .pos
                .saturating_sub(back.min(len - 64))
                .max(self.windows[0].start);
            let end = start.saturating_add(len).min(self.end);
            // Leave room for the track headers before its first page.
            let ahead = if back > 0 && !super::tiny_index() {
                2048
            } else {
                0
            };
            self.announce(source, start, end.saturating_add(ahead).min(self.end));
            lead.window = self.windows.len();
            self.windows.push(Window {
                start,
                filled: 0,
                bytes: vec![0; (end - start) as usize],
            });
        }
        self.queue.push_back(lead);
    }

    // Keep disjoint ranges so a later window or the walk only announces the missing part.
    pub fn announce(&mut self, source: &mut impl ByteSource, mut start: u64, end: u64) {
        while start < end {
            if let Some((_, &stop)) = self.announced.range(..=start).next_back()
                && start < stop
            {
                start = stop;
                continue;
            }
            let stop = self
                .announced
                .range(start + 1..end)
                .next()
                .map_or(end, |(&s, _)| s);
            if self.announced.len() < 8192 {
                self.announced.insert(start, stop);
            }
            source.hint(TransportHint::WillRead {
                offset: start,
                len: stop - start,
                priority: HintPriority::Now,
            });
            start = stop;
        }
    }

    fn follow(&mut self, source: &mut impl ByteSource, mut lead: Lead) {
        while self.left > 0 {
            let depth = lead.ends.len() - 1;
            let end = lead.ends[depth];
            if lead.need() < 8 {
                if depth == 0 {
                    self.finish(source);
                }
                if depth <= 1 {
                    return;
                }
                lead.pos = end;
                lead.ends.pop();
                continue;
            }
            let pos = lead.pos;
            let Some(i) = self.find(pos, lead.need()) else {
                self.schedule(source, lead, 0);
                return;
            };
            let w = &self.windows[i];
            if w.next() < pos + lead.need() {
                self.schedule(source, lead, 0);
                return;
            }
            self.left -= 1;
            let data = &w.bytes[(pos - w.start) as usize..w.filled];
            let Some(h) = parse_box_header_slice(data, 0) else {
                return;
            };
            let len = h.total_size.unwrap_or(end - pos);
            if len < h.header_size || len > end - pos {
                return;
            }
            let next = pos + len;
            let payload = pos + h.header_size;
            let kind = &h.box_type;
            lead.pos = next;
            if depth == 0 && kind == b"mvex" {
                self.first_picture = false;
            }
            if depth == 1 && kind == b"tkhd" {
                lead.tkhd = true;
            }
            if [b"trak", b"mdia", b"minf", b"stbl"].get(depth) == Some(&kind) {
                if depth == 0 {
                    self.schedule(source, Lead::top(next, end), 1024);
                }
                lead.ends.push(next);
                lead.pos = payload;
            } else if depth == 4 {
                let header = &data[h.header_size as usize..];
                let plan = table_plan(
                    kind,
                    payload,
                    next,
                    header,
                    lead.tkhd && len >= super::moov_walk::min_skip(true),
                );
                // Include the offset table header as well as its full first page.
                if let Some(at) = lead.guess(kind, header, next - payload) {
                    self.announce(
                        source,
                        at.saturating_sub(1024).max(self.windows[0].start),
                        at.saturating_add(16 * 1024 + 64).min(self.end),
                    );
                }
                let stop = match plan {
                    Table::Page(_) if self.late => continue,
                    Table::Page(page) => page.missing(0).map(|(p, n)| p + n).unwrap(),
                    Table::Runs(..) => {
                        next.min(payload.saturating_add(8 + super::paged_index::page_size()))
                    }
                    Table::Whole => next,
                    Table::Other => continue,
                };
                self.announce(source, pos, stop);
            }
        }
    }

    fn ready(&self, source: &impl ByteSource, lead: &Lead) -> bool {
        let next = self.windows[lead.window].next();
        next >= lead.pos + lead.need() || source.resident(next, 1)
    }

    pub fn bytes(
        &mut self,
        source: &mut impl ByteSource,
        pos: u64,
        n: usize,
    ) -> Result<Option<&[u8]>, Error> {
        let Some(wanted) = self.find(pos, n as u64) else {
            return Ok(None);
        };
        loop {
            if let Some(j) = self.queue.iter().position(|l| self.ready(source, l)) {
                let lead = self.queue.remove(j).unwrap();
                if self.windows[lead.window].next() >= lead.pos + lead.need() {
                    self.follow(source, lead);
                } else if self.windows[lead.window].fill(source)? {
                    self.queue.insert(j, lead);
                } else {
                    self.queue.clear();
                    return Ok(None);
                }
                continue;
            }
            if self.windows[wanted].next() >= pos + n as u64 {
                break;
            }
            let i = self.queue.front().map_or(wanted, |l| l.window.min(wanted));
            if !self.windows[i].fill(source)? {
                self.queue.clear();
                return Ok(None);
            }
        }
        let w = &self.windows[wanted];
        Ok(Some(&w.bytes[(pos - w.start) as usize..w.filled]))
    }
}
