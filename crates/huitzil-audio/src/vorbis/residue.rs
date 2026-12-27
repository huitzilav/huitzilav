// SPDX-License-Identifier: MPL-2.0
//! Vorbis I §8, the fine detail of the spectrum.
use super::bits::Bits;
use super::codebook::{Codebook, Vectors, lattice};
use crate::Error;

pub(super) struct Residue {
    kind: u8,
    begin: usize,
    end: usize,
    partition: usize,
    class_book: u8,
    /// Per class, the book of each pass.
    books: Vec<[Option<u8>; 8]>,
    passes: usize,
}

/// Memory that is used again for every packet.
#[derive(Default)]
pub(super) struct Scratch {
    /// The class of each partition, one channel after the other.
    classes: Vec<u8>,
    /// All channels of a type 2 residue, interleaved.
    interleaved: Vec<f32>,
}

impl Residue {
    /// §8.6.1
    pub fn read(bits: &mut Bits, books: &[Codebook]) -> Result<Self, Error> {
        let kind = bits.need(16)?;
        if kind > 2 {
            return Err(Error::Unsupported);
        }
        let begin = bits.need(24)? as usize;
        let end = bits.need(24)? as usize;
        let partition = bits.need(24)? as usize + 1;
        let class_count = bits.need(6)? + 1;
        let class_book = bits.need(8)?;
        let book = books.get(class_book as usize).ok_or(Error::Damaged)?;
        let combinations = match class_count {
            1 => Some(1),
            n => n.checked_pow(book.dimensions as u32),
        };
        if book.dimensions == 0 || combinations.is_none_or(|n| n > book.entries) {
            return Err(Error::Damaged);
        }
        let mut cascades = Vec::new();
        for _ in 0..class_count {
            let low = bits.need(3)?;
            let high = if bits.need_flag()? { bits.need(5)? } else { 0 };
            cascades.push(high << 3 | low);
        }
        let mut residue = Self {
            kind: kind as u8,
            begin,
            end,
            partition,
            class_book: class_book as u8,
            books: Vec::new(),
            passes: 0,
        };
        for cascade in cascades {
            let mut class = [None; 8];
            for (pass, slot) in class.iter_mut().enumerate() {
                if cascade >> pass & 1 == 1 {
                    let number = bits.need(8)?;
                    // VOR-D04. Vectors that don't fill a partition exactly have no defined place.
                    if !books
                        .get(number as usize)
                        .is_some_and(|b| b.has_vectors() && partition.is_multiple_of(b.dimensions))
                    {
                        return Err(Error::Damaged);
                    }
                    *slot = Some(number as u8);
                    residue.passes = residue.passes.max(pass + 1);
                }
            }
            residue.books.push(class);
        }
        Ok(residue)
    }

    /// §8.6.2 to §8.6.5. `rows` has one row of `width` elements per channel of the packet, of which the first `n` are zero.
    /// `channels` are the rows this residue fills, `wanted` says which are in use.
    /// Returns how many elements at the start of each row can be other than zero.
    #[allow(clippy::too_many_arguments)]
    pub fn decode(
        &self,
        bits: &mut Bits,
        books: &[Codebook],
        channels: &[u8],
        wanted: &[bool],
        rows: &mut [f32],
        width: usize,
        n: usize,
        scratch: &mut Scratch,
    ) -> usize {
        let count = channels.len();
        if !channels.iter().any(|&c| wanted[c as usize]) {
            return 0;
        }
        if self.kind < 2 || count == 1 {
            let used = channels.iter().filter(|&&c| wanted[c as usize]);
            let starts = used.map(|&c| c as usize * width);
            self.partitions(bits, books, starts, rows, n, &mut scratch.classes);
            return self.end.min(n);
        }
        let end = self.end.min(n * count);
        scratch.interleaved.clear();
        scratch.interleaved.resize(end.next_multiple_of(count), 0.);
        let single = std::iter::once(0);
        self.partitions(
            bits,
            books,
            single,
            &mut scratch.interleaved,
            end,
            &mut scratch.classes,
        );
        separate(&scratch.interleaved, channels, rows, width);
        end.div_ceil(count)
    }

    fn partitions(
        &self,
        bits: &mut Bits,
        books: &[Codebook],
        starts: impl Iterator<Item = usize> + Clone,
        out: &mut [f32],
        size: usize,
        classes: &mut Vec<u8>,
    ) {
        let begin = self.begin.min(size);
        let count = self.end.min(size).saturating_sub(begin) / self.partition;
        let class_book = &books[self.class_book as usize];
        // With a single class the number of dimensions has no upper limit.
        let group = class_book.dimensions.min(count.max(32));
        classes.clear();
        classes.resize(starts.clone().count() * count, 0);
        for pass in 0..self.passes {
            for first in (0..count).step_by(group) {
                if pass == 0 {
                    for channel in 0..starts.clone().count() {
                        let Some(word) = class_book.decode(bits) else {
                            return;
                        };
                        let end = (first + group).min(count);
                        let classes = &mut classes[channel * count..][first..end];
                        self.split_classes(word, group, classes);
                    }
                }
                for i in first..(first + group).min(count) {
                    for (channel, start) in starts.clone().enumerate() {
                        let class = classes[channel * count + i];
                        let Some(book) = self.books[class as usize][pass] else {
                            continue;
                        };
                        let at = start + begin + i * self.partition;
                        let out = &mut out[at..][..self.partition];
                        let book = &books[book as usize];
                        let done = if self.kind == 0 {
                            add_strided(book, bits, out)
                        } else {
                            add_in_order(book, bits, out)
                        };
                        if done.is_none() {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// The classes are the digits of the entry number, the last one lowest.
    fn split_classes(&self, word: u32, group: usize, classes: &mut [u8]) {
        let base = self.books.len() as u32;
        let mut rest = word;
        for i in (0..group).rev() {
            if let Some(class) = classes.get_mut(i) {
                *class = (rest % base) as u8;
            }
            rest /= base;
        }
    }
}

/// §8.6.3
fn add_strided(book: &Codebook, bits: &mut Bits, out: &mut [f32]) -> Option<()> {
    let step = out.len() / book.dimensions;
    for i in 0..step {
        let entry = book.decode(bits)?;
        let mut places = out[i..].iter_mut().step_by(step);
        add_vector(book, entry, |v| {
            if let Some(x) = places.next() {
                *x += v;
            }
        });
    }
    Some(())
}

/// §8.6.4
fn add_in_order(book: &Codebook, bits: &mut Bits, out: &mut [f32]) -> Option<()> {
    if let Vectors::Table(table) = &book.vectors {
        match book.dimensions {
            1 => return add_fixed::<1>(book, table, bits, out),
            2 => return add_fixed::<2>(book, table, bits, out),
            4 => return add_fixed::<4>(book, table, bits, out),
            8 => return add_fixed::<8>(book, table, bits, out),
            _ => {}
        }
    }
    for part in out.chunks_exact_mut(book.dimensions) {
        let entry = book.decode(bits)?;
        let mut places = part.iter_mut();
        add_vector(book, entry, |v| {
            if let Some(x) = places.next() {
                *x += v;
            }
        });
    }
    Some(())
}

fn add_fixed<const D: usize>(
    book: &Codebook,
    table: &[f32],
    bits: &mut Bits,
    out: &mut [f32],
) -> Option<()> {
    let vectors = table.as_chunks::<D>().0;
    for part in out.as_chunks_mut::<D>().0 {
        let vector = &vectors[book.decode(bits)? as usize];
        for (x, v) in part.iter_mut().zip(vector) {
            *x += v;
        }
    }
    Some(())
}

fn add_vector(book: &Codebook, entry: u32, mut add: impl FnMut(f32)) {
    let d = book.dimensions;
    match &book.vectors {
        Vectors::None => {}
        Vectors::Table(t) => t[entry as usize * d..][..d].iter().for_each(|&v| add(v)),
        Vectors::Lattice { values, sequence } => lattice(values, *sequence, entry, d, add),
    }
}

/// §8.6.5, step 3.
fn separate(interleaved: &[f32], channels: &[u8], rows: &mut [f32], width: usize) {
    if let &[a, b] = channels {
        let (first, second) = rows.split_at_mut(b as usize * width);
        let pairs = interleaved.as_chunks::<2>().0;
        let a = &mut first[a as usize * width..][..pairs.len()];
        let b = &mut second[..pairs.len()];
        for ((pair, a), b) in pairs.iter().zip(a).zip(b) {
            *a = pair[0];
            *b = pair[1];
        }
        return;
    }
    for (i, &c) in channels.iter().enumerate() {
        let row = &mut rows[c as usize * width..][..interleaved.len() / channels.len()];
        for (x, group) in row.iter_mut().zip(interleaved.chunks_exact(channels.len())) {
            *x = group[i];
        }
    }
}
