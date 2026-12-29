// SPDX-License-Identifier: MPL-2.0
//! MP4-D09 and D26. The real cursor and the read-ahead cursor use the same merge.
use super::{
    Allocator, ByteSource, HintPriority, Mp4Demuxer, PlannedSample, StblCursor, TrackState,
    TransportHint, WILL_READ_LOOKAHEAD_BYTES, WILL_READ_PROGRESS_BYTES,
};

// Own choice: allow 1.5 s either side of the file-order track to amortize a jump.
const LAG_MS: i128 = 1500;

#[derive(Clone, Copy)]
struct Head {
    sample: PlannedSample,
    scale: u32,
}

impl Head {
    fn peek(id: u32, ts: &TrackState, cursor: &StblCursor) -> Option<Self> {
        let s = cursor.peek(&ts.sample_table, ts.edit_offset)?;
        Some(Self {
            scale: ts.timescale,
            sample: PlannedSample {
                track_id: id,
                pos: s.pos,
                size: s.size as usize,
                dts: s.dts,
                pts: s.pts,
                duration: s.duration,
                keyframe: s.keyframe,
            },
        })
    }

    // The file-order track can cross the threshold by a whole sample. Use
    // that sample as the return reference, just as the live merge will.
    fn at_switch(mut self, ts: &TrackState, lagging: Self) -> Option<Self> {
        if self.gap(lagging, LAG_MS) > 0 {
            return Some(self);
        }
        let mut cursor = ts.stbl_cursor.clone();
        // A single timing run can span billions of samples. Defer the hint
        // until the actual switch if prediction would take too much work.
        for _ in 0..4096 {
            cursor.advance(&ts.sample_table);
            self = Self::peek(self.sample.track_id, ts, &cursor)?;
            if self.sample.pos > lagging.sample.pos {
                return None;
            }
            if self.gap(lagging, LAG_MS) > 0 {
                return Some(self);
            }
        }
        None
    }

    // Signed ticks times a 32-bit scale and 1000 fit in i128, even across zero.
    fn gap(self, other: Self, ms: i128) -> i128 {
        let a = i128::from(self.scale);
        let b = i128::from(other.scale);
        (i128::from(self.sample.dts) * b - i128::from(other.sample.dts) * a) * 1000 - ms * a * b
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Burst {
    track: usize,
    left: usize,
}

#[derive(Default)]
pub(super) struct Merge {
    enabled: bool,
    heads: Vec<Option<Head>>,
    refresh: Option<usize>,
    burst: Option<Burst>,
    announced: Vec<Option<(u64, u64)>>,
    pub(super) ahead: Option<Ahead>,
}

/// Where the cursors of the last read-ahead stopped. The next one goes on there instead of passing
/// the same samples again.
pub(super) struct Ahead {
    cursors: Vec<StblCursor>,
    heads: Vec<Option<Head>>,
    /// The end of the last sample they passed. The announcement can end inside it.
    reach: u64,
    end: u64,
}

fn choose(
    heads: &[Option<Head>],
    enabled: bool,
    burst: &mut Option<Burst>,
) -> Option<(usize, Option<usize>)> {
    if let Some(b) = *burst {
        if let (Some(track), Some(left)) = (heads[b.track], heads[b.left])
            && track.gap(left, LAG_MS) < 0
        {
            return Some((b.track, None));
        }
        *burst = None;
    }
    let mut live = heads
        .iter()
        .enumerate()
        .filter_map(|(i, h)| h.map(|v| (i, v)));
    let mut file = live.next()?;
    let mut earliest = file;
    for item in live {
        if item.1.sample.pos < file.1.sample.pos {
            file = item;
        }
        if enabled && item.1.gap(earliest.1, 0) < 0 {
            earliest = item;
        }
    }
    if file.0 != earliest.0 {
        if file.1.gap(earliest.1, LAG_MS) > 0 {
            *burst = Some(Burst {
                track: earliest.0,
                left: file.0,
            });
            return Some((earliest.0, Some(file.0)));
        }
        if file.1.gap(earliest.1, LAG_MS / 2) >= 0 {
            return Some((file.0, Some(file.0)));
        }
    }
    Some((file.0, None))
}

impl<S: ByteSource, A: Allocator> Mp4Demuxer<S, A> {
    pub(super) fn reset_merge(&mut self, enabled: bool) {
        self.merge = Merge {
            enabled: enabled && self.track_order.len() > 1,
            heads: Vec::with_capacity(self.track_order.len()),
            announced: vec![None; self.track_order.len()],
            ..Default::default()
        };
    }

    // Only one cursor can change between reads. Refresh after page preparation,
    // including on retry, so a missing page never looks like end of track.
    pub(super) fn pop_next_stbl_sample(&mut self) -> Option<PlannedSample> {
        let m = &mut self.merge;
        if let Some(i) = m.refresh.take() {
            let id = self.track_order[i];
            let ts = &self.track_states[&id];
            m.heads[i] = Head::peek(id, ts, &ts.stbl_cursor);
        } else if m.heads.is_empty() {
            for &id in &self.track_order {
                let ts = &self.track_states[&id];
                m.heads.push(Head::peek(id, ts, &ts.stbl_cursor));
            }
        }
        let previous = m.burst;
        let Some((i, warning)) = choose(&m.heads, m.enabled, &mut m.burst) else {
            self.stbl_done = true;
            return None;
        };
        m.refresh = Some(i);
        let sample = m.heads[i]?.sample;
        if previous.is_some() && m.burst.is_none() {
            // File order resumes, often at a lower offset than the burst.
            self.emit_stbl_will_read(HintPriority::Soon);
        }
        if let Some(file) = warning {
            self.announce_bursts(file);
        }
        if !self.reader.seekable() {
            self.advance_stbl(sample.track_id);
        }
        Some(sample)
    }

    // Several audio tracks may fall behind at once. Announce each once while
    // the file-order track is still playing, even on low bitrate input.
    fn announce_bursts(&mut self, file: usize) {
        let m = &mut self.merge;
        let leading = m.heads[file].unwrap();
        for (i, head) in m.heads.iter().enumerate() {
            let Some(h) = *head else { continue };
            if m.announced[i].is_some_and(|(pos, end)| {
                pos == h.sample.pos && (end > pos || leading.gap(h, LAG_MS) <= 0)
            }) || leading.gap(h, LAG_MS / 2) < 0
            {
                continue;
            }

            let Some(left) = leading.at_switch(&self.track_states[&leading.sample.track_id], h)
            else {
                // Missing lookahead or file order will get there first. Avoid
                // scanning again for this head until a switch is actually due.
                m.announced[i] = Some((h.sample.pos, h.sample.pos));
                continue;
            };
            let ts = &self.track_states[&h.sample.track_id];
            let mut cursor = ts.stbl_cursor.clone();
            let offset = h.sample.pos;
            let limit = offset
                .saturating_add(WILL_READ_PROGRESS_BYTES)
                .min(self.reader.size().unwrap_or(u64::MAX));
            let mut end = offset;
            while let Some(next) = Head::peek(h.sample.track_id, ts, &cursor) {
                if next.sample.pos != end || next.gap(left, LAG_MS) >= 0 {
                    break;
                }
                end = end.saturating_add(next.sample.size as u64).min(limit);
                if end >= limit {
                    break;
                }
                cursor.advance(&ts.sample_table);
            }
            m.announced[i] = Some((offset, end));
            if end > offset {
                self.reader.emit_hint(TransportHint::WillRead {
                    offset,
                    len: end - offset,
                    priority: HintPriority::Soon,
                });
            }
        }
    }

    pub(super) fn emit_stbl_will_read(&mut self, priority: HintPriority) {
        self.bytes_since_will_read = 0;
        let states: Vec<_> = self
            .track_order
            .iter()
            .map(|id| &self.track_states[id])
            .collect();
        let mut heads: Vec<_> = (self.track_order.iter().zip(&states))
            .map(|(&id, ts)| Head::peek(id, ts, &ts.stbl_cursor))
            .collect();
        let mut burst = self.merge.burst;
        let Some((mut i, _)) = choose(&heads, self.merge.enabled, &mut burst) else {
            return;
        };
        let initial = burst;
        let first = heads[i].unwrap().sample.pos;
        let start = if let Some(b) = initial {
            self.merge.announced[b.track]
                .filter(|&(from, to)| from <= first && first < to)
                .map_or(first, |(_, to)| to)
        } else {
            first.max(self.last_will_read_end)
        };
        let cap = if burst.is_some() {
            WILL_READ_PROGRESS_BYTES
        } else {
            WILL_READ_LOOKAHEAD_BYTES
        };
        let limit = first
            .saturating_add(cap)
            .min(self.reader.size().unwrap_or(u64::MAX));
        if start >= limit {
            return;
        }
        let known =
            self.merge.ahead.take().filter(|a| {
                initial.is_none() && a.end == self.last_will_read_end && first <= a.end
            });
        let (mut cursors, mut reach) = if let Some(a) = known {
            heads = a.heads;
            // No burst began before this place, or the cursors would not have been kept.
            let Some((next, _)) = choose(&heads, self.merge.enabled, &mut burst) else {
                return;
            };
            i = next;
            (a.cursors, a.reach)
        } else {
            (
                states.iter().map(|ts| ts.stbl_cursor.clone()).collect(),
                first,
            )
        };
        let mut end = reach.min(limit);
        while end < limit {
            let s = heads[i].unwrap().sample;
            if s.pos > end || s.pos < first {
                break;
            }
            reach = reach.max(s.pos.saturating_add(s.size as u64));
            end = reach.min(limit);
            cursors[i].advance(&states[i].sample_table);
            heads[i] = Head::peek(s.track_id, states[i], &cursors[i]);

            let Some((next, _)) = choose(&heads, self.merge.enabled, &mut burst) else {
                break;
            };
            if initial != burst {
                break;
            }
            i = next;
        }
        if end > start {
            if let Some(b) = initial {
                self.merge.announced[b.track] = Some((first, end));
            } else {
                self.last_will_read_end = end;
                // A missing head can be a page of the index that comes later.
                if end == limit && burst.is_none() && heads.iter().all(Option::is_some) {
                    self.merge.ahead = Some(Ahead {
                        cursors,
                        heads,
                        reach,
                        end,
                    });
                }
            }
            self.initial_will_read_emitted = true;
            self.reader.emit_hint(TransportHint::WillRead {
                offset: start,
                len: end - start,
                priority,
            });
        }
    }
}
impl Merge {
    pub(super) fn reset(&mut self) {
        self.heads.clear();
        self.refresh = None;
        self.burst = None;
        self.announced.fill(None);
        self.ahead = None;
    }
}
