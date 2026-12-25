// SPDX-License-Identifier: MPL-2.0
//! Append-only run storage. Positions are byte offsets, stable across reallocations.
use super::{
    AllocError, Error,
    stbl::{CttsEntry, StscEntry, SttsEntry},
};

const BLOCK: usize = 128;

#[derive(Clone, Copy, Debug, Default)]
pub struct Position {
    pub pos: usize,
    pub samples: u64,
    pub time: u64,
    pub previous: u32,
}

pub trait Entry: Copy + Default {
    fn encode(self, previous: u32) -> (u32, u64);
    fn decode(a: u32, b: u64, previous: u32) -> Self;
    fn start(self, _last: Self, _p: &mut Position) {}
    fn finish(self, p: &mut Position);
}
impl Entry for SttsEntry {
    fn encode(self, _: u32) -> (u32, u64) {
        (self.count, self.delta.into())
    }
    fn decode(count: u32, b: u64, _: u32) -> Self {
        Self {
            count,
            delta: b as u32,
        }
    }
    fn finish(self, p: &mut Position) {
        p.samples += u64::from(self.count);
        p.time = p
            .time
            .saturating_add(u64::from(self.count) * u64::from(self.delta));
    }
}
impl Entry for CttsEntry {
    fn encode(self, _: u32) -> (u32, u64) {
        (
            self.count,
            ((self.offset << 1) ^ (self.offset >> 63)) as u64,
        )
    }
    fn decode(count: u32, b: u64, _: u32) -> Self {
        Self {
            count,
            offset: ((b >> 1) as i64) ^ -((b & 1) as i64),
        }
    }
    fn finish(self, p: &mut Position) {
        p.samples += u64::from(self.count);
    }
}
impl Entry for StscEntry {
    fn encode(self, previous: u32) -> (u32, u64) {
        (self.first_chunk - previous, self.samples_per_chunk.into())
    }
    fn decode(a: u32, b: u64, previous: u32) -> Self {
        Self {
            first_chunk: previous + a,
            samples_per_chunk: b as u32,
        }
    }
    fn start(self, last: Self, p: &mut Position) {
        p.samples +=
            u64::from(self.first_chunk - last.first_chunk) * u64::from(last.samples_per_chunk);
    }
    fn finish(self, p: &mut Position) {
        p.previous = self.first_chunk;
    }
}

#[derive(Clone, Debug, Default)]
pub struct Packed<E> {
    bytes: Vec<u8>,
    blocks: Vec<Position>,
    len: usize,
    end: Position,
    last: E,
}

// The public low-level box API exposes Vec fields. Both representations use
// the same search and playback logic, with a vector starting at entry zero.
pub trait List<E: Entry> {
    fn load(
        entries: impl Iterator<Item = E> + Clone,
        remaining: &mut u64,
        limit: u64,
    ) -> Result<Self, Error>
    where
        Self: Sized;

    fn before_time(&self, _target: i64, _edit: i64, _count: u32) -> Position {
        Position::default()
    }
    fn start(&self, _sample: u32) -> Position {
        Position::default()
    }
    fn next(&self, pos: &mut usize, previous: u32) -> Option<E>;
    fn empty(&self) -> bool {
        self.next(&mut 0, 0).is_none()
    }
    fn entries(&self) -> impl Iterator<Item = E> + Clone {
        let mut p = Position::default();
        std::iter::from_fn(move || {
            let e = self.next(&mut p.pos, p.previous)?;
            e.finish(&mut p);
            Some(e)
        })
    }
}
impl<E: Entry> List<E> for Vec<E> {
    fn load(entries: impl Iterator<Item = E> + Clone, _: &mut u64, _: u64) -> Result<Self, Error> {
        let mut v = Vec::new();
        let n = entries.size_hint().1.unwrap_or(0);
        v.try_reserve_exact(n)
            .map_err(|_| AllocError::OutOfMemory {
                requested: n * size_of::<E>(),
            })?;
        v.extend(entries);
        Ok(v)
    }

    fn next(&self, pos: &mut usize, _: u32) -> Option<E> {
        let e = *self.get(*pos)?;
        *pos += 1;
        Some(e)
    }
}
impl<E: Entry> List<E> for Packed<E> {
    fn load(
        entries: impl Iterator<Item = E> + Clone,
        remaining: &mut u64,
        limit: u64,
    ) -> Result<Self, Error> {
        let mut v = Self::default();
        v.append(entries, remaining, limit)?;
        Ok(v)
    }

    fn before_time(&self, target: i64, edit: i64, count: u32) -> Position {
        self.checkpoint(|p| {
            p.samples < u64::from(count) && (p.time as i64).saturating_add(edit) < target
        })
    }
    fn start(&self, sample: u32) -> Position {
        self.checkpoint(|p| p.samples <= u64::from(sample))
    }
    #[inline]
    fn next(&self, pos: &mut usize, previous: u32) -> Option<E> {
        if *pos >= self.bytes.len() {
            return None;
        }
        let a = read(&self.bytes, pos);
        Some(E::decode(a as u32, read(&self.bytes, pos), previous))
    }
    fn empty(&self) -> bool {
        self.len == 0
    }
}
#[inline]
fn read(bytes: &[u8], pos: &mut usize) -> u64 {
    let mut value = 0;
    let mut shift = 0;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return value;
        }
        shift += 7;
    }
}
fn write(bytes: &mut Vec<u8>, mut v: u64) {
    while v >= 128 {
        bytes.push(v as u8 | 128);
        v >>= 7;
    }
    bytes.push(v as u8);
}
fn width(v: u64) -> usize {
    (64 - v.leading_zeros() as usize).max(1).div_ceil(7)
}

fn growth<T>(v: &Vec<T>, needed: usize) -> usize {
    needed.saturating_sub(v.capacity()) * size_of::<T>()
}
fn reserve<T>(v: &mut Vec<T>, needed: usize, remaining: &mut u64) -> Result<(), Error> {
    let cost = growth(v, needed);
    if cost > 0 {
        v.try_reserve_exact(needed - v.len())
            .map_err(|_| AllocError::OutOfMemory { requested: cost })?;
        *remaining -= cost as u64;
    }
    Ok(())
}

impl<E: Entry> Packed<E> {
    pub fn checkpoint(&self, predicate: impl Fn(&Position) -> bool) -> Position {
        let n = self.blocks.partition_point(predicate);
        if n == 0 {
            Position::default()
        } else {
            self.blocks[n - 1]
        }
    }
    pub fn last(&self) -> E {
        self.last
    }
    pub fn samples(&self) -> u64 {
        self.end.samples
    }

    // Size a complete input batch first. Even if the second allocation fails,
    // spare capacity stays charged and retrying sees the original prefix.
    pub fn append(
        &mut self,
        entries: impl Iterator<Item = E> + Clone,
        remaining: &mut u64,
        limit: u64,
    ) -> Result<(), Error> {
        let mut bytes = self.bytes.len();
        let mut len = self.len;
        let mut previous = self.end.previous;
        for e in entries.clone() {
            let (a, b) = e.encode(previous);
            bytes += width(a.into()) + width(b);
            let mut p = Position {
                previous,
                ..Default::default()
            };
            e.finish(&mut p);
            previous = p.previous;
            len += 1;
        }
        let blocks = len.saturating_sub(1) / BLOCK;
        let cost = growth(&self.bytes, bytes) + growth(&self.blocks, blocks);
        if cost as u64 > *remaining {
            return Err(Error::LimitExceeded {
                what: "movie index",
                limit,
                actual: (limit - *remaining).saturating_add(cost as u64),
            });
        }
        let mut spare = (*remaining - cost as u64) as usize;
        let mut target = bytes;
        if bytes > self.bytes.capacity() {
            target = target.max(
                (self.bytes.capacity() + self.bytes.capacity() / 8)
                    .min(bytes.saturating_add(spare)),
            );
            spare -= target - bytes;
        }
        reserve(&mut self.bytes, target, remaining)?;
        let extra = if blocks > self.blocks.capacity() {
            (self.blocks.capacity() + self.blocks.capacity() / 8).saturating_sub(blocks)
        } else {
            0
        };
        reserve(
            &mut self.blocks,
            blocks + extra.min(spare / size_of::<Position>()),
            remaining,
        )?;
        for e in entries {
            e.start(self.last, &mut self.end);
            if self.len != 0 && self.len.is_multiple_of(BLOCK) {
                self.blocks.push(self.end);
            }
            let (a, b) = e.encode(self.end.previous);
            write(&mut self.bytes, a.into());
            write(&mut self.bytes, b);
            self.end.pos = self.bytes.len();
            e.finish(&mut self.end);
            self.last = e;
            self.len += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_batch_keeps_prefix_and_budget() {
        let mut packed = Packed::default();
        let mut remaining = 2 * BLOCK as u64;
        let entry = CttsEntry {
            count: 1,
            offset: 0,
        };
        packed
            .append(std::iter::repeat_n(entry, BLOCK), &mut remaining, 256)
            .unwrap();
        assert_eq!(remaining, 0);
        assert!(matches!(
            packed.append([entry].into_iter(), &mut remaining, 256),
            Err(Error::LimitExceeded { .. })
        ));
        assert_eq!(remaining, 0);
        assert_eq!(packed.samples(), BLOCK as u64);
        remaining = 100;
        packed
            .append([entry].into_iter(), &mut remaining, 356)
            .unwrap();
        assert_eq!(packed.samples(), BLOCK as u64 + 1);
        assert_eq!(
            356 - remaining,
            (packed.bytes.capacity() + packed.blocks.capacity() * size_of::<Position>()) as u64
        );
    }

    #[test]
    fn round_trip_and_checkpoints() {
        let mut seed = 17u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        let mut offsets = vec![];
        let mut times = vec![];
        let mut chunks = vec![];
        let mut first = 0;
        for _ in 0..513 {
            let count = random() % 5;
            offsets.push(CttsEntry {
                count,
                offset: i64::from(random() as i32),
            });
            times.push(SttsEntry {
                count,
                delta: random(),
            });
            first += 1 + random() % 4;
            chunks.push(StscEntry {
                first_chunk: first,
                samples_per_chunk: random() % 5,
            });
        }
        check(&offsets);
        check(&times);
        check(&chunks);
        check(&[
            CttsEntry {
                count: 0,
                offset: i64::MIN,
            },
            CttsEntry {
                count: u32::MAX,
                offset: i64::MAX,
            },
        ]);
        check(&[SttsEntry {
            count: u32::MAX,
            delta: u32::MAX,
        }]);
        check(&[StscEntry {
            first_chunk: u32::MAX,
            samples_per_chunk: u32::MAX,
        }]);
    }
    fn check<E: Entry + std::fmt::Debug + PartialEq>(v: &[E]) {
        let mut packed = Packed::default();
        let mut left = 100000;
        let split = v.len().min(BLOCK);
        packed
            .append(v[..split].iter().copied(), &mut left, 100000)
            .unwrap();
        let mut cursor = Position::default();
        for &e in &v[..split] {
            assert_eq!(packed.next(&mut cursor.pos, cursor.previous), Some(e));
            e.finish(&mut cursor);
        }
        assert_eq!(packed.next(&mut cursor.pos, cursor.previous), None);
        packed
            .append(v[split..].iter().copied(), &mut left, 100000)
            .unwrap();
        assert_eq!(
            packed.next(&mut cursor.pos, cursor.previous),
            v.get(split).copied()
        );
        assert_eq!(packed.entries().collect::<Vec<_>>(), v);
        assert_eq!(packed.last(), *v.last().unwrap());
        assert!(!packed.empty());
        let mut p = Position::default();
        let mut last = E::default();
        let mut reference = vec![];
        for (i, &e) in v.iter().enumerate() {
            e.start(last, &mut p);
            if i.is_multiple_of(BLOCK) {
                reference.push((p.samples, i, p.time));
            }
            e.finish(&mut p);
            last = e;
        }
        assert_eq!(p.samples, packed.samples());
        for sample in 0..p.samples.min(5000) as u32 {
            let &(samples, i, time) = reference
                .iter()
                .rev()
                .find(|r| r.0 <= sample.into())
                .unwrap();
            let mut block = packed.start(sample);
            assert_eq!((block.samples, block.time), (samples, time));
            assert_eq!(packed.next(&mut block.pos, block.previous), Some(v[i]));
        }
    }
}

#[cfg(test)]
mod index_tests {
    use super::super::stbl::{ChunkOffsets, Composition, Index, IndexCursor, SampleSizes};
    use super::*;

    #[test]
    fn seeks_and_streaming_match_expanded_samples() {
        let mut seed = 57u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 16
        };
        let mut table = Index::default();
        let mut times = Vec::new();
        let mut offsets = Vec::new();
        let mut chunks = Vec::new();
        let mut positions = Vec::new();
        for i in 0..600 {
            let n = 1 + random() % 4;
            chunks.push(StscEntry {
                first_chunk: i + 1,
                samples_per_chunk: n,
            });
            positions.extend((0..n).map(|j| i * 16 + j));
        }
        let mut samples = Vec::new();
        let mut dts = 0;
        while samples.len() < positions.len() {
            let count = random() % 5;
            let delta = random() % 100;
            times.push(SttsEntry { count, delta });
            for _ in 0..count {
                samples.push((dts, delta));
                dts += u64::from(delta);
            }
        }
        let mut ctos = Vec::new();
        while ctos.len() < positions.len() {
            let count = random() % 5;
            let offset = i64::from(random()) - 32768;
            offsets.push(CttsEntry { count, offset });
            ctos.extend(std::iter::repeat_n(offset, count as usize));
        }
        let mut left = 100000;
        table.sample_count = positions.len() as u32;
        table.total_duration = dts;
        table.sizes = SampleSizes::Constant {
            size: 1,
            count: table.sample_count,
        };
        table.chunks = ChunkOffsets::Co32((0..600).map(|i| i * 16).collect());
        table
            .stts
            .append(times.into_iter(), &mut left, 100000)
            .unwrap();
        table
            .stsc
            .append(chunks[..128].iter().copied(), &mut left, 100000)
            .unwrap();
        let mut cursor = IndexCursor::new(&table);
        let boundary = positions.partition_point(|&p| p < 128 * 16) as u32;
        cursor.seek_to_sample(&table, boundary - 1);
        table
            .stsc
            .append(chunks[128..].iter().copied(), &mut left, 100000)
            .unwrap();
        cursor.advance(&table);
        assert_eq!(cursor.peek(&table, 0).unwrap().pos, 128 * 16);
        for (i, &(time, _)) in samples.iter().take(positions.len()).enumerate() {
            let first = samples.partition_point(|s| s.0 < time);
            assert_eq!(
                table.find_first_at_or_after(time as i64, 0),
                first as u32,
                "{i}"
            );
        }
        table.ctts = Some(Composition {
            version: 1,
            entries: Packed::load(offsets.into_iter(), &mut left, 100000).unwrap(),
        });
        let mut stream = IndexCursor::new(&table);
        for (i, &pos) in positions.iter().enumerate() {
            let idx = i as u32;
            assert_eq!(table.dts_and_duration_at(idx), Some(samples[i]));
            assert_eq!(table.cto_at(idx), ctos[i]);
            cursor.seek_to_sample(&table, idx);
            let sample = cursor.peek(&table, 0).unwrap();
            assert_eq!(sample.pos, u64::from(pos));
            assert_eq!(sample.pts, samples[i].0 as i64 + ctos[i]);
            assert_eq!(stream.peek(&table, 0), Some(sample));
            stream.advance(&table);
        }
    }
}
