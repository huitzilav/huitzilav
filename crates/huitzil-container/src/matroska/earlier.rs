// SPDX-License-Identifier: MPL-2.0
//! Subtitles that began before the landing of a seek and are still on the screen there (MKV-D54).
use super::*;

/// If nothing tells when a subtitle ends, it is taken to be gone after this.
const LONGEST_US: i64 = 60_000_000;
/// How many of one track are fetched at most. The last ones count.
const MOST: usize = 32;
/// How many pictures at most are read to find one that shows the whole screen.
const PICTURES: usize = 16;
/// What is asked for before the size of a block is known.
const TEXT_BLOCK: u64 = 4 * 1024;
const PICTURE_BLOCK: u64 = 32 * 1024;
/// Blocks with less than this between them are asked for together.
const GAP: u64 = 16 * 1024;
/// The film goes on for this long before it waits for subtitles that have yet to arrive.
const PATIENCE_US: i64 = 1_000_000;
/// Up to the flags of the block in a group, which can begin at eight places.
const BLOCK_START: usize = 7 + 12 + 12 + 11;

/// What the app wants of the subtitles before a landing, and what is left of it.
#[derive(Default)]
pub(crate) struct Earlier {
    pub(crate) tracks: Vec<u32>,
    lanes: Vec<Lane>,
    pub(super) ready: VecDeque<QueuedPacket>,
    /// The picture at the landing comes before anything else.
    pub(super) begun: bool,
    /// The time of the landing.
    landed: i64,
    /// Reading goes on from here in the file.
    film: u64,
}

/// The subtitles of one track.
struct Lane {
    track: u32,
    codec: CodecId,
    entries: Vec<Entry>,
    /// The pictures before the first one have been looked at too.
    complete: bool,
}

struct Entry {
    time: i64,
    /// Its block begins here or up to seven bytes later.
    at: u64,
    len: u64,
    /// None if it has yet to arrive.
    packets: Option<VecDeque<QueuedPacket>>,
}

impl Earlier {
    pub(super) fn forget(&mut self) {
        self.lanes.clear();
        self.ready.clear();
        self.begun = false;
    }
}

impl Entry {
    fn range(&self) -> Range<u64> {
        self.at..self.at.saturating_add(self.len)
    }
}

impl Lane {
    fn new_entries(&self, cues: Vec<cues::CueEntry>) -> Vec<Entry> {
        let len = match self.codec {
            CodecId::HdmvPgs | CodecId::DvbSubtitle | CodecId::DvdSubtitle => PICTURE_BLOCK,
            _ => TEXT_BLOCK,
        };
        let entry = |c: cues::CueEntry| Entry {
            time: c.time_ticks,
            at: c.earliest(),
            len,
            packets: None,
        };
        cues.into_iter().map(entry).collect()
    }
}

impl<S: ByteSource, A: Allocator> MkvDemuxer<S, A> {
    /// Asks for the subtitles that the cues name for a landing. Only call this once the landing
    /// itself has been announced.
    pub(super) fn find_earlier(&mut self, place: Place) {
        self.earlier.landed = place.time_ticks;
        self.earlier.film = place.range.start;
        let oldest = self.oldest(place.time_ticks);
        for i in 0..self.earlier.tracks.len() {
            let id = self.earlier.tracks[i];
            let wanted = |t: &&Track| t.id == id && t.kind == TrackKind::Subtitle;
            let Some(track) = self.tracks.iter().find(wanted) else {
                continue;
            };
            let mut found = self.cues.on_screen(id, &place, oldest);
            found.drain(..found.len().saturating_sub(MOST));
            if !found.is_empty() {
                let mut lane = Lane {
                    track: id,
                    codec: track.codec.codec,
                    entries: Vec::new(),
                    complete: false,
                };
                lane.entries = lane.new_entries(found);
                self.ask_for(lane.entries.iter().map(Entry::range));
                self.earlier.lanes.push(lane);
            }
        }
    }

    fn oldest(&self, time: i64) -> i64 {
        time.saturating_sub(us_to_ticks(LONGEST_US, self.timestamp_scale))
    }

    /// Announces blocks, those close to each other together.
    fn ask_for(&mut self, ranges: impl Iterator<Item = Range<u64>>) {
        let mut ranges: Vec<_> = ranges.collect();
        ranges.sort_by_key(|r| r.start);
        ranges.dedup_by(|next, r| {
            let close = next.start <= r.end.saturating_add(GAP);
            if close {
                r.end = r.end.max(next.end);
            }
            close
        });
        for r in ranges {
            // What follows the landing comes with the film.
            let film = Some(self.earlier.film).filter(|&at| at > r.start);
            let end = film
                .into_iter()
                .chain(self.reader.size())
                .fold(r.end, u64::min);
            if r.start < end {
                self.reader.hint(TransportHint::WillRead {
                    offset: r.start,
                    len: end - r.start,
                    priority: HintPriority::Soon,
                });
            }
        }
    }

    /// Fetches what has arrived. It has to be there before the next packet of its track, and once
    /// the film has gone on for a while. An interrupted call can be repeated.
    pub(super) fn read_earlier(&mut self) -> Result<(), Error> {
        let next = self.pending_packets.front();
        if self.earlier.lanes.is_empty() || !self.earlier.begun || next.is_none() && !self.eof {
            return Ok(());
        }
        let patience = us_to_ticks(PATIENCE_US, self.timestamp_scale);
        let late = self.earlier.landed.saturating_add(patience);
        let (next, late) = next.map_or((None, true), |q| {
            (Some(q.track_id), q.pts.is_some_and(|t| t >= late))
        });
        let mut lanes = std::mem::take(&mut self.earlier.lanes);
        let mut result = Ok(());
        lanes.retain_mut(|lane| {
            if result.is_err() {
                return true;
            }
            let done = self.read_lane(lane, late || next == Some(lane.track));
            done.map_err(|e| result = Err(e)) != Ok(true)
        });
        self.earlier.lanes = lanes;
        result
    }

    /// Returns whether all of the lane has been read.
    fn read_lane(&mut self, lane: &mut Lane, wait: bool) -> Result<bool, Error> {
        loop {
            for entry in lane.entries.iter_mut().filter(|e| e.packets.is_none()) {
                let film = self.reader.go_aside(entry.at);
                let result = self.read_entry(lane.track, entry, wait);
                self.reader.go_back(film);
                match result {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(e) if e.stops() => return Err(e),
                    Err(_) => {
                        // Without it the film still plays.
                        self.diagnostics.push(Diagnostic {
                            rule: "MKV-D54",
                            offset: entry.at,
                            track: Some(lane.track),
                        });
                        entry.packets = Some(VecDeque::new());
                    }
                }
            }
            let packets = lane.entries.iter().filter_map(|e| e.packets.as_ref());
            let whole: Vec<bool> = packets
                .flatten()
                .map(|q| q.data.as_ref().map(PacketBuf::as_slice))
                .map(|data| data.is_ok_and(|b| whole_screen(lane.codec, b)))
                .collect();
            let last_whole = whole.iter().rposition(|&w| w);
            if last_whole.is_none() && !whole.is_empty() && !lane.complete {
                lane.complete = true;
                let time = lane.entries[0].time;
                let mut before = self.cues.leading_to(lane.track, time, self.oldest(time));
                before.drain(..before.len().saturating_sub(PICTURES));
                let before = lane.new_entries(before);
                self.ask_for(before.iter().map(Entry::range));
                lane.entries.splice(0..0, before);
                continue;
            }
            let packets = lane.entries.drain(..).filter_map(|e| e.packets).flatten();
            let replaces = matches!(lane.codec, CodecId::HdmvPgs | CodecId::DvbSubtitle);
            let skip = last_whole.filter(|_| replaces).unwrap_or(0);
            self.earlier.ready.extend(packets.skip(skip));
            return Ok(true);
        }
    }

    /// Reads the block of a cue. Returns false if that would have to wait and `wait` is not set.
    fn read_entry(&mut self, track: u32, entry: &mut Entry, wait: bool) -> Result<bool, Error> {
        let wrong = || Error::InvalidData("no such block".into());
        if !wait && !self.reader.ready(entry.len) {
            return Ok(false);
        }
        let found = find_block(self.reader.peek(BLOCK_START)?, track).ok_or_else(wrong)?;
        let size = found
            .size
            .filter(|&n| n <= self.largest(found.id))
            .ok_or_else(wrong)?;
        let len = found.payload as u64 + size;
        if len > entry.len {
            let begun = entry.range().end;
            entry.len = len;
            self.ask_for(std::iter::once(begun..entry.range().end));
            if !wait && !self.reader.ready(len) {
                return Ok(false);
            }
        }
        // The cue has the time of the cluster and of the block together.
        let cluster =
            u64::try_from(entry.time.saturating_sub(found.rel_ts.into())).map_err(|_| wrong())?;
        self.reader.consume(found.payload);
        let film = std::mem::take(&mut self.pending_packets);
        let result = self.read_block_of(found.id, size as usize, cluster);
        let mut packets = std::mem::replace(&mut self.pending_packets, film);
        if !result? {
            return Err(wrong());
        }
        let landed = self.earlier.landed;
        packets.retain(|q| {
            let end = q.pts.unwrap_or_default().saturating_add(q.duration);
            q.duration <= 0 || end > landed
        });
        entry.packets = Some(packets);
        Ok(true)
    }

    fn read_block_of(&mut self, id: u32, size: usize, cluster: u64) -> Result<bool, Error> {
        if id == ID_BLOCK_GROUP {
            return self.read_block_group(size, cluster);
        }
        let pos = self.reader.pos();
        let Some(block) = self.read_block(size, None)? else {
            return Ok(false);
        };
        let queued = self.parse_block_into_queue(block, pos, cluster, None, None, None);
        Ok(queued.is_ok())
    }
}

/// The SimpleBlock or BlockGroup of a cue.
#[derive(Debug, PartialEq)]
struct Found {
    id: u32,
    /// Where its data begins, and how long that is.
    payload: usize,
    size: Option<u64>,
    rel_ts: i16,
}

/// Looks for a block of this track at the eight places where it can begin.
fn find_block(bytes: &[u8], track: u32) -> Option<Found> {
    let header = |b: &[u8]| {
        let (id, n) = ebml::read_element_id(b).ok()?;
        let (size, m) = ebml::read_vint_size(b.get(n..)?).ok()?;
        Some((id, n + m, size))
    };
    (0..8).find_map(|start| {
        let (id, n, size) = header(bytes.get(start..)?)?;
        let payload = start + n;
        let mut block = bytes.get(payload..)?;
        if id == ID_BLOCK_GROUP {
            let (ID_BLOCK, n, Some(len)) = header(block)? else {
                return None;
            };
            if size.is_some_and(|size| len + n as u64 > size) {
                return None;
            }
            block = block.get(n..)?;
        } else if id != ID_SIMPLE_BLOCK {
            return None;
        }
        let (number, n) = read_vint_uint(block).ok()?;
        let &[a, b, flags] = block.get(n..n + 3)? else {
            return None;
        };
        (number == u64::from(track) && flags & 0x70 == 0).then_some(Found {
            id,
            payload,
            size,
            rel_ts: i16::from_be_bytes([a, b]),
        })
    })
}

/// Whether a subtitle shows all that is on the screen. The pictures of PGS and DVB can also change
/// what the ones before them show.
fn whole_screen(codec: CodecId, data: &[u8]) -> bool {
    match codec {
        // The composition comes first. It has a state and counts its objects.
        CodecId::HdmvPgs => match data {
            [0x16, _, _, _, _, _, _, _, _, _, state, _, _, objects, ..] => {
                state & 0xc0 != 0 || *objects == 0
            }
            _ => true,
        },
        // EN 300 743, 7.2.2: the state of the page, and its regions of six bytes each.
        CodecId::DvbSubtitle => {
            let mut rest = data;
            while let [0x0f, kind, _, _, a, b, body @ ..] = rest {
                let len = usize::from(u16::from_be_bytes([*a, *b]));
                if let (0x10, [_, state, ..]) = (kind, body) {
                    return state & 0x0c != 0 || len <= 2;
                }
                rest = body.get(len..).unwrap_or_default();
            }
            true
        }
        _ => true,
    }
}
