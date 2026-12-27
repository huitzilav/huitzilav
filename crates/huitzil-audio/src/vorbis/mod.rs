// SPDX-License-Identifier: MPL-2.0
//! Vorbis, written from the Vorbis I specification of Xiph.Org (4 July 2020) alone. A § in this module is a section of it.
mod bits;
mod codebook;
mod floor;
mod four;
mod levels;
mod overlap;
mod residue;
mod setup;
#[cfg(test)]
mod tests;
mod transform;

use crate::{AudioFormat, Codec, Decoder, Error};
use bits::{Bits, ilog};
use floor::Curve;
use huitzil_core::{CodecId, Track};
use residue::Scratch;
use setup::{Mapping, Setup};
use transform::Transform;

/// VOR-D08. Louder values than this can only come from damage. Below it no sum in the decoder overflows.
const LOUDEST: f32 = 1e30;

pub(super) struct Vorbis;
impl Codec for Vorbis {
    fn name(&self) -> &str {
        "vorbis"
    }
    fn supports(&self, track: &Track) -> bool {
        track.codec.codec == CodecId::Vorbis
    }
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error> {
        if !self.supports(track) {
            return Err(Error::Unsupported);
        }
        Ok(Box::new(VorbisDecoder::new(&track.codec.extradata)?))
    }
}

struct VorbisDecoder {
    setup: Setup,
    format: AudioFormat,
    /// VOR-D02. The Vorbis channel at each place in WAVE order.
    order: Vec<u8>,
    transforms: [Transform; 2],
    slopes: [Vec<f32>; 2],
    /// The spectrum and then the finished samples of each channel, `width` elements per channel.
    rows: Vec<f32>,
    width: usize,
    /// What the transform gives for one channel.
    time: Vec<f32>,
    /// The part of the last block that the next one overlaps, `width / 2` elements per channel.
    tails: Vec<f32>,
    before: Option<Before>,
    curves: Vec<Curve>,
    /// Per channel, whether the floor is in use.
    used: Vec<bool>,
    /// Per channel, whether there is a residue to decode.
    wanted: Vec<bool>,
    /// Per channel, how many elements at the start of the spectrum can be other than zero.
    filled: Vec<usize>,
    scratch: Scratch,
}

/// The block that came before.
struct Before {
    long: bool,
    long_slope: bool,
}

struct Header {
    mapping: usize,
    long: bool,
    slope_before: bool,
    slope_after: bool,
}

impl VorbisDecoder {
    fn new(extradata: &[u8]) -> Result<Self, Error> {
        let setup = Setup::read(extradata)?;
        let channels = setup.channels;
        let width = setup.blocks[1] / 2;
        // §4.3.9
        let order: &[u8] = match channels {
            3 => &[0, 2, 1],
            5 => &[0, 2, 1, 3, 4],
            6 => &[0, 2, 1, 5, 3, 4],
            7 => &[0, 2, 1, 6, 5, 3, 4],
            8 => &[0, 2, 1, 7, 5, 6, 3, 4],
            n => &(0..n).map(|c| c as u8).collect::<Vec<_>>(),
        };
        Ok(Self {
            format: AudioFormat::new(setup.sample_rate, channels as u16),
            order: order.to_vec(),
            transforms: setup.blocks.map(|block| Transform::new(block / 2)),
            slopes: setup.blocks.map(|block| overlap::slope(block / 2)),
            rows: zeros(channels * width)?,
            width,
            time: zeros(width)?,
            tails: zeros(channels * width / 2)?,
            before: None,
            curves: vec![Curve::EMPTY; channels],
            used: vec![false; channels],
            wanted: vec![false; channels],
            filled: vec![0; channels],
            scratch: Scratch::default(),
            setup,
        })
    }

    /// §4.3.1
    fn read_header(&self, bits: &mut Bits) -> Option<Header> {
        if bits.flag()? {
            return None;
        }
        let number = bits.read(ilog(self.setup.modes.len() as u32 - 1))?;
        let mode = self.setup.modes.get(number as usize)?;
        Some(Header {
            mapping: mode.mapping.into(),
            long: mode.long,
            slope_before: mode.long && bits.flag()?,
            slope_after: mode.long && bits.flag()?,
        })
    }

    /// §4.3.2 to §4.3.6. Leaves a spectrum in the row of each channel that is in use.
    fn read_spectrum(&mut self, bits: &mut Bits, header: &Header) -> Result<(), Error> {
        let setup = &self.setup;
        let mapping = &setup.mappings[header.mapping];
        let n = setup.blocks[usize::from(header.long)] / 2;
        let floor =
            |c: usize| &setup.floors[mapping.submaps[mapping.mux[c] as usize].floor as usize];
        for (c, curve) in self.curves.iter_mut().enumerate() {
            match floor(c).decode(bits, &setup.books, curve)? {
                Some(used) => self.used[c] = used,
                None => {
                    // VOR-D06. A packet that ends in the floors is silent.
                    self.used.fill(false);
                    return Ok(());
                }
            }
        }
        // §4.3.3
        self.wanted.copy_from_slice(&self.used);
        for &(m, a) in &mapping.coupling {
            let either = self.wanted[m as usize] || self.wanted[a as usize];
            self.wanted[m as usize] = either;
            self.wanted[a as usize] = either;
        }
        for row in self.rows.chunks_exact_mut(self.width) {
            row[..n].fill(0.);
        }
        for submap in &mapping.submaps {
            let filled = setup.residues[submap.residue as usize].decode(
                bits,
                &setup.books,
                &submap.channels,
                &self.wanted,
                &mut self.rows,
                self.width,
                n,
                &mut self.scratch,
            );
            for &c in &submap.channels {
                self.filled[c as usize] = filled;
            }
        }
        uncouple_all(
            mapping,
            &self.wanted,
            &mut self.filled,
            &mut self.rows,
            self.width,
        );
        for (c, row) in self.rows.chunks_exact_mut(self.width).enumerate() {
            if self.used[c] {
                let row = &mut row[..self.filled[c]];
                floor(c).apply(&self.curves[c], header.long.into(), row);
            }
        }
        Ok(())
    }

    /// §4.3.7 and §4.3.8. Leaves the finished samples in the rows and returns how many there are per channel.
    fn synthesize(&mut self, header: &Header) -> Result<usize, Error> {
        let size = usize::from(header.long);
        let n = self.setup.blocks[size] / 2;
        let time = &mut self.time[..n];
        let half_before = self
            .before
            .as_ref()
            .map(|b| self.setup.blocks[usize::from(b.long)] / 4);
        // VOR-D07. If the two packets don't agree, the short slope fits both.
        let long_slope = header.slope_before && self.before.as_ref().is_some_and(|b| b.long_slope);
        let slope = &self.slopes[usize::from(long_slope)];
        let count = half_before.map_or(0, |b| b + n / 2);
        let tails = self.tails.chunks_exact_mut(self.width / 2);
        for ((row, tail), used) in self
            .rows
            .chunks_exact_mut(self.width)
            .zip(tails)
            .zip(&self.used)
        {
            if *used {
                self.transforms[size].run(&row[..n], time);
                if !all_sane(time) {
                    return Err(Error::Damaged);
                }
            } else {
                time.fill(0.);
            }
            if let Some(half) = half_before {
                overlap::overlap(&tail[..half], time, slope, &mut row[..count]);
            }
            tail[..n / 2].copy_from_slice(&time[..n / 2]);
        }
        Ok(count)
    }
}

impl Decoder for VorbisDecoder {
    fn reset(&mut self) {
        self.before = None;
    }
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        out.clear();
        let mut bits = Bits::new(data);
        let header = self.read_header(&mut bits).ok_or(Error::Damaged)?;
        let result = self
            .read_spectrum(&mut bits, &header)
            .and_then(|()| self.synthesize(&header));
        self.before = Some(Before {
            long: header.long,
            long_slope: header.slope_after,
        });
        if result.is_err() {
            // VOR-D08. The next packet overlaps with silence, so that its samples stay in their place.
            self.tails.fill(0.);
        }
        let count = result?;
        let channels = self.setup.channels;
        out.try_reserve_exact(count * channels)
            .map_err(|_| Error::Allocation)?;
        out.resize(count * channels, 0.);
        overlap::interleave(&self.rows, self.width, &self.order, out);
        Ok(self.format)
    }
}

fn zeros(n: usize) -> Result<Vec<f32>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::Allocation)?;
    v.resize(n, 0.);
    Ok(v)
}

/// False for NaN too.
fn all_sane(x: &[f32]) -> bool {
    x.chunks(64)
        .all(|part| part.iter().fold(true, |ok, v| ok & (v.abs() < LOUDEST)))
}

/// §4.3.5
fn uncouple_all(
    mapping: &Mapping,
    wanted: &[bool],
    filled: &mut [usize],
    rows: &mut [f32],
    width: usize,
) {
    for &(m, a) in mapping.coupling.iter().rev() {
        let (m, a) = (m as usize, a as usize);
        if !wanted[m] {
            continue;
        }
        let n = filled[m].max(filled[a]);
        filled[m] = n;
        filled[a] = n;
        let (first, second) = rows.split_at_mut(m.max(a) * width);
        let (low, high) = (&mut first[m.min(a) * width..][..n], &mut second[..n]);
        if m < a {
            uncouple(low, high);
        } else {
            uncouple(high, low);
        }
    }
}

fn uncouple(magnitude: &mut [f32], angle: &mut [f32]) {
    for (m, a) in magnitude.iter_mut().zip(angle) {
        let signed = if *m > 0. { *a } else { -*a };
        let (up, down) = if *a > 0. { (0., signed) } else { (signed, 0.) };
        *a = *m - down;
        *m += up;
    }
}
