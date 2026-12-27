// SPDX-License-Identifier: MPL-2.0
//! Vorbis I §3, codewords and the vectors they stand for.
use super::bits::{Bits, ilog};
use crate::Error;

/// Codewords up to this length are found with one look into a table.
const FAST_BITS: u32 = 10;

/// Entries that follow each other, with codewords of one length that follow each other too.
#[derive(Clone, Copy)]
struct Run {
    /// The first codeword, starting at the highest bit.
    code: u32,
    len: u32,
    entry: u32,
}

pub(super) enum Vectors {
    /// Lookup type 0: only good for entry numbers.
    None,
    /// All vectors, one after the other.
    Table(Vec<f32>),
    /// Lookup type 1, worked out when needed.
    Lattice { values: Vec<f64>, sequence: bool },
}

pub(super) struct Codebook {
    pub dimensions: usize,
    pub entries: u32,
    pub vectors: Vectors,
    /// By the next bits of the packet: entry << 8 | length, or 0 for a longer codeword.
    fast: Vec<u32>,
    long: Vec<Run>,
}

impl Codebook {
    /// §3.2.1. `room` is how many more vector elements may be put into tables.
    pub fn read(bits: &mut Bits, room: &mut usize) -> Result<Self, Error> {
        if bits.read(24) != Some(0x564342) {
            return Err(Error::Damaged);
        }
        let dimensions = bits.need(16)? as usize;
        let entries = bits.need(24)?;
        let runs = if bits.need_flag()? {
            ordered_runs(bits, entries)?
        } else {
            unordered_runs(bits, entries)?
        };
        let vectors = read_vectors(bits, entries, dimensions, room)?;
        let (fast, long) = tables(runs);
        Ok(Self {
            dimensions,
            entries,
            vectors,
            fast,
            long,
        })
    }
    pub fn has_vectors(&self) -> bool {
        !matches!(self.vectors, Vectors::None)
    }
    /// The entry number of the next codeword, or `None` at the end of the packet.
    #[inline(always)]
    pub fn decode(&self, bits: &mut Bits) -> Option<u32> {
        let next = bits.peek();
        let slot = self.fast[next as usize & (self.fast.len() - 1)];
        if slot == 0 {
            return self.decode_long(bits, next);
        }
        bits.skip(slot & 0xff)?;
        Some(slot >> 8)
    }
    #[inline(never)]
    fn decode_long(&self, bits: &mut Bits, next: u32) -> Option<u32> {
        let code = next.reverse_bits();
        let run = &self.long[self.long.partition_point(|r| r.code <= code) - 1];
        bits.skip(run.len)?;
        Some(run.entry + ((code - run.code) >> (32 - run.len)))
    }
}

/// §3.2.1 with the `ordered` flag. At most 32 runs, however many entries there are.
fn ordered_runs(bits: &mut Bits, entries: u32) -> Result<Vec<Run>, Error> {
    let mut runs = Vec::new();
    let mut entry = 0;
    let mut code = 0u64;
    let first = bits.need(5)? + 1;
    for len in first.. {
        if entry == entries {
            break;
        }
        let count = bits.need(ilog(entries - entry))?;
        if len > 32 || count > entries - entry {
            return Err(Error::Damaged);
        }
        if count > 0 {
            if code >> 32 != 0 {
                return Err(Error::Damaged);
            }
            runs.push(Run {
                code: code as u32,
                len,
                entry,
            });
            entry += count;
            code += u64::from(count) << (32 - len);
        }
    }
    single_or_full(runs, entries, code == 1 << 32)
}

/// §3.2.1 without the `ordered` flag. Each entry in use takes the lowest codeword that is free.
fn unordered_runs(bits: &mut Bits, entries: u32) -> Result<Vec<Run>, Error> {
    let sparse = bits.need_flag()?;
    let least = if sparse { 1 } else { 5 };
    if u64::from(entries) * least > bits.left() {
        return Err(Error::Damaged);
    }
    let mut runs = Vec::new();
    // The part of the tree that is still free, as at most one subtree per depth. The deeper one is always the lower one,
    // so the deepest that is not too deep has the lowest free codeword.
    let mut free = [None; 33];
    free[0] = Some(0u32);
    for entry in 0..entries {
        if sparse && !bits.need_flag()? {
            continue;
        }
        let len = bits.need(5)? + 1;
        let top = (0..=len as usize)
            .rev()
            .find(|&d| free[d].is_some())
            .ok_or(Error::Damaged)?;
        let code = free[top].take().ok_or(Error::Damaged)?;
        for (depth, slot) in free
            .iter_mut()
            .enumerate()
            .take(len as usize + 1)
            .skip(top + 1)
        {
            *slot = Some(code | 1 << (32 - depth));
        }
        runs.push(Run { code, len, entry });
    }
    let full = free.iter().all(Option::is_none);
    let used = runs.len() as u32;
    single_or_full(runs, used, full)
}

/// VOR-D03, §3.2.1 and its errata 20150226: a tree is full, or it is one codeword of one bit.
fn single_or_full(mut runs: Vec<Run>, used: u32, full: bool) -> Result<Vec<Run>, Error> {
    if used == 1 && runs[0].len == 1 {
        // Either value of the bit stands for the entry.
        runs.push(Run {
            code: 1 << 31,
            ..runs[0]
        });
    } else if !full {
        return Err(Error::Damaged);
    }
    Ok(runs)
}

fn tables(mut runs: Vec<Run>) -> (Vec<u32>, Vec<Run>) {
    runs.sort_unstable_by_key(|r| r.code);
    let longest = runs.iter().map(|r| r.len).max().unwrap_or(0);
    let mut fast = vec![0; 1 << longest.min(FAST_BITS)];
    for (i, run) in runs.iter().enumerate().filter(|(_, r)| r.len <= FAST_BITS) {
        let end = runs.get(i + 1).map_or(1 << 32, |r| u64::from(r.code));
        let codes = (u64::from(run.code)..end).step_by(1 << (32 - run.len));
        for (code, entry) in codes.zip(run.entry..) {
            let first = (code as u32).reverse_bits() as usize;
            for slot in fast[first..].iter_mut().step_by(1 << run.len) {
                *slot = entry << 8 | run.len;
            }
        }
    }
    runs.retain(|r| r.len > FAST_BITS);
    (fast, runs)
}

fn read_vectors(
    bits: &mut Bits,
    entries: u32,
    dimensions: usize,
    room: &mut usize,
) -> Result<Vectors, Error> {
    let kind = bits.need(4)?;
    match kind {
        0 => return Ok(Vectors::None),
        1 | 2 => {}
        _ => return Err(Error::Unsupported),
    }
    let minimum = unpack_float(bits.need(32)?);
    let delta = unpack_float(bits.need(32)?);
    let width = bits.need(4)? + 1;
    let sequence = bits.need_flag()?;
    if dimensions == 0 {
        return Err(Error::Damaged);
    }
    let elements = u64::from(entries) * dimensions as u64;
    let count = if kind == 1 {
        u64::from(lookup1_values(entries, dimensions))
    } else {
        elements
    };
    if count * u64::from(width) > bits.left() {
        return Err(Error::Damaged);
    }
    let mut value = || bits.need(width).map(|m| f64::from(m) * delta + minimum);
    if kind == 2 {
        let mut table = Vec::with_capacity(count as usize);
        for _ in 0..entries {
            let mut last = 0.;
            for _ in 0..dimensions {
                let v = value()? + last;
                table.push(v as f32);
                if sequence {
                    last = v;
                }
            }
        }
        return Ok(Vectors::Table(table));
    }
    let values = (0..count).map(|_| value()).collect::<Result<Vec<_>, _>>()?;
    if elements > *room as u64 {
        return Ok(Vectors::Lattice { values, sequence });
    }
    *room -= elements as usize;
    let mut table = Vec::with_capacity(elements as usize);
    for entry in 0..entries {
        lattice(&values, sequence, entry, dimensions, |v| table.push(v));
    }
    Ok(Vectors::Table(table))
}

/// §3.2.1, vector value decode for lookup type 1.
#[inline]
pub(super) fn lattice(
    values: &[f64],
    sequence: bool,
    entry: u32,
    dimensions: usize,
    mut put: impl FnMut(f32),
) {
    let mut rest = entry as usize;
    let mut last = 0.;
    for _ in 0..dimensions {
        let v = values[rest % values.len()] + last;
        rest /= values.len();
        if sequence {
            last = v;
        }
        put(v as f32);
    }
}

/// §9.2.2
fn unpack_float(x: u32) -> f64 {
    let mantissa = f64::from(x & 0x1f_ffff);
    let exponent = (x >> 21 & 0x3ff) as i32 - 788;
    let value = mantissa * 2f64.powi(exponent);
    if x >> 31 == 1 { -value } else { value }
}

/// §9.2.3, the largest number whose power of `dimensions` is not above `entries`.
fn lookup1_values(entries: u32, dimensions: usize) -> u32 {
    let fits = |r: u32| {
        r < 2
            || dimensions <= 24
                && r.checked_pow(dimensions as u32)
                    .is_some_and(|p| p <= entries)
    };
    let (mut low, mut high) = (0, entries + 1);
    while high - low > 1 {
        let middle = low.midpoint(high);
        if fits(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}
