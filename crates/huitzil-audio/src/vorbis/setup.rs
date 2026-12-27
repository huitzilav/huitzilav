// SPDX-License-Identifier: MPL-2.0
//! Vorbis I §4.2, the identification and setup headers.
use super::bits::{Bits, ilog};
use super::codebook::Codebook;
use super::floor::Floor;
use super::residue::Residue;
use crate::Error;

/// VOR-D09. The most vector elements that all codebooks of a track together keep in tables (4 MiB).
const TABLE_ELEMENTS: usize = 1 << 20;

pub(super) struct Setup {
    pub channels: usize,
    pub sample_rate: u32,
    /// Both block sizes, the short one first.
    pub blocks: [usize; 2],
    pub books: Vec<Codebook>,
    pub floors: Vec<Floor>,
    pub residues: Vec<Residue>,
    pub mappings: Vec<Mapping>,
    pub modes: Vec<Mode>,
}

pub(super) struct Mapping {
    /// Pairs of a magnitude and an angle channel.
    pub coupling: Vec<(u8, u8)>,
    pub submaps: Vec<Submap>,
    /// The submap of each channel.
    pub mux: Vec<u8>,
}

pub(super) struct Submap {
    pub channels: Vec<u8>,
    pub floor: u8,
    pub residue: u8,
}

pub(super) struct Mode {
    pub long: bool,
    pub mapping: u8,
}

/// VOR-D01. The three headers with their lengths in front (Xiph lacing).
fn split(extradata: &[u8]) -> Result<[&[u8]; 3], Error> {
    let (&2, mut rest) = extradata.split_first().ok_or(Error::Damaged)? else {
        return Err(Error::Damaged);
    };
    let mut sizes = [0; 2];
    for size in &mut sizes {
        loop {
            let (&byte, after) = rest.split_first().ok_or(Error::Damaged)?;
            rest = after;
            *size += byte as usize;
            if byte < 255 {
                break;
            }
        }
    }
    let (first, rest) = rest.split_at_checked(sizes[0]).ok_or(Error::Damaged)?;
    let (second, third) = rest.split_at_checked(sizes[1]).ok_or(Error::Damaged)?;
    Ok([first, second, third])
}

/// §4.2.1
fn body(header: &[u8], kind: u8) -> Result<Bits<'_>, Error> {
    match header.split_at_checked(7) {
        Some((start, rest)) if start[0] == kind && &start[1..] == b"vorbis" => Ok(Bits::new(rest)),
        _ => Err(Error::Damaged),
    }
}

impl Setup {
    pub fn read(extradata: &[u8]) -> Result<Self, Error> {
        // The comments don't matter for decoding, not even damaged ones (§4.2).
        let [identification, _, setup] = split(extradata)?;
        let (channels, sample_rate, blocks) = read_identification(&mut body(identification, 1)?)?;
        let bits = &mut body(setup, 5)?;

        let count = bits.need(8)? + 1;
        let mut room = TABLE_ELEMENTS;
        let books = (0..count)
            .map(|_| Codebook::read(bits, &mut room))
            .collect::<Result<Vec<_>, _>>()?;
        for _ in 0..bits.need(6)? + 1 {
            if bits.need(16)? != 0 {
                return Err(Error::Damaged);
            }
        }
        let count = bits.need(6)? + 1;
        let floors = (0..count)
            .map(|_| Floor::read(bits, &books, blocks))
            .collect::<Result<Vec<_>, _>>()?;
        let count = bits.need(6)? + 1;
        let residues = (0..count)
            .map(|_| Residue::read(bits, &books))
            .collect::<Result<Vec<_>, _>>()?;
        let count = bits.need(6)? + 1;
        let mappings = (0..count)
            .map(|_| Mapping::read(bits, channels, floors.len(), residues.len()))
            .collect::<Result<Vec<_>, _>>()?;
        let count = bits.need(6)? + 1;
        let modes = (0..count)
            .map(|_| Mode::read(bits, mappings.len()))
            .collect::<Result<Vec<_>, _>>()?;
        if !bits.need_flag()? {
            return Err(Error::Damaged);
        }
        Ok(Self {
            channels,
            sample_rate,
            blocks,
            books,
            floors,
            residues,
            mappings,
            modes,
        })
    }
}

/// §4.2.2
fn read_identification(bits: &mut Bits) -> Result<(usize, u32, [usize; 2]), Error> {
    if bits.need(32)? != 0 {
        return Err(Error::Unsupported);
    }
    let channels = bits.need(8)? as usize;
    let sample_rate = bits.need(32)?;
    for _bit_rate in 0..3 {
        bits.need(32)?;
    }
    let (short, long) = (bits.need(4)?, bits.need(4)?);
    let framing = bits.need_flag()?;
    if channels == 0 || sample_rate == 0 || !framing || short < 6 || short > long || long > 13 {
        return Err(Error::Damaged);
    }
    Ok((channels, sample_rate, [1 << short, 1 << long]))
}

impl Mapping {
    fn read(
        bits: &mut Bits,
        channels: usize,
        floors: usize,
        residues: usize,
    ) -> Result<Self, Error> {
        if bits.need(16)? != 0 {
            return Err(Error::Unsupported);
        }
        let submaps = if bits.need_flag()? {
            bits.need(4)? + 1
        } else {
            1
        };
        let mut coupling = Vec::new();
        if bits.need_flag()? {
            let width = ilog(channels as u32 - 1);
            for _ in 0..bits.need(8)? + 1 {
                let (magnitude, angle) = (bits.need(width)?, bits.need(width)?);
                if magnitude == angle || magnitude.max(angle) as usize >= channels {
                    return Err(Error::Damaged);
                }
                coupling.push((magnitude as u8, angle as u8));
            }
        }
        if bits.need(2)? != 0 {
            return Err(Error::Damaged);
        }
        let mut mux = vec![0; channels];
        if submaps > 1 {
            for submap in &mut mux {
                *submap = bits.need(4)? as u8;
                if u32::from(*submap) >= submaps {
                    return Err(Error::Damaged);
                }
            }
        }
        let mut list = Vec::new();
        for i in 0..submaps {
            let _time = bits.need(8)?;
            let (floor, residue) = (bits.need(8)?, bits.need(8)?);
            if floor as usize >= floors || residue as usize >= residues {
                return Err(Error::Damaged);
            }
            let members = (0..channels).filter(|&c| u32::from(mux[c]) == i);
            list.push(Submap {
                channels: members.map(|c| c as u8).collect(),
                floor: floor as u8,
                residue: residue as u8,
            });
        }
        Ok(Self {
            coupling,
            submaps: list,
            mux,
        })
    }
}

impl Mode {
    fn read(bits: &mut Bits, mappings: usize) -> Result<Self, Error> {
        let long = bits.need_flag()?;
        let (window, transform) = (bits.need(16)?, bits.need(16)?);
        let mapping = bits.need(8)?;
        if window != 0 || transform != 0 || mapping as usize >= mappings {
            return Err(Error::Damaged);
        }
        Ok(Self {
            long,
            mapping: mapping as u8,
        })
    }
}
