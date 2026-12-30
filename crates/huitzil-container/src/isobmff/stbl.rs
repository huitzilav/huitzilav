// SPDX-License-Identifier: MPL-2.0
//! Compact ISOBMFF sample table (`stbl`) storage, parsing, cursor walking, and seeking.
//!
//! Tables are kept compact (variable-length runs for `stts`, `ctts`,
//! `stsc`; 32-bit or 64-bit chunk offsets for `stco`/`co64`; constant or packed 4/8/16/32-bit
//! sizes for `stsz`/`stz2`; sorted 1-based sync indices for `stss`). They are never expanded
//! into one struct per sample.

use huitzil_core::Diagnostic;

use super::boxes::Cursor;
use super::packed_runs::{List, Packed};

// Keep low-level parser types concrete so struct literals infer their original fields.
#[doc(hidden)]
pub trait Layout: Default + Clone + std::fmt::Debug {
    type Times: List<SttsEntry> + Default + Clone + std::fmt::Debug;
    type Composition: List<CttsEntry> + Default + Clone + std::fmt::Debug;
    type Chunks: List<StscEntry> + Default + Clone + std::fmt::Debug;
}
#[derive(Clone, Debug, Default)]
#[doc(hidden)]
pub struct Plain;
impl Layout for Plain {
    type Times = Vec<SttsEntry>;
    type Composition = Vec<CttsEntry>;
    type Chunks = Vec<StscEntry>;
}
#[derive(Clone, Debug, Default)]
pub(super) struct Compact;
impl Layout for Compact {
    type Times = Packed<SttsEntry>;
    type Composition = Packed<CttsEntry>;
    type Chunks = Packed<StscEntry>;
}
pub type SampleTable = Table<Plain>;
pub type CttsTable = Composition<Vec<CttsEntry>>;
pub type StblCursor = CursorState<Plain>;
pub(super) type IndexCursor = CursorState<Compact>;
pub(super) type Index = Table<Compact>;

/// Single run-length entry in `stts` (Time-to-Sample).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SttsEntry {
    pub count: u32,
    pub delta: u32,
}

/// Single run-length entry in `ctts` (Composition Offset).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CttsEntry {
    pub count: u32,
    pub offset: i64,
}

/// Parsed `ctts` table.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct Composition<C> {
    pub version: u8,
    pub entries: C,
}

/// Single run-length entry in `stsc` (Sample-to-Chunk).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StscEntry {
    /// 1-based index of the first chunk using this run.
    pub first_chunk: u32,
    pub samples_per_chunk: u32,
}

/// Compact sample size table (`stsz` or `stz2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleSizes {
    /// Constant size for all `count` samples (`stsz` with `sample_size > 0`).
    Constant { size: u32, count: u32 },
    /// Per-sample 32-bit sizes (`stsz` with `sample_size == 0`).
    Var32(Vec<u32>),
    /// Compact 4-bit sizes (`stz2`, `field_size == 4`), packed two per byte (high nibble first).
    Compact4 { count: u32, data: Vec<u8> },
    /// Compact 8-bit sizes (`stz2`, `field_size == 8`).
    Compact8(Vec<u8>),
    /// Compact 16-bit sizes (`stz2`, `field_size == 16`).
    Compact16(Vec<u16>),
}

impl Default for SampleSizes {
    fn default() -> Self {
        Self::Constant { size: 0, count: 0 }
    }
}

impl SampleSizes {
    /// Total number of samples declared by this table.
    #[must_use]
    pub fn len(&self) -> u32 {
        match self {
            Self::Constant { count, .. } | Self::Compact4 { count, .. } => *count,
            Self::Var32(v) => v.len() as u32,
            Self::Compact8(v) => v.len() as u32,
            Self::Compact16(v) => v.len() as u32,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the byte size of the 0-based `index`-th sample.
    #[must_use]
    pub fn get(&self, index: u32) -> Option<u32> {
        let idx = index as usize;
        match self {
            Self::Constant { size, count } => (index < *count).then_some(*size),
            Self::Var32(v) => v.get(idx).copied(),
            Self::Compact4 { count, data } => {
                if index >= *count {
                    return None;
                }
                let byte = *data.get(idx / 2)?;
                let nibble = if idx.is_multiple_of(2) {
                    (byte >> 4) & 0x0F
                } else {
                    byte & 0x0F
                };
                Some(u32::from(nibble))
            }
            Self::Compact8(v) => v.get(idx).copied().map(u32::from),
            Self::Compact16(v) => v.get(idx).copied().map(u32::from),
        }
    }
}

/// Compact chunk offset table (`stco` or `co64`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkOffsets {
    Co32(Vec<u32>),
    Co64(Vec<u64>),
}

impl Default for ChunkOffsets {
    fn default() -> Self {
        Self::Co32(Vec::new())
    }
}

impl ChunkOffsets {
    #[must_use]
    pub fn len(&self) -> u32 {
        match self {
            Self::Co32(v) => v.len() as u32,
            Self::Co64(v) => v.len() as u32,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the file offset of the 0-based `chunk_idx`-th chunk.
    #[must_use]
    pub fn get(&self, chunk_idx: u32) -> Option<u64> {
        let idx = chunk_idx as usize;
        match self {
            Self::Co32(v) => v.get(idx).copied().map(u64::from),
            Self::Co64(v) => v.get(idx).copied(),
        }
    }
}

/// Complete compact sample table for one track.
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct Table<L: Layout> {
    pub stts: L::Times,
    pub ctts: Option<Composition<L::Composition>>,
    pub stsc: L::Chunks,
    pub sizes: SampleSizes,
    pub chunks: ChunkOffsets,
    /// `None` if `stss` box is absent (every sample is a sync sample).
    /// `Some(v)` holds 1-based sample numbers in ascending order.
    pub stss: Option<Vec<u32>>,
    /// Effective sample count (after reconciling `stsz` and `stts`, rule `MP4-D19`).
    pub sample_count: u32,
    /// Total duration of all `stbl` samples in track timescale (for hybrid `stbl` + `moof` files).
    pub total_duration: u64,
    /// Minimum negative composition offset shift for `ctts` v1 (analogous to `MP4-D13`).
    pub cto_shift: i64,
    /// How many bytes of neighbouring samples may form one packet (`MP4-D53`).
    /// Zero keeps each sample apart.
    pub joined_bytes: u32,
}

impl<L: Layout> Table<L> {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sample_count == 0
    }

    /// Returns `true` if the 0-based `sample_idx` is a sync sample (keyframe).
    #[must_use]
    pub fn is_sync(&self, sample_idx: u32) -> bool {
        match &self.stss {
            None => true,
            Some(syncs) => {
                let one_based = sample_idx.saturating_add(1);
                syncs.binary_search(&one_based).is_ok()
            }
        }
    }

    /// Computes `(dts_raw, duration)` for 0-based `sample_idx` by skipping `stts` runs.
    #[must_use]
    pub fn dts_and_duration_at(&self, sample_idx: u32) -> Option<(u64, u32)> {
        self.timing_at(sample_idx)
            .map(|(e, _, _, dts)| (dts, e.delta))
    }

    fn timing_at(&self, sample: u32) -> Option<(SttsEntry, usize, u32, u64)> {
        let mut p = self.stts.start(sample);
        let mut rem = sample - p.samples as u32;
        while let Some(e) = self.stts.next(&mut p.pos, 0) {
            let take = rem.min(e.count);
            p.time = p.time.saturating_add(u64::from(take) * u64::from(e.delta));
            if rem < e.count {
                return Some((e, p.pos, rem, p.time));
            }
            rem -= take;
        }
        None
    }

    /// Computes the composition time offset for 0-based `sample_idx` by skipping `ctts` runs.
    #[must_use]
    pub fn cto_at(&self, sample_idx: u32) -> i64 {
        self.composition_at(sample_idx).0.offset
    }

    fn composition_at(&self, sample: u32) -> (CttsEntry, usize, u32) {
        let Some(c) = &self.ctts else {
            return Default::default();
        };
        let mut p = c.entries.start(sample);
        let mut rem = sample - p.samples as u32;
        while let Some(e) = c.entries.next(&mut p.pos, 0) {
            if rem < e.count {
                return (e, p.pos, rem);
            }
            rem -= e.count;
        }
        (CttsEntry::default(), p.pos, 0)
    }

    /// Computes presentation timestamp (in track timescale, after `edit_offset`) for `sample_idx`.
    #[must_use]
    pub fn pts_at(&self, sample_idx: u32, edit_offset: i64) -> Option<i64> {
        let (dts_raw, _) = self.dts_and_duration_at(sample_idx)?;
        let dts = (dts_raw as i64).saturating_add(edit_offset);
        let cto = self.cto_at(sample_idx);
        Some(dts.saturating_add(cto).saturating_add(self.cto_shift))
    }

    /// Finds the last sync sample with `pts <= target_pts` (in track timescale).
    /// If none has `pts <= target_pts`, returns the first sync sample (or `None` if empty).
    #[must_use]
    pub fn find_sync_at_or_before(&self, target_pts: i64, edit_offset: i64) -> Option<(u32, i64)> {
        if self.sample_count == 0 {
            return None;
        }
        if let Some(syncs) = &self.stss {
            if syncs.is_empty() {
                return None;
            }
            // Binary search over valid sync sample indices.
            let mut best: Option<(u32, i64)> = None;
            let mut first_valid: Option<(u32, i64)> = None;
            let mut lo = 0usize;
            let mut hi = syncs.len();
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let s_idx = syncs[mid].saturating_sub(1);
                if s_idx >= self.sample_count {
                    hi = mid;
                    continue;
                }
                let Some(pts) = self.pts_at(s_idx, edit_offset) else {
                    hi = mid;
                    continue;
                };
                if pts <= target_pts {
                    best = Some((s_idx, pts));
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if best.is_some() {
                return best;
            }
            // No sync sample <= target_pts: return first valid sync sample.
            for &one_based in syncs {
                let s_idx = one_based.saturating_sub(1);
                if s_idx < self.sample_count
                    && let Some(pts) = self.pts_at(s_idx, edit_offset)
                {
                    first_valid = Some((s_idx, pts));
                    break;
                }
            }
            return first_valid;
        }

        // No stss: every sample is a sync sample. Run-skip to find the last sample with
        // pts <= target_pts.
        let mut best: Option<(u32, i64)> = None;
        for run in self.pts_runs(edit_offset, target_pts) {
            if run.first_pts > target_pts {
                if self.ctts.is_none() && self.total_duration <= i64::MAX as u64 {
                    break;
                }
                continue;
            }
            let last = u64::from(run.len - 1);
            let steps = target_pts
                .abs_diff(run.first_pts)
                .checked_div(u64::from(run.delta))
                .map_or(last, |steps| steps.min(last));
            best = Some((
                run.first_idx + steps as u32,
                run.first_pts
                    .saturating_add_unsigned(steps * u64::from(run.delta)),
            ));
        }
        best.or_else(|| self.pts_at(0, edit_offset).map(|pts| (0, pts)))
    }

    /// Finds the first sample with `pts >= target_pts` (in track timescale).
    /// Returns `self.sample_count` if all samples are before `target_pts`.
    #[must_use]
    pub fn find_first_at_or_after(&self, target_pts: i64, edit_offset: i64) -> u32 {
        for run in self.pts_runs(edit_offset, target_pts) {
            if run.first_pts >= target_pts {
                return run.first_idx;
            }
            let diff = target_pts.abs_diff(run.first_pts);
            if run.delta > 0 {
                let steps = diff.div_ceil(u64::from(run.delta));
                if steps < u64::from(run.len) {
                    return run.first_idx + steps as u32;
                }
            }
        }
        self.sample_count
    }

    /// Splits the samples into runs with a constant delta and composition offset, so a lookup
    /// costs one step per table entry however many samples an entry declares.
    fn pts_runs(&self, edit_offset: i64, target: i64) -> impl Iterator<Item = PtsRun> {
        let mut offsets = self
            .ctts
            .iter()
            .flat_map(|c| c.entries.entries())
            .filter(|e| e.count > 0);
        let mut offset = CttsEntry::default();
        // Only decode times are ordered. Keep the preceding block for an
        // exact timestamp match and for the last sample before the target.
        let mut p =
            if self.ctts.is_none() && self.total_duration <= i64::MAX as u64 && self.cto_shift == 0
            {
                self.stts
                    .before_time(target, edit_offset, self.sample_count)
            } else {
                Default::default()
            };
        let mut first_idx = p.samples as u32;
        let mut dts_raw = p.time;
        let mut stts = SttsEntry::default();
        std::iter::from_fn(move || {
            while stts.count == 0 {
                stts = self.stts.next(&mut p.pos, 0)?;
            }
            if offset.count == 0 {
                offset = offsets.next().unwrap_or(CttsEntry {
                    count: u32::MAX,
                    offset: 0,
                });
            }

            let (cto, ctts_left) = (offset.offset, offset.count);
            let len = stts.count.min(ctts_left).min(self.sample_count - first_idx);
            if len == 0 {
                return None;
            }
            let run = PtsRun {
                first_idx,
                len,
                first_pts: (dts_raw as i64)
                    .saturating_add(edit_offset)
                    .saturating_add(cto)
                    .saturating_add(self.cto_shift),
                delta: stts.delta,
            };
            first_idx += len;
            stts.count -= len;
            offset.count -= len;
            dts_raw = dts_raw.saturating_add(u64::from(len) * u64::from(stts.delta));
            Some(run)
        })
    }
}

/// Consecutive samples whose timestamps rise by the same `delta`.
struct PtsRun {
    first_idx: u32,
    len: u32,
    first_pts: i64,
    delta: u32,
}

/// Information about the next sample yielded by [`StblCursor`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StblSample {
    pub sample_idx: u32,
    pub pos: u64,
    pub size: u32,
    pub dts: i64,
    pub pts: i64,
    pub duration: i64,
    pub keyframe: bool,
}

/// Per-track streaming cursor over a [`SampleTable`].
#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct CursorState<L: Layout> {
    layout: std::marker::PhantomData<L>,
    pages: Option<Box<super::paged_index::Pages>>,
    check_sample: u32,
    check_chunk: u32,
    sample_idx: u32,
    timing: SttsEntry,
    stts_pos: usize,
    stts_in_run: u32,
    dts_raw: u64,
    cto: CttsEntry,
    ctts_pos: usize,
    ctts_in_run: u32,
    chunk: StscEntry,
    following: Option<StscEntry>,
    stsc_pos: usize,
    chunk_idx: u32,
    sample_in_chunk: u32,
    offset_in_chunk: u64,
    stss_idx: usize,
    exhausted: bool,
}

impl<L: Layout> CursorState<L> {
    #[must_use]
    pub fn new(table: &Table<L>) -> Self {
        let exhausted = table.sample_count == 0
            || table.stsc.empty()
            || table.chunks.is_empty()
            || table.stts.empty();
        let mut c = Self {
            layout: std::marker::PhantomData,
            pages: None,
            check_sample: u32::MAX,
            check_chunk: u32::MAX,
            sample_idx: 0,
            timing: Default::default(),
            stts_pos: 0,
            stts_in_run: 0,
            dts_raw: 0,
            cto: Default::default(),
            ctts_pos: 0,
            ctts_in_run: 0,
            chunk: Default::default(),
            following: None,
            stsc_pos: 0,
            chunk_idx: 0,
            sample_in_chunk: 0,
            offset_in_chunk: 0,
            stss_idx: 0,
            exhausted,
        };
        if !c.exhausted {
            c.timing = table.stts.next(&mut c.stts_pos, 0).unwrap();
            c.chunk = table.stsc.next(&mut c.stsc_pos, 0).unwrap();
            c.chunk_idx = c.chunk.first_chunk.saturating_sub(1);
            if let Some(ctts) = &table.ctts {
                c.cto = ctts.entries.next(&mut c.ctts_pos, 0).unwrap_or_default();
            }
        }
        c
    }

    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    /// Marks this cursor as exhausted (e.g. after a chunk offset past EOF, rule `MP4-D20`).
    pub fn mark_exhausted(&mut self) {
        self.exhausted = true;
    }

    pub(super) fn reserve_playback(&mut self, spare: &mut u64) {
        if let Some(pages) = &mut self.pages {
            for page in [&mut pages.chunks, &mut pages.sizes].into_iter().flatten() {
                page.reserve_playback(spare);
            }
        }
    }

    pub(super) fn schedule_check(&mut self, runs: &super::runs::Runs) {
        if let Some(pages) = &self.pages {
            self.check_sample = pages
                .sizes
                .as_ref()
                .map_or(u32::MAX, |p| p.next_check())
                .min(runs.next_check());
            self.check_chunk = pages.chunks.as_ref().map_or(u32::MAX, |p| p.next_check());
        }
    }

    pub(super) fn needs_check(&self) -> bool {
        !self.exhausted
            && (self.sample_idx >= self.check_sample || self.chunk_idx >= self.check_chunk)
    }

    pub(super) fn next_index(&self) -> u32 {
        self.sample_idx.saturating_add(1)
    }

    /// How many samples form the next packet (`MP4-D53`): neighbours in one
    /// chunk with the same size and duration and no offsets. The part of the
    /// chunk map that is loaded ends between two chunks, so this never goes past it.
    #[inline]
    fn joined(&self, table: &Table<L>) -> u32 {
        if table.joined_bytes == 0 {
            return 1;
        }
        self.neighbours(table)
    }

    #[inline(never)]
    fn neighbours(&self, table: &Table<L>) -> u32 {
        let SampleSizes::Constant { size, .. } = table.sizes else {
            return 1;
        };
        if table.ctts.is_some() || table.stss.is_some() || !self.constant_size(table) {
            return 1;
        }
        (table.joined_bytes / size.max(1))
            .min(
                self.chunk
                    .samples_per_chunk
                    .saturating_sub(self.sample_in_chunk),
            )
            .min(self.timing.count.saturating_sub(self.stts_in_run))
            .min(table.sample_count.saturating_sub(self.sample_idx))
            .max(1)
    }
    pub(super) fn attach(&mut self, pages: Option<super::paged_index::Pages>) {
        self.pages = pages.map(Box::new);
        if let Some(page) = self.pages.as_ref().and_then(|p| p.chunks.as_ref())
            && self.chunk_idx >= page.count
        {
            self.exhausted = true;
        }
    }
    fn chunks(&self, table: &Table<L>) -> u32 {
        self.pages
            .as_ref()
            .and_then(|p| p.chunks.as_ref())
            .map_or_else(|| table.chunks.len(), |p| p.count)
    }
    fn size(&self, table: &Table<L>) -> Option<u32> {
        match self.pages.as_ref().and_then(|p| p.sizes.as_ref()) {
            Some(page) => page.get(self.sample_idx).ok().map(|v| v as u32),
            None => table.sizes.get(self.sample_idx),
        }
    }
    pub(super) fn constant_size(&self, table: &Table<L>) -> bool {
        // Paged size lists use a constant-size placeholder in the table.
        matches!(table.sizes, SampleSizes::Constant { .. })
            && self.pages.as_ref().is_none_or(|p| p.sizes.is_none())
    }
    pub(super) fn pages(&self) -> Option<&super::paged_index::Pages> {
        self.pages.as_deref()
    }
    pub(super) fn paged(&self) -> bool {
        self.pages.is_some()
    }
    pub(super) fn plan_pages(&self, batch: &mut super::seek_index::Batch, sample: u32, n: u32) {
        if let Some(p) = &self.pages {
            if let Some(page) = &p.sizes {
                batch.add(page.missing(sample));
            }
            if let Some(page) = &p.chunks {
                let chunk = u64::from(sample) * u64::from(page.count) / u64::from(n);
                batch.add(page.missing(chunk as u32));
            }
        }
    }
    /// The pages at the start of the chunk, at the sample and at the chunk offset.
    pub(super) fn missing_pages(&self) -> [Option<(u64, u64)>; 3] {
        let Some(p) = self.pages.as_ref().filter(|_| !self.exhausted) else {
            return [None; 3];
        };
        let size = |i| p.sizes.as_ref().and_then(|page| page.missing(i));
        let first = size(self.sample_idx - self.sample_in_chunk);
        [
            first,
            size(self.sample_idx).filter(|&range| Some(range) != first),
            p.chunks
                .as_ref()
                .and_then(|page| page.missing(self.chunk_idx)),
        ]
    }
    /// Whether `missing_pages` names every size page from the start of the chunk to the sample.
    pub(super) fn sizes_within_two_pages(&self) -> bool {
        let page = self.pages.as_ref().and_then(|p| p.sizes.as_ref());
        page.is_none_or(|p| p.steps(self.sample_idx - self.sample_in_chunk, self.sample_idx) <= 1)
    }
    pub(super) fn prepare(
        &mut self,
        source: &mut impl super::ByteSource,
        seek: bool,
    ) -> Result<(), super::Error> {
        #[cfg(test)]
        super::paged_tests::PREPARATIONS.update(|n| n + 1);
        if let Some(p) = &mut self.pages
            && !self.exhausted
        {
            if let Some(page) = &mut p.chunks {
                page.load(source, self.chunk_idx, !seek)?;
            }
            if let Some(page) = &mut p.sizes {
                if self.sample_idx >= page.count {
                    return Err(super::Error::InvalidHeader(
                        "size index outside table".into(),
                    ));
                }
                if seek {
                    let mut offset = 0;
                    for i in self.sample_idx - self.sample_in_chunk..self.sample_idx {
                        page.load(source, i, false)?;
                        offset += page
                            .get(i)
                            .map_err(|_| super::Error::InvalidHeader("missing size page".into()))?;
                    }
                    self.offset_in_chunk = offset;
                }
                page.load(source, self.sample_idx, !seek)?;
            }
        }
        Ok(())
    }

    /// Position and size of the next sample alone.
    pub(super) fn extent(&self, table: &Table<L>) -> Option<(u64, u32)> {
        if self.exhausted || self.sample_idx >= table.sample_count {
            return None;
        }
        let chunk_base = match self.pages.as_ref().and_then(|p| p.chunks.as_ref()) {
            Some(page) => page.get(self.chunk_idx).ok()?,
            None => table.chunks.get(self.chunk_idx)?,
        };
        let pos = chunk_base.checked_add(self.offset_in_chunk)?;
        let size = self.size(table)?;
        Some((pos, size))
    }

    /// Peeks the next packet without advancing the cursor.
    #[must_use]
    pub fn peek(&self, table: &Table<L>, edit_offset: i64) -> Option<StblSample> {
        let (pos, size) = self.extent(table)?;
        let n = self.joined(table);
        let delta = self.timing.delta;
        let cto = self.cto.offset;
        let dts = (self.dts_raw as i64).saturating_add(edit_offset);
        let pts = dts.saturating_add(cto).saturating_add(table.cto_shift);
        let keyframe = match &table.stss {
            None => true,
            Some(syncs) => syncs
                .get(self.stss_idx)
                .is_some_and(|&s| s == self.sample_idx + 1),
        };
        Some(StblSample {
            sample_idx: self.sample_idx,
            pos,
            size: size * n,
            dts,
            pts,
            duration: i64::from(delta) * i64::from(n),
            keyframe,
        })
    }

    /// Advances the cursor by one packet.
    pub fn advance(&mut self, table: &Table<L>) {
        if self.exhausted {
            return;
        }
        let Some(size) = self.size(table) else {
            self.exhausted = true;
            return;
        };
        let n = self.joined(table);
        let delta = self.timing.delta;
        self.dts_raw = self.dts_raw.saturating_add(u64::from(delta) * u64::from(n));
        self.sample_idx += n;

        if self.sample_idx >= table.sample_count {
            self.exhausted = true;
            return;
        }

        // Advance stts cursor.
        self.stts_in_run += n;
        while self.stts_in_run >= self.timing.count {
            self.stts_in_run = 0;
            let Some(next) = table.stts.next(&mut self.stts_pos, 0) else {
                self.timing = Default::default();
                break;
            };
            self.timing = next;
        }

        // Advance ctts cursor. Samples with offsets are never joined.
        if let Some(ctts) = &table.ctts {
            self.ctts_in_run += 1;
            while self.ctts_in_run >= self.cto.count {
                self.ctts_in_run = 0;
                let Some(next) = ctts.entries.next(&mut self.ctts_pos, 0) else {
                    self.cto = Default::default();
                    break;
                };
                self.cto = next;
            }
        }

        // Advance stss cursor.
        if let Some(syncs) = &table.stss {
            let target_one_based = self.sample_idx + 1;
            while self.stss_idx < syncs.len() && syncs[self.stss_idx] < target_one_based {
                self.stss_idx += 1;
            }
        }

        // Advance chunk / stsc cursor.
        let spc = self.chunk.samples_per_chunk;
        self.sample_in_chunk += n;
        if self.sample_in_chunk < spc {
            self.offset_in_chunk = self
                .offset_in_chunk
                .saturating_add(u64::from(size) * u64::from(n));
        } else {
            self.sample_in_chunk = 0;
            self.offset_in_chunk = 0;
            self.chunk_idx += 1;
            let next_chunk_1based = self.chunk_idx + 1;
            // A missing successor may arrive after this cursor was created.
            loop {
                let next = self
                    .following
                    .take()
                    .or_else(|| table.stsc.next(&mut self.stsc_pos, self.chunk.first_chunk));
                let Some(next) = next else { break };
                if next.first_chunk > next_chunk_1based {
                    self.following = Some(next);
                    break;
                }
                self.chunk = next;
            }
            if self.chunk_idx >= self.chunks(table) {
                self.exhausted = true;
            }
        }
    }

    /// Repositions the cursor to 0-based `target_sample` using run-skipping on `stts`,
    /// `ctts`, and `stsc`, and binary search on `stss`.
    pub fn seek_to_sample(&mut self, table: &Table<L>, target_sample: u32) {
        if target_sample >= table.sample_count
            || table.stsc.empty()
            || table.chunks.is_empty()
            || table.stts.empty()
        {
            self.exhausted = true;
            return;
        }
        self.exhausted = false;
        self.sample_idx = target_sample;

        let Some(timing) = table.timing_at(target_sample) else {
            self.exhausted = true;
            return;
        };
        (self.timing, self.stts_pos, self.stts_in_run, self.dts_raw) = timing;
        (self.cto, self.ctts_pos, self.ctts_in_run) = table.composition_at(target_sample);

        // Position stss via binary search.
        self.stss_idx = match &table.stss {
            None => 0,
            Some(syncs) => {
                let target_1based = target_sample + 1;
                syncs.partition_point(|&s| s < target_1based)
            }
        };

        // Position stsc / chunk_idx by run-skipping.
        let total_chunks = self.chunks(table);
        let mut p = table.stsc.start(target_sample);
        let mut samples_before = p.samples;
        let mut found_chunk = false;
        let mut current = table.stsc.next(&mut p.pos, p.previous);
        while let Some(entry) = current {
            let first_chunk_0 = entry.first_chunk.saturating_sub(1);
            current = table.stsc.next(&mut p.pos, entry.first_chunk);
            let next_first_0 = current.map_or(total_chunks, |e| {
                e.first_chunk.saturating_sub(1).min(total_chunks)
            });
            if next_first_0 <= first_chunk_0 || entry.samples_per_chunk == 0 {
                continue;
            }
            let chunks_in_run = u64::from(next_first_0 - first_chunk_0);
            let samples_in_run = chunks_in_run.saturating_mul(u64::from(entry.samples_per_chunk));
            if u64::from(target_sample) < samples_before.saturating_add(samples_in_run) {
                let offset_in_run = u64::from(target_sample) - samples_before;
                let spc = u64::from(entry.samples_per_chunk);
                let chunk_delta = (offset_in_run / spc) as u32;
                let sample_in_chunk = (offset_in_run % spc) as u32;
                let chunk_idx = first_chunk_0 + chunk_delta;
                let first_sample_of_chunk = target_sample - sample_in_chunk;
                let mut offset_in_chunk = 0u64;
                match &table.sizes {
                    SampleSizes::Constant { size, .. } => {
                        offset_in_chunk = u64::from(sample_in_chunk) * u64::from(*size);
                    }
                    _ => {
                        for s in first_sample_of_chunk..target_sample {
                            offset_in_chunk = offset_in_chunk
                                .saturating_add(u64::from(table.sizes.get(s).unwrap_or(0)));
                        }
                    }
                }
                self.chunk = entry;
                self.following = current;
                self.stsc_pos = p.pos;
                self.chunk_idx = chunk_idx;
                self.sample_in_chunk = sample_in_chunk;
                self.offset_in_chunk = offset_in_chunk;
                found_chunk = true;
                break;
            }
            samples_before = samples_before.saturating_add(samples_in_run);
        }
        if !found_chunk || self.chunk_idx >= total_chunks {
            self.exhausted = true;
        }
    }
}

/// Parses `stts` (Time-to-Sample Box).
pub fn parse_stts(
    payload: &[u8],
    track_id: Option<u32>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Vec<SttsEntry>, &'static str> {
    if payload.len() < 4 {
        return Err("truncated stts header");
    }
    if payload.len() < 8 {
        return Err("truncated stts entry_count");
    }
    load_times(payload, track_id, diagnostics, &mut 0, 0)
        .map_err(|_| "out of memory allocating stts")
}

pub(super) fn load_times<T: List<SttsEntry>>(
    payload: &[u8],
    track_id: Option<u32>,
    diagnostics: &mut Vec<Diagnostic>,
    remaining: &mut u64,
    limit: u64,
) -> Result<T, super::Error> {
    let entries = run_data(payload, 8)
        .as_chunks::<8>()
        .0
        .iter()
        .map(|bytes| SttsEntry {
            count: u32::from_be_bytes(bytes[..4].try_into().unwrap()),
            delta: u32::from_be_bytes(bytes[4..].try_into().unwrap()),
        });
    if entries.clone().any(|e| e.count != 0 && e.delta == 0) {
        diagnostics.push(Diagnostic {
            rule: "MP4-D16",
            offset: 0,
            track: track_id,
        });
    }
    T::load(entries, remaining, limit)
}

/// Parses `ctts` (Composition Time to Sample Box, version 0 unsigned and version 1 signed).
pub fn parse_ctts(payload: &[u8]) -> Result<CttsTable, &'static str> {
    let mut cur = Cursor::new(payload);
    let (version, _flags) = cur.read_full_box_header().ok_or("truncated ctts header")?;
    let entry_count = cur.read_u32().ok_or("truncated ctts entry_count")? as usize;
    let max_entries = cur.remaining() / 8;
    let count = entry_count.min(max_entries);
    let entries = Vec::load(
        composition_entries(&payload[8..], version).take(count),
        &mut 0,
        0,
    )
    .map_err(|_| "out of memory allocating ctts")?;
    Ok(CttsTable { version, entries })
}

pub(super) fn composition_entries(
    data: &[u8],
    version: u8,
) -> impl Iterator<Item = CttsEntry> + Clone {
    data.as_chunks::<8>().0.iter().map(move |bytes| {
        let count = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        let raw = u32::from_be_bytes(bytes[4..].try_into().unwrap());
        CttsEntry {
            count,
            offset: if version == 0 {
                raw.into()
            } else {
                i64::from(raw as i32)
            },
        }
    })
}

pub(super) fn chunk_entries(
    data: &[u8],
    mut previous: u32,
) -> impl Iterator<Item = StscEntry> + Clone {
    data.as_chunks::<12>().0.iter().filter_map(move |bytes| {
        let first_chunk = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        if first_chunk <= previous {
            return None;
        }
        previous = first_chunk;
        Some(StscEntry {
            first_chunk,
            samples_per_chunk: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
        })
    })
}

/// Parses `stsc` (Sample-to-Chunk Box).
pub fn parse_stsc(
    payload: &[u8],
    track_id: Option<u32>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Vec<StscEntry>, &'static str> {
    if payload.len() < 4 {
        return Err("truncated stsc header");
    }
    if payload.len() < 8 {
        return Err("truncated stsc entry_count");
    }
    load_chunks(payload, track_id, diagnostics, &mut 0, 0)
        .map_err(|_| "out of memory allocating stsc")
}

pub(super) fn run_data(payload: &[u8], width: usize) -> &[u8] {
    let n = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let count = n.min((payload.len() - 8) / width);
    &payload[8..8 + count * width]
}

pub(super) fn load_chunks<S: List<StscEntry>>(
    payload: &[u8],
    track_id: Option<u32>,
    diagnostics: &mut Vec<Diagnostic>,
    remaining: &mut u64,
    limit: u64,
) -> Result<S, super::Error> {
    let data = run_data(payload, 12);
    let entries = chunk_entries(data, 0);
    if entries.clone().count() != data.len() / 12 {
        diagnostics.push(Diagnostic {
            rule: "MP4-D18",
            offset: 0,
            track: track_id,
        });
    }
    S::load(entries, remaining, limit)
}

/// Parses `stsz` (Sample Size Box).
pub fn parse_stsz(payload: &[u8]) -> Result<SampleSizes, &'static str> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header().ok_or("truncated stsz header")?;
    let sample_size = cur.read_u32().ok_or("truncated stsz sample_size")?;
    let sample_count = cur.read_u32().ok_or("truncated stsz sample_count")?;
    if sample_size > 0 {
        return Ok(SampleSizes::Constant {
            size: sample_size,
            count: sample_count,
        });
    }
    let max_entries = cur.remaining() / 4;
    let count = (sample_count as usize).min(max_entries);
    let mut sizes = Vec::new();
    sizes
        .try_reserve_exact(count)
        .map_err(|_| "out of memory allocating stsz")?;
    for _ in 0..count {
        sizes.push(cur.read_u32().ok_or("truncated stsz entry")?);
    }
    Ok(SampleSizes::Var32(sizes))
}

/// Parses `stz2` (Compact Sample Size Box: field sizes 4, 8, and 16).
pub fn parse_stz2(payload: &[u8]) -> Result<SampleSizes, &'static str> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header().ok_or("truncated stz2 header")?;
    cur.skip(3).ok_or("truncated stz2 reserved")?;
    let field_size = cur.read_u8().ok_or("truncated stz2 field_size")?;
    let sample_count = cur.read_u32().ok_or("truncated stz2 sample_count")?;
    match field_size {
        4 => {
            let max_samples = cur.remaining().saturating_mul(2);
            let count = (sample_count as usize).min(max_samples);
            let byte_len = count.div_ceil(2);
            let bytes = cur
                .read_bytes(byte_len)
                .ok_or("truncated stz2 4-bit data")?;
            let mut data = Vec::new();
            data.try_reserve_exact(byte_len)
                .map_err(|_| "out of memory allocating stz2")?;
            data.extend_from_slice(bytes);
            Ok(SampleSizes::Compact4 {
                count: count as u32,
                data,
            })
        }
        8 => {
            let count = (sample_count as usize).min(cur.remaining());
            let bytes = cur.read_bytes(count).ok_or("truncated stz2 8-bit data")?;
            let mut data = Vec::new();
            data.try_reserve_exact(count)
                .map_err(|_| "out of memory allocating stz2")?;
            data.extend_from_slice(bytes);
            Ok(SampleSizes::Compact8(data))
        }
        16 => {
            let count = (sample_count as usize).min(cur.remaining() / 2);
            let mut data = Vec::new();
            data.try_reserve_exact(count)
                .map_err(|_| "out of memory allocating stz2")?;
            for _ in 0..count {
                data.push(cur.read_u16().ok_or("truncated stz2 16-bit entry")?);
            }
            Ok(SampleSizes::Compact16(data))
        }
        _ => Err("unsupported stz2 field_size"),
    }
}

/// Parses `stco` (32-bit Chunk Offset Box).
pub fn parse_stco(payload: &[u8]) -> Result<ChunkOffsets, &'static str> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header().ok_or("truncated stco header")?;
    let entry_count = cur.read_u32().ok_or("truncated stco entry_count")? as usize;
    let count = entry_count.min(cur.remaining() / 4);
    let mut offsets = Vec::new();
    offsets
        .try_reserve_exact(count)
        .map_err(|_| "out of memory allocating stco")?;
    for _ in 0..count {
        offsets.push(cur.read_u32().ok_or("truncated stco entry")?);
    }
    Ok(ChunkOffsets::Co32(offsets))
}

/// Parses `co64` (64-bit Chunk Offset Box).
pub fn parse_co64(payload: &[u8]) -> Result<ChunkOffsets, &'static str> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header().ok_or("truncated co64 header")?;
    let entry_count = cur.read_u32().ok_or("truncated co64 entry_count")? as usize;
    let count = entry_count.min(cur.remaining() / 8);
    let mut offsets = Vec::new();
    offsets
        .try_reserve_exact(count)
        .map_err(|_| "out of memory allocating co64")?;
    for _ in 0..count {
        offsets.push(cur.read_u64().ok_or("truncated co64 entry")?);
    }
    Ok(ChunkOffsets::Co64(offsets))
}

/// Parses `stss` (Sync Sample Box).
pub fn parse_stss(payload: &[u8]) -> Result<Vec<u32>, &'static str> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header().ok_or("truncated stss header")?;
    let entry_count = cur.read_u32().ok_or("truncated stss entry_count")? as usize;
    let count = entry_count.min(cur.remaining() / 4);
    let mut syncs = Vec::new();
    syncs
        .try_reserve_exact(count)
        .map_err(|_| "out of memory allocating stss")?;
    for _ in 0..count {
        syncs.push(cur.read_u32().ok_or("truncated stss entry")?);
    }
    Ok(syncs)
}

/// Reconciles parsed `stbl` tables, emitting diagnostics for inconsistencies
/// (`MP4-D17` for `ctts` length mismatch, `MP4-D19` for `stsz`/`stts` count mismatch).
pub fn finalize_sample_table(
    table: SampleTable,
    track_id: Option<u32>,
    diagnostics: &mut Vec<Diagnostic>,
) -> SampleTable {
    finalize_table(table, track_id, diagnostics)
}

pub(super) fn finalize_table<L: Layout>(
    mut table: Table<L>,
    track_id: Option<u32>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Table<L> {
    let stts_total: u64 = table.stts.entries().map(|e| u64::from(e.count)).sum();
    let stsz_total = u64::from(table.sizes.len());

    if stts_total != stsz_total && (stts_total > 0 || stsz_total > 0) {
        // Rule MP4-D19: stsz sample count differs from stts total; clamp to the minimum.
        diagnostics.push(Diagnostic {
            rule: "MP4-D19",
            offset: 0,
            track: track_id,
        });
    }
    let effective = stts_total.min(stsz_total).min(u64::from(u32::MAX)) as u32;
    table.sample_count = effective;

    // Compute total duration of effective stbl samples for hybrid stbl + moof files.
    let mut rem = effective;
    let mut total_dur = 0u64;
    for entry in table.stts.entries() {
        if rem == 0 {
            break;
        }
        let take = rem.min(entry.count);
        total_dur =
            total_dur.saturating_add(u64::from(take).saturating_mul(u64::from(entry.delta)));
        rem -= take;
    }
    table.total_duration = total_dur;

    if let Some(ctts) = &table.ctts {
        let ctts_total: u64 = ctts.entries.entries().map(|e| u64::from(e.count)).sum();
        if ctts_total != u64::from(effective) && effective > 0 {
            // Rule MP4-D17: ctts total sample count differs from track sample count;
            // pad missing entries with 0 or ignore extra entries.
            diagnostics.push(Diagnostic {
                rule: "MP4-D17",
                offset: 0,
                track: track_id,
            });
        }
        if ctts.version == 1 {
            let min_cto = ctts.entries.entries().map(|e| e.offset).min().unwrap_or(0);
            if min_cto < 0 {
                table.cto_shift = -min_cto;
            }
        }
    }

    table
}

#[cfg(test)]
#[test]
fn public_tables_infer_vec_fields() {
    let offsets = CttsTable {
        version: 0,
        entries: Default::default(),
    };
    assert!(offsets.entries.is_empty());
    let _ = StblCursor::new(&Default::default());
    let _ = finalize_sample_table(Default::default(), None, &mut Vec::new());
    let movie = super::boxes::MoovData {
        movie_timescale: 1,
        tracks: vec![],
        trex_defaults: vec![],
        diagnostics: vec![],
    };
    assert!(movie.tracks.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The run-based lookups must agree with checking every sample.
    #[test]
    fn lookups_match_a_sample_by_sample_scan() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..500 {
            let stts = (0..rand(5) + 1)
                .map(|_| SttsEntry {
                    count: rand(6) as u32,
                    delta: rand(4) as u32,
                })
                .collect();
            let ctts = (round % 4 != 0).then(|| CttsTable {
                version: 1,
                entries: (0..rand(6))
                    .map(|_| CttsEntry {
                        count: rand(5) as u32,
                        offset: rand(12) as i64 - 6,
                    })
                    .collect(),
            });
            let table = SampleTable {
                stts,
                ctts,
                sizes: SampleSizes::Constant {
                    size: 1,
                    count: rand(25) as u32,
                },
                ..SampleTable::default()
            };
            let table = finalize_sample_table(table, None, &mut Vec::new());
            let edit = rand(9) as i64 - 4;
            let pts: Vec<i64> = (0..table.sample_count)
                .map(|i| table.pts_at(i, edit).expect("sample in stts"))
                .collect();
            for target in -12..40 {
                let last = pts.iter().rposition(|&p| p <= target).unwrap_or(0);
                assert_eq!(
                    table.find_sync_at_or_before(target, edit),
                    pts.get(last).map(|&p| (last as u32, p)),
                );
                let first = pts.iter().position(|&p| p >= target).unwrap_or(pts.len());
                assert_eq!(table.find_first_at_or_after(target, edit), first as u32);
            }
        }
    }

    /// `target - first_pts` doesn't fit an `i64` here.
    #[test]
    fn far_target_with_a_negative_first_pts_lands_on_the_last_sample() {
        let table = SampleTable {
            stts: vec![SttsEntry {
                count: 10,
                delta: 5,
            }],
            sample_count: 10,
            ..SampleTable::default()
        };
        assert_eq!(table.find_sync_at_or_before(i64::MAX, -20), Some((9, 25)));
        assert_eq!(table.find_first_at_or_after(i64::MAX, -20), 10);
    }
}
