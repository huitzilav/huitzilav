// SPDX-License-Identifier: MPL-2.0
//! Long films that are never whole in memory, and a line to a distant server.
use huitzil_core::{ByteSource, HintPriority, IoError, TransportHint};
use std::ops::Range;
use std::sync::{Arc, Mutex};

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * KIB;
/// Every cluster has one picture and takes this much of the file.
pub const CLUSTER: u64 = 64 * KIB;
/// Milliseconds between two clusters.
pub const STEP: u64 = 500;

pub fn element(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out = header(id, body.len() as u64);
    out.extend(body);
    out
}

fn header(id: u32, size: u64) -> Vec<u8> {
    let bytes = id.to_be_bytes();
    let first = bytes.iter().position(|&b| b != 0).unwrap();
    let mut out = bytes[first..].to_vec();
    out.extend((1 << 56 | size).to_be_bytes());
    out
}

pub fn uint(id: u32, value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

pub const CUES: u32 = 0x1c53_bb6b;
const SEEK_HEAD: u32 = 0x114d_9b74;
const INFO: u32 = 0x1549_a966;
const TRACKS: u32 = 0x1654_ae6b;
const TAGS: u32 = 0x1254_c367;
const ATTACHMENTS: u32 = 0x1941_a469;
const CHAPTERS: u32 = 0x1043_a770;
// Names for places in the tests, not ids.
const CLUSTERS: u32 = 1;
const SECOND: u32 = 2;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Place {
    Front,
    End,
    /// Nothing says where they are.
    Unlisted,
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub cues: Place,
    /// Size of all cues. There is one cue point per cluster.
    pub cue_bytes: u64,
    /// Number and size of the fonts before the first cluster.
    pub fonts: (u32, u64),
    pub tags: u64,
    /// The second list has all but Info and Tracks and is the last element.
    pub two_seek_heads: bool,
    pub tracks_at_end: bool,
    pub chapters_at_end: bool,
    pub sound_tracks: u8,
    /// One track of them, without any line.
    pub subtitles: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            cues: Place::End,
            cue_bytes: 100 * KIB,
            fonts: (0, 0),
            tags: 200,
            two_seek_heads: false,
            tracks_at_end: false,
            chapters_at_end: false,
            sound_tracks: 1,
            subtitles: false,
        }
    }
}

/// The bytes before and after the clusters, which follow from their number.
pub struct Film {
    pub front: Vec<u8>,
    pub clusters: u64,
    pub end: Vec<u8>,
    pub cues: Range<u64>,
}

/// How a cluster begins. The rest of it is the picture, filled with the number of the cluster.
fn cluster(i: u64) -> Vec<u8> {
    let block = |track: u8, len: u64| {
        let mut b = header(0xa3, len + 4);
        b.extend([0x80 | track, 0, 0, 0x80]);
        b
    };
    let mut out = header(0x1f43_b675, CLUSTER - 12);
    out.extend(uint(0xe7, i * STEP));
    out.extend(block(2, 8));
    out.extend(i.to_be_bytes());
    let used = out.len() as u64 + block(1, 0).len() as u64;
    out.extend(block(1, CLUSTER - used));
    out
}

fn cue_point(i: u64, first: u64) -> Vec<u8> {
    let position = [
        uint(0xf7, 1),
        uint(0xf1, first + i * CLUSTER),
        uint(0xf0, 35),
    ];
    element(
        0xbb,
        &[uint(0xb3, i * STEP), element(0xb7, &position.concat())].concat(),
    )
}

pub fn track(id: u64, kind: u64, codec: &str) -> Vec<u8> {
    let entry = [
        uint(0xd7, id),
        uint(0x83, kind),
        element(0x86, codec.as_bytes()),
    ];
    element(0xae, &entry.concat())
}

pub fn seek_head(entries: &[(u32, u64)]) -> Vec<u8> {
    let entry = |&(id, at): &(u32, u64)| {
        element(
            0x4dbb,
            &[
                element(
                    0x53ab,
                    &(if id == SECOND { SEEK_HEAD } else { id }).to_be_bytes(),
                ),
                uint(0x53ac, at),
            ]
            .concat(),
        )
    };
    element(
        SEEK_HEAD,
        &entries.iter().flat_map(entry).collect::<Vec<_>>(),
    )
}

/// Where each element begins, counted from the first one in the segment.
type Places = Vec<(u32, u64)>;

fn fonts((count, size): (u32, u64)) -> Vec<u8> {
    let font = |i| {
        let parts = [
            element(0x466e, format!("font{i:02}.ttf").as_bytes()),
            element(0x4660, b"font/ttf"),
            element(0x465c, &vec![7; size as usize]),
        ];
        element(0x61a7, &parts.concat())
    };
    element(
        ATTACHMENTS,
        &(0..count).map(font).collect::<Vec<_>>().concat(),
    )
}

impl Film {
    pub fn new(l: &Layout) -> Self {
        // Every number takes eight bytes, so the first pass finds all the places.
        let (_, places) = Self::build(l, &vec![]);
        Self::build(l, &places).0
    }

    fn build(l: &Layout, places: &Places) -> (Self, Places) {
        let at = |id| places.iter().find(|p| p.0 == id).map_or(0, |p| p.1);
        let clusters = l.cue_bytes / cue_point(0, 0).len() as u64;
        let seconds = element(0x4489, &((clusters * STEP) as f64).to_be_bytes());
        let info = [uint(0x2ad7b1, 1_000_000), seconds].concat();
        let mut tracks = track(1, 1, "V_VP9");
        for id in 0..l.sound_tracks {
            tracks.extend(track(2 + u64::from(id), 2, "A_OPUS"));
        }
        if l.subtitles {
            tracks.extend(track(20, 17, "S_TEXT/UTF8"));
        }
        let first = at(CLUSTERS);
        let points: Vec<_> = (0..clusters).map(|i| cue_point(i, first)).collect();
        let cues = points.concat();

        let mut listed = vec![INFO, TRACKS];
        let mut others = vec![CHAPTERS, ATTACHMENTS, TAGS];
        if l.cues != Place::Unlisted {
            others.push(CUES);
        }
        if l.two_seek_heads {
            listed.push(SECOND);
        } else {
            listed.append(&mut others);
        }
        let list = |ids: &[u32]| seek_head(&ids.iter().map(|&id| (id, at(id))).collect::<Vec<_>>());
        let elements = [
            (SEEK_HEAD, false, list(&listed)),
            (INFO, false, element(INFO, &info)),
            (TRACKS, l.tracks_at_end, element(TRACKS, &tracks)),
            (
                CHAPTERS,
                l.chapters_at_end,
                element(CHAPTERS, &element(0x45b9, &[])),
            ),
            (ATTACHMENTS, false, fonts(l.fonts)),
            (TAGS, false, element(TAGS, &vec![0; l.tags as usize])),
            (CUES, l.cues != Place::Front, element(CUES, &cues)),
            (
                SECOND,
                true,
                if l.two_seek_heads {
                    list(&others)
                } else {
                    vec![]
                },
            ),
        ];
        let mut places = vec![];
        let (mut front, mut end) = (vec![], vec![]);
        for (id, _, bytes) in elements.iter().filter(|e| !e.1) {
            places.push((*id, front.len() as u64));
            front.extend(bytes);
        }
        places.push((CLUSTERS, front.len() as u64));
        let last = front.len() as u64 + clusters * CLUSTER;
        for (id, _, bytes) in elements.iter().filter(|e| e.1) {
            places.push((*id, last + end.len() as u64));
            end.extend(bytes);
        }
        let mut head = element(0x1a45_dfa3, &element(0x4282, b"matroska"));
        head.extend(header(0x1853_8067, last + end.len() as u64));
        let base = head.len() as u64;
        let cues_at = base + places.iter().find(|p| p.0 == CUES).unwrap().1;
        let film = Self {
            cues: cues_at..cues_at + 12 + cues.len() as u64,
            clusters,
            front: [head, front].concat(),
            end,
        };
        (film, places)
    }

    pub fn size(&self) -> u64 {
        (self.front.len() + self.end.len()) as u64 + self.clusters * CLUSTER
    }

    /// Copies one part and returns how much of it.
    pub fn read(&self, at: u64, buf: &mut [u8]) -> usize {
        let first = self.front.len() as u64;
        let last = first + self.clusters * CLUSTER;
        let copy = |from: &[u8], buf: &mut [u8]| {
            let n = from.len().min(buf.len());
            buf[..n].copy_from_slice(&from[..n]);
            n
        };
        if at < first {
            copy(&self.front[at as usize..], buf)
        } else if at >= last {
            copy(
                self.end.get((at - last) as usize..).unwrap_or_default(),
                buf,
            )
        } else {
            let (i, from) = ((at - first) / CLUSTER, (at - first) % CLUSTER);
            let start = cluster(i);
            let n = buf.len().min((CLUSTER - from) as usize);
            buf[..n].fill(i as u8);
            copy(
                start.get(from as usize..).unwrap_or_default(),
                &mut buf[..n],
            );
            n
        }
    }

    pub fn cluster_at(&self, i: u64) -> u64 {
        self.front.len() as u64 + i * CLUSTER
    }
}

const CELL: u64 = 16 * KIB;

/// Everything that is asked for arrives one round trip later at the earliest, and in the order in
/// which it was asked for.
#[derive(Default)]
pub struct Line {
    /// In round trips.
    pub now: f64,
    /// When the last byte that was asked for arrives.
    busy: f64,
    cells: std::collections::BTreeMap<u64, f64>,
    pub hints: Vec<TransportHint>,
    pub reads: Vec<Range<u64>>,
    /// The read with this number fails, once.
    pub fail: Option<(usize, IoError)>,
}

#[derive(Clone)]
pub struct Distant {
    pub film: Arc<Film>,
    pub line: Arc<Mutex<Line>>,
    /// Bytes per round trip.
    speed: u64,
    /// Whether it says what has arrived.
    pub tells: bool,
}

impl Distant {
    /// `opening`: how much of the start and of the end is there already.
    pub fn new(film: Arc<Film>, speed: u64, opening: (u64, u64)) -> Self {
        let size = film.size();
        let s = Self {
            film,
            line: Default::default(),
            speed,
            tells: true,
        };
        s.ask(0..opening.0);
        s.ask(size - opening.1.min(size)..size);
        s.line
            .lock()
            .unwrap()
            .cells
            .values_mut()
            .for_each(|t| *t = 0.);
        s.line.lock().unwrap().busy = 0.;
        s
    }

    fn ask(&self, range: Range<u64>) {
        let mut line = self.line.lock().unwrap();
        let end = range.end.min(self.film.size());
        if range.start >= end {
            return;
        }
        for k in range.start / CELL..end.div_ceil(CELL) {
            if !line.cells.contains_key(&k) {
                line.busy = line.busy.max(line.now + 1.) + CELL as f64 / self.speed as f64;
                let t = line.busy;
                line.cells.insert(k, t);
            }
        }
    }

    /// How many bytes of a part of the film were asked for.
    pub fn asked(&self, part: Range<u64>) -> u64 {
        let line = self.line.lock().unwrap();
        line.cells.range(part.start / CELL..part.end / CELL).count() as u64 * CELL
    }

    pub fn now(&self) -> f64 {
        self.line.lock().unwrap().now
    }
}

impl ByteSource for Distant {
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if at >= self.film.size() {
            return Ok(0);
        }
        let mut line = self.line.lock().unwrap();
        let here = line.reads.len();
        if let Some((_, error)) = line.fail.take_if(|f| f.0 == here) {
            return Err(error);
        }
        drop(line);
        // At a new place a reader asks for about one round trip's worth, and goes on from there.
        // What has been announced comes without that.
        let mut line = self.line.lock().unwrap();
        let goes_on = line.reads.last().is_some_and(|r| r.end == at);
        let new = !line.cells.contains_key(&(at / CELL));
        drop(line);
        if goes_on || new {
            self.ask(at..at + (buf.len() as u64).max(self.speed));
        }
        line = self.line.lock().unwrap();
        let here = line.cells[&(at / CELL)];
        line.now = line.now.max(here);
        let mut end = at / CELL + 1;
        while line.cells.get(&end).is_some_and(|&t| t <= line.now) {
            end += 1;
        }
        let n = (buf.len() as u64).min(end * CELL - at) as usize;
        let n = self.film.read(at, &mut buf[..n]);
        line.reads.push(at..at + n as u64);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.film.size())
    }
    fn seekable(&self) -> bool {
        true
    }
    fn resident(&self, at: u64, len: u64) -> bool {
        let line = self.line.lock().unwrap();
        let here = |k| line.cells.get(&k).is_some_and(|&t| t <= line.now);
        !self.tells || (at / CELL..(at + len).div_ceil(CELL)).all(here)
    }
    fn hint(&mut self, hint: TransportHint) {
        match hint {
            TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Now,
            }
            | TransportHint::Landing { offset, len }
            | TransportHint::SeekTarget { offset, len } => {
                assert!(offset + len <= self.film.size(), "{hint:?}");
                self.ask(offset..offset + len);
            }
            // What comes before the film that is being read does not come with it.
            TransportHint::WillRead { offset, len, .. } => {
                let line = self.line.lock().unwrap();
                let film = line.hints.iter().rev().find_map(|h| match h {
                    TransportHint::SeekTarget { offset, .. } => Some(*offset),
                    _ => None,
                });
                drop(line);
                if film.is_some_and(|film| offset + len <= film) {
                    self.ask(offset..offset + len);
                }
            }
            _ => (),
        }
        self.line.lock().unwrap().hints.push(hint);
    }
}
