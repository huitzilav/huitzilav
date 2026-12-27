// SPDX-License-Identifier: MPL-2.0
//! Vorbis I §6 and §7, the rough shape of a channel's spectrum.
use super::bits::{Bits, ilog};
use super::codebook::{Codebook, Vectors, lattice};
use super::levels::LEVELS;
use crate::Error;
use std::f64::consts::PI;

/// What one packet says about the floor of one channel.
#[derive(Clone)]
pub(super) struct Curve {
    /// Floor 0.
    amplitude: u64,
    cosines: [f64; 255],
    /// Floor 1, corners of the curve from left to right.
    corners: [(u16, u8); 65],
    count: usize,
}
impl Curve {
    pub const EMPTY: Self = Self {
        amplitude: 0,
        cosines: [0.; 255],
        corners: [(0, 0); 65],
        count: 0,
    };
}

pub(super) enum Floor {
    Zero(Floor0),
    One(Floor1),
}
impl Floor {
    pub fn read(bits: &mut Bits, books: &[Codebook], blocks: [usize; 2]) -> Result<Self, Error> {
        match bits.need(16)? {
            0 => Floor0::read(bits, books, blocks).map(Self::Zero),
            1 => Floor1::read(bits, books).map(Self::One),
            _ => Err(Error::Unsupported),
        }
    }
    /// False if the channel is unused. `Ok(None)` is the end of the packet.
    pub fn decode(
        &self,
        bits: &mut Bits,
        books: &[Codebook],
        curve: &mut Curve,
    ) -> Result<Option<bool>, Error> {
        match self {
            Self::Zero(f) => f.decode(bits, books, curve),
            Self::One(f) => Ok(f.decode(bits, books, curve)),
        }
    }
    /// Multiplies the start of a spectrum by the curve. `size` is 0 for short blocks and 1 for long ones.
    pub fn apply(&self, curve: &Curve, size: usize, spectrum: &mut [f32]) {
        match self {
            Self::Zero(f) => f.apply(curve, size, spectrum),
            Self::One(_) => apply_corners(&curve.corners[..curve.count], spectrum),
        }
    }
}

pub(super) struct Floor0 {
    order: usize,
    amplitude_bits: u32,
    offset: f64,
    books: Vec<u8>,
    /// Per block size: where a value of the Bark map ends in the spectrum, and cos ω for it.
    maps: [Vec<(u16, f64)>; 2],
}
impl Floor0 {
    /// §6.2.1
    fn read(bits: &mut Bits, books: &[Codebook], blocks: [usize; 2]) -> Result<Self, Error> {
        let order = bits.need(8)? as usize;
        let rate = f64::from(bits.need(16)?);
        let map_size = f64::from(bits.need(16)?);
        let amplitude_bits = bits.need(6)?;
        let offset = f64::from(bits.need(8)?);
        let count = bits.need(4)? + 1;
        let list = (0..count)
            .map(|_| match bits.need(8)? {
                b if books.get(b as usize).is_some_and(Codebook::has_vectors) => Ok(b as u8),
                _ => Err(Error::Damaged),
            })
            .collect::<Result<_, _>>()?;
        // The formula divides by both.
        if rate == 0. || map_size == 0. {
            return Err(Error::Damaged);
        }
        Ok(Self {
            order,
            amplitude_bits,
            offset,
            books: list,
            maps: blocks.map(|block| bark_map(rate, map_size, block / 2)),
        })
    }
    /// §6.2.2
    fn decode(
        &self,
        bits: &mut Bits,
        books: &[Codebook],
        curve: &mut Curve,
    ) -> Result<Option<bool>, Error> {
        let low = self.amplitude_bits.min(32);
        let (Some(a), Some(b)) = (bits.read(low), bits.read(self.amplitude_bits - low)) else {
            return Ok(None);
        };
        curve.amplitude = u64::from(a) | u64::from(b).checked_shl(low).unwrap_or(0);
        if curve.amplitude == 0 {
            return Ok(Some(false));
        }
        let Some(number) = bits.read(ilog(self.books.len() as u32)) else {
            return Ok(None);
        };
        let book = self.books.get(number as usize).ok_or(Error::Damaged)?;
        let book = &books[*book as usize];
        let mut last = 0.;
        let mut filled = 0;
        loop {
            let Some(entry) = book.decode(bits) else {
                return Ok(None);
            };
            let base = last;
            // Elements beyond the order are read but not used.
            let mut put = |v: f32| {
                last = base + f64::from(v);
                if filled < self.order {
                    curve.cosines[filled] = last.cos();
                }
                filled += 1;
            };
            let d = book.dimensions;
            match &book.vectors {
                Vectors::None => return Err(Error::Damaged),
                Vectors::Table(t) => t[entry as usize * d..][..d].iter().for_each(|&v| put(v)),
                Vectors::Lattice { values, sequence } => {
                    lattice(values, *sequence, entry, d, put);
                }
            }
            if filled >= self.order {
                return Ok(Some(true));
            }
        }
    }
    /// §6.2.3
    fn apply(&self, curve: &Curve, size: usize, spectrum: &mut [f32]) {
        let most = ((1u64 << self.amplitude_bits) - 1) as f64;
        let amplitude = curve.amplitude as f64 * self.offset / most;
        let mut start = 0;
        for &(end, w) in &self.maps[size] {
            let end = (end as usize).min(spectrum.len());
            // Numbered from 0, so `even` has the first one.
            let (mut even, mut odd) = (1., 1.);
            let (pairs, single) = curve.cosines[..self.order].as_chunks();
            for [a, b] in pairs {
                even *= 4. * (a - w) * (a - w);
                odd *= 4. * (b - w) * (b - w);
            }
            let sum = if let [c] = single {
                odd * (1. - w * w) + even * (c - w) * (c - w)
            } else {
                (odd * (1. - w) + even * (1. + w)) / 2.
            };
            let value = (0.11512925 * (amplitude / sum.sqrt() - self.offset)).exp() as f32;
            for x in &mut spectrum[start..end] {
                *x *= value;
            }
            start = end;
        }
    }
}

fn bark_map(rate: f64, map_size: f64, n: usize) -> Vec<(u16, f64)> {
    let bark =
        |x: f64| 13.1 * (0.00074 * x).atan() + 2.24 * (0.0000000185 * x * x).atan() + 0.0001 * x;
    let value = |i: usize| {
        let x = bark(rate * i as f64 / (2 * n) as f64) * map_size / bark(0.5 * rate);
        x.floor().min(map_size - 1.)
    };
    let mut map: Vec<(u16, f64)> = Vec::new();
    let mut last = -1.;
    for i in 0..n {
        let v = value(i);
        if v != last {
            map.push((0, (PI * v / map_size).cos()));
            last = v;
        }
        if let Some(run) = map.last_mut() {
            run.0 = i as u16 + 1;
        }
    }
    map
}

#[derive(Clone, Default)]
struct Class {
    dimensions: usize,
    subclass_bits: u32,
    master: u8,
    books: [Option<u8>; 8],
}

struct Point {
    x: u16,
    /// Positions in the list of the closest points among the earlier ones, §9.2.4 and §9.2.5.
    low: u8,
    high: u8,
}

pub(super) struct Floor1 {
    partitions: Vec<u8>,
    classes: Vec<Class>,
    multiplier: i32,
    range: i32,
    points: Vec<Point>,
    /// Positions in the list, from left to right.
    order: Vec<u8>,
}
impl Floor1 {
    /// §7.2.2
    fn read(bits: &mut Bits, books: &[Codebook]) -> Result<Self, Error> {
        let known = |b: u32| {
            if (b as usize) < books.len() {
                Ok(b as u8)
            } else {
                Err(Error::Damaged)
            }
        };
        let count = bits.need(5)?;
        let partitions = (0..count)
            .map(|_| Ok(bits.need(4)? as u8))
            .collect::<Result<Vec<_>, Error>>()?;
        let class_count = partitions.iter().max().map_or(0, |&m| m + 1);
        let mut classes = vec![Class::default(); class_count.into()];
        for class in &mut classes {
            class.dimensions = bits.need(3)? as usize + 1;
            class.subclass_bits = bits.need(2)?;
            if class.subclass_bits > 0 {
                class.master = known(bits.need(8)?)?;
            }
            for book in &mut class.books[..1 << class.subclass_bits] {
                *book = match bits.need(8)? {
                    0 => None,
                    b => Some(known(b - 1)?),
                };
            }
        }
        let multiplier = bits.need(2)? as usize + 1;
        let range_bits = bits.need(4)?;
        let mut xs = vec![0, 1 << range_bits];
        for &p in &partitions {
            for _ in 0..classes[p as usize].dimensions {
                xs.push(bits.need(range_bits)?);
            }
        }
        if xs.len() > 65 {
            return Err(Error::Damaged);
        }
        let mut order: Vec<u8> = (0..xs.len() as u8).collect();
        order.sort_unstable_by_key(|&i| xs[i as usize]);
        if order
            .windows(2)
            .any(|w| xs[w[0] as usize] == xs[w[1] as usize])
        {
            return Err(Error::Damaged);
        }
        let points = xs.iter().enumerate().map(|(i, &x)| {
            let low = (0..i).filter(|&j| xs[j] < x).max_by_key(|&j| xs[j]);
            let high = (0..i).filter(|&j| xs[j] > x).min_by_key(|&j| xs[j]);
            Point {
                x: x as u16,
                low: low.unwrap_or(0) as u8,
                high: high.unwrap_or(1) as u8,
            }
        });
        Ok(Self {
            points: points.collect(),
            partitions,
            classes,
            multiplier: multiplier as i32,
            range: [256, 128, 86, 64][multiplier - 1],
            order,
        })
    }
    /// §7.2.3 and the first step of §7.2.4.
    fn decode(&self, bits: &mut Bits, books: &[Codebook], curve: &mut Curve) -> Option<bool> {
        if !bits.flag()? {
            return Some(false);
        }
        let mut coded = [0; 65];
        let width = ilog(self.range as u32 - 1);
        coded[0] = bits.read(width)?;
        coded[1] = bits.read(width)?;
        let mut next = coded[2..].iter_mut();
        for &p in &self.partitions {
            let class = &self.classes[p as usize];
            let mut choice = 0;
            if class.subclass_bits > 0 {
                choice = books[class.master as usize].decode(bits)?;
            }
            for y in next.by_ref().take(class.dimensions) {
                let sub = choice & ((1 << class.subclass_bits) - 1);
                choice >>= class.subclass_bits;
                if let Some(book) = class.books[sub as usize] {
                    *y = books[book as usize].decode(bits)?;
                }
            }
        }
        self.find_corners(&coded, curve);
        Some(true)
    }
    fn find_corners(&self, coded: &[u32; 65], curve: &mut Curve) {
        let mut ys = [0; 65];
        let mut used = [false; 65];
        for (i, point) in self.points.iter().enumerate() {
            let value = coded[i] as i32;
            let (low, high) = (point.low as usize, point.high as usize);
            let y = if i < 2 {
                used[i] = true;
                value
            } else {
                let (from, to) = (&self.points[low], &self.points[high]);
                let predicted = point_on_line(from.x, ys[low], to.x, ys[high], point.x);
                if value != 0 {
                    used[low] = true;
                    used[high] = true;
                    used[i] = true;
                }
                unwrap_difference(value, predicted, self.range)
            };
            // VOR-D05. Only a damaged packet gets outside.
            ys[i] = y.clamp(0, self.range - 1);
        }
        curve.count = 0;
        for &i in self.order.iter().filter(|&&i| used[i as usize]) {
            let i = i as usize;
            curve.corners[curve.count] = (self.points[i].x, (ys[i] * self.multiplier) as u8);
            curve.count += 1;
        }
    }
}

/// §9.2.6
fn point_on_line(x0: u16, y0: i32, x1: u16, y1: i32, x: u16) -> i32 {
    let (run, along) = (i32::from(x1) - i32::from(x0), i32::from(x) - i32::from(x0));
    let off = (y1 - y0).abs() * along / run;
    if y1 < y0 { y0 - off } else { y0 + off }
}

/// §7.2.4, step 1: small differences alternate between up and down, large ones only go where there is room.
fn unwrap_difference(value: i32, predicted: i32, range: i32) -> i32 {
    let (above, below) = (range - predicted, predicted);
    if value >= 2 * above.min(below) {
        if above > below {
            value
        } else {
            range - 1 - value
        }
    } else if value % 2 == 1 {
        predicted - (value + 1) / 2
    } else {
        predicted + value / 2
    }
}

/// §7.2.4, step 2, with the multiplication of §4.3.6.
fn apply_corners(corners: &[(u16, u8)], spectrum: &mut [f32]) {
    let mut left = corners[0];
    for &right in &corners[1..] {
        if left.0 as usize >= spectrum.len() {
            return;
        }
        let end = (right.0 as usize).min(spectrum.len());
        apply_line(left, right, &mut spectrum[left.0 as usize..end]);
        left = right;
    }
    if let Some(rest) = spectrum.get_mut(left.0 as usize..) {
        apply_level(left.1, rest);
    }
}

fn apply_level(level: u8, spectrum: &mut [f32]) {
    let level = LEVELS[level as usize];
    for x in spectrum {
        *x *= level;
    }
}

/// §9.2.7. That algorithm draws y0 ± ⌊k · |y1 − y0| / (x1 − x0)⌋. Here y has 40 more bits below the point, and the step
/// is rounded up. After k steps the excess is below k / 2^40. The next integer is at least 1 / (x1 − x0) away,
/// and k (x1 − x0) stays below 2^30, so the result is the same.
fn apply_line(left: (u16, u8), right: (u16, u8), spectrum: &mut [f32]) {
    let (y0, y1) = (u64::from(left.1), u64::from(right.1));
    if y0 == y1 {
        return apply_level(left.1, spectrum);
    }
    let step = (y0.abs_diff(y1) << 40).div_ceil(u64::from(right.0 - left.0));
    let (mut y, step) = if y1 > y0 {
        (y0 << 40, step)
    } else {
        (((y0 + 1) << 40) - 1, step.wrapping_neg())
    };
    for x in spectrum {
        *x *= LEVELS[(y >> 40) as u8 as usize];
        y = y.wrapping_add(step);
    }
}
