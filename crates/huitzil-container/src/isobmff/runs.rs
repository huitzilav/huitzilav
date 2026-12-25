// SPDX-License-Identifier: MPL-2.0
use super::stbl::{Composition, chunk_entries, composition_entries};
use super::{
    ByteSource, Diagnostic, Error, HintPriority, SampleTable, TransportHint, read_exact_at,
};

#[derive(Default, Debug, Clone)]
pub(super) struct Runs {
    pub composition: Option<Prefix>,
    pub chunks: Option<Prefix>,
}

#[derive(Debug, Clone)]
pub(super) struct Prefix {
    pos: u64,
    left: u64,
    covered: u64,
    halfway: u64,
    bad: bool,
}

impl Prefix {
    pub fn new(pos: u64, end: u64, count: u32, width: u64) -> Self {
        Self {
            pos,
            left: ((end - pos) / width).min(count.into()),
            covered: 0,
            halfway: 0,
            bad: false,
        }
    }
    pub fn remaining_range(&self, width: u64) -> Option<(u64, u64)> {
        (self.left > 0).then_some((self.pos, self.left * width))
    }
    pub fn background_range(&self, width: u64) -> Option<(u64, u64)> {
        (self.left > 0).then(|| {
            (
                self.pos,
                self.left.min(super::playback_index::STEP / width) * width,
            )
        })
    }
    pub fn estimate(&self, idx: u32, n: u32, width: u64) -> Option<(u64, u64)> {
        let target = u64::from(idx);
        if self.left == 0 || self.covered > target {
            return None;
        }
        let remaining = u64::from(n).saturating_sub(self.covered).max(1);
        let entries = (target - self.covered).min(remaining) * self.left / remaining;
        let margin = (entries / 32).max(super::paged_index::page_size() / width);
        let count = (entries + margin)
            .min(self.left)
            .min(4 * 1024 * 1024 / width);
        Some((self.pos, count * width))
    }
    fn read(
        &mut self,
        ctx: &mut Context<'_, impl ByteSource>,
        width: u64,
        idx: u32,
        n: u32,
    ) -> Result<Vec<u8>, Error> {
        let step = self.left.min(super::paged_index::page_size() / width);
        let count = if ctx.background {
            self.left.min(super::playback_index::STEP / width)
        } else if ctx.batch.is_some() {
            let bytes = self.estimate(idx, n, width).unwrap().1;
            bytes / width
        } else {
            step
        };
        if let Some(batch) = &mut ctx.batch {
            batch.start(ctx.source, self.pos);
        }
        let mut bytes = vec![0; (count * width) as usize];
        if !read_exact_at(ctx.source, self.pos, &mut bytes)? {
            return Err(Error::InvalidHeader("truncated sample runs".into()));
        }
        Ok(bytes)
    }
    fn commit(&mut self, bytes: usize, width: u64, covered: u64) {
        self.pos += bytes as u64;
        self.left -= bytes as u64 / width;
        self.halfway = self.covered + (covered - self.covered) / 2;
        self.covered = covered;
    }
    fn hint(&mut self, source: &mut impl ByteSource, idx: u64, width: u64) {
        if self.left > 0 && idx >= self.halfway {
            source.hint(TransportHint::WillRead {
                offset: self.pos,
                len: (self.left * width).min(super::paged_index::page_size()),
                priority: HintPriority::Soon,
            });
            self.halfway = u64::MAX;
        }
    }
}

pub(super) struct Context<'a, S> {
    pub background: bool,
    pub batch: Option<&'a mut super::seek_index::Batch>,
    pub source: &'a mut S,
    pub diagnostics: &'a mut Vec<Diagnostic>,
    pub remaining: &'a mut u64,
    pub limit: u64,
    pub id: u32,
}
impl<S> Context<'_, S> {
    fn report(&mut self, rule: &'static str) {
        self.diagnostics.push(Diagnostic {
            rule,
            offset: 0,
            track: Some(self.id),
        });
    }
}

impl Runs {
    // Foreground loading covers the next sample as well as the current one.
    pub fn next_check(&self) -> u32 {
        [&self.composition, &self.chunks]
            .into_iter()
            .flatten()
            .filter(|run| run.left > 0)
            .map(|run| run.covered.min(run.halfway).saturating_sub(1))
            .min()
            .unwrap_or(u64::MAX)
            .min(u64::from(u32::MAX)) as u32
    }

    // Leave room for two variable-length fields per run, checkpoints
    // and spare vector capacity before spending the budget on read-ahead.
    pub fn growth_allowance(&self) -> u64 {
        [&self.composition, &self.chunks]
            .into_iter()
            .flatten()
            .filter(|r| r.left > 0)
            .map(|r| r.left * 16 + 32)
            .sum()
    }
    pub fn pending(&self) -> bool {
        self.composition.as_ref().is_some_and(|r| r.left > 0)
            || self.chunks.as_ref().is_some_and(|r| r.left > 0)
    }
    pub fn composition_to(
        &mut self,
        ctx: &mut Context<'_, impl ByteSource>,
        table: &mut SampleTable,
        idx: u32,
    ) -> Result<(), Error> {
        let Some(run) = &mut self.composition else {
            return Ok(());
        };
        let entries = &mut table
            .ctts
            .get_or_insert_with(|| Composition {
                version: 0,
                entries: Default::default(),
            })
            .entries;
        let target = u64::from(idx);
        while run.left > 0 && (ctx.background || run.covered <= target) {
            let data = run.read(ctx, 8, idx, table.sample_count)?;
            entries.append(composition_entries(&data, 0), ctx.remaining, ctx.limit)?;
            run.commit(data.len(), 8, entries.samples());
            if !run.bad
                && (run.left == 0 || run.covered > u64::from(table.sample_count))
                && table.sample_count > 0
                && run.covered != u64::from(table.sample_count)
            {
                run.bad = true;
                ctx.report("MP4-D17");
            }
            if ctx.background {
                return Ok(());
            }
        }
        if ctx.batch.is_none() {
            run.hint(ctx.source, target, 8);
        }
        Ok(())
    }

    pub fn chunks_to(
        &mut self,
        ctx: &mut Context<'_, impl ByteSource>,
        table: &mut SampleTable,
        idx: u32,
    ) -> Result<(), Error> {
        let Some(run) = &mut self.chunks else {
            return Ok(());
        };
        let target = u64::from(idx);
        while run.left > 0 && (ctx.background || run.covered <= target) {
            let data = run.read(ctx, 12, idx, table.sample_count)?;
            let entries = chunk_entries(&data, table.stsc.last().first_chunk);
            let invalid = !run.bad && entries.clone().count() != data.len() / 12;
            table.stsc.append(entries, ctx.remaining, ctx.limit)?;
            run.commit(data.len(), 12, table.stsc.samples());
            if invalid {
                ctx.report("MP4-D18");
                run.bad = true;
            }
            if ctx.background {
                return Ok(());
            }
        }
        if ctx.batch.is_none() {
            run.hint(ctx.source, target, 12);
        }
        Ok(())
    }
}

impl<S: ByteSource, A: super::Allocator> super::Mp4Demuxer<S, A> {
    pub(super) fn load_composition(
        &mut self,
        id: u32,
        time: i64,
        primary: bool,
        batch: &mut super::seek_index::Batch,
    ) -> Result<(), Error> {
        let Some(ts) = self.track_states.get_mut(&id) else {
            return Ok(());
        };
        if ts.runs.composition.as_ref().is_none_or(|run| run.left == 0) {
            return Ok(());
        }
        let bound = ts.decode_bound(time, primary);
        let table = &mut ts.sample_table;
        let mut ctx = Context {
            background: false,
            batch: Some(batch),
            source: &mut self.reader.source,
            diagnostics: &mut self.diagnostics,
            remaining: &mut self.remaining,
            limit: self.limits.max_box_size,
            id,
        };
        ts.runs
            .composition_to(&mut ctx, table, bound.min(table.sample_count))
    }
}
