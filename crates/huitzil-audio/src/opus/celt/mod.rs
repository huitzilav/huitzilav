// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/celt_decoder.c, celt/celt.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2010 Xiph.Org Foundation
// Copyright (c) 2008 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! CELT, the half of Opus for music: an MDCT whose bands are coded as a level and a shape. The shapes are unit vectors made of
//! whole pulses, so a band keeps its energy however few bits it gets.
mod allocation;
mod angle;
mod bands;
mod conceal;
mod energy;
mod lanes;
mod memory;
mod prediction;
mod resolution;
mod shape;
mod synthesis;
mod tables;
#[cfg(test)]
mod tests;
mod transform;

pub(super) use tables::WINDOW;

use super::range::RangeDecoder;
use allocation::{BIT, Frame};
use bands::{LONGEST, Lower, Settings, read_shapes};
use conceal::Loss;
use energy::{History, SILENT, read_coarse, read_fine, read_rest};
use memory::{Memory, Pitch, Pitches};
use shape::Spread;
use std::ops::Range;
use synthesis::{Layout, Spectrum, fill_holes};
use tables::{BANDS, EDGES, RESOLUTION, SHORT, SPREAD_ODDS, TAP_ODDS, TRIM_ODDS};

/// The largest frame that Opus allows, in bytes.
const MOST_BYTES: usize = 1275;

/// A decoder for one or two channels at 48 kHz. All its buffers have a fixed size.
pub(super) struct Celt {
    memory: Vec<Memory>,
    history: History,
    pitches: Pitches,
    loss: Loss,
    /// State of the last filter for each channel.
    emphasis: [f32; 2],
    seed: u32,
    shapes: Box<[f32; 2 * LONGEST]>,
    lower: Box<Lower>,
    spectrum: Box<Spectrum>,
}

impl Celt {
    /// For 1 or 2 output channels.
    pub fn new(channels: usize) -> Self {
        Self {
            memory: (0..channels.clamp(1, 2)).map(|_| Memory::new()).collect(),
            history: History::new(),
            pitches: Pitches {
                old: Pitch::NONE,
                now: Pitch::NONE,
            },
            loss: Loss::new(),
            emphasis: [0.; 2],
            seed: 0,
            shapes: Box::new([0.; 2 * LONGEST]),
            lower: Box::new(Lower::new()),
            spectrum: Box::new(Spectrum::new()),
        }
    }

    /// Forgets all frames so far.
    pub fn reset(&mut self) {
        for memory in &mut self.memory {
            memory.0.fill(0.);
        }
        self.history = History::new();
        self.pitches.old = Pitch::NONE;
        self.pitches.now = Pitch::NONE;
        self.loss = Loss::new();
        self.emphasis = [0.; 2];
        self.seed = 0;
    }

    /// Decodes one frame of `size` samples per channel (120, 240, 480 or 960), interleaved at 48,000 Hz, full scale 1.
    ///
    /// Without `range` it makes up a lost frame, also if there is no more than one byte. `bands` should then be those of the
    /// last frame. Otherwise they start at 17 in hybrid frames and at 0 in all others, and end at 13, 17, 19 or 21.
    /// `coded_channels` is what the packet says. With `add` the samples are added to what is in `out`.
    ///
    /// Returns `None` for damaged data. `out` then has samples nevertheless, and the next frame can be decoded.
    pub fn decode(
        &mut self,
        range: Option<&mut RangeDecoder>,
        bands: Range<usize>,
        coded_channels: usize,
        size: usize,
        add: bool,
        out: &mut [f32],
    ) -> Option<()> {
        let log = (0..4).find(|log| SHORT << log == size)?;
        let out = out.get_mut(..size * self.memory.len())?;
        if bands.is_empty() || bands.end > BANDS || !(1..=2).contains(&coded_channels) {
            return None;
        }
        let range = range.filter(|range| range.len() > 1);
        let fine = match range {
            Some(range) if range.len() > MOST_BYTES => return None,
            Some(range) => {
                self.decode_frame(range, bands, coded_channels, log);
                range.tell() <= 8 * range.len() as i32
            }
            None => {
                self.conceal(bands, log);
                true
            }
        };
        memory::write(&self.memory, &mut self.emphasis, size, add, out);
        fine.then_some(())
    }

    fn decode_frame(
        &mut self,
        range: &mut RangeDecoder,
        bands: Range<usize>,
        channels: usize,
        log: usize,
    ) {
        self.loss.found();
        let [left, right] = &mut self.history.now;
        if channels == 1 {
            for (left, right) in left.iter_mut().zip(right) {
                *left = left.max(*right);
            }
        }
        let header = Header::read(range, bands.start, log);
        let missing = self.loss.duration;
        if !header.intra && missing != 0 {
            let missing = (missing >> log).min(10);
            self.history.play_safe(bands.clone(), missing, log);
        }
        let layout = Layout {
            bands,
            coded_channels: channels,
            log,
            transient: header.transient,
        };
        self.read_bands(range, &layout, header.intra);
        self.finish_frame(&layout, &header);
        self.seed = range.range();
    }

    /// Reads the levels and shapes of all bands.
    fn read_bands(&mut self, range: &mut RangeDecoder, layout: &Layout, intra: bool) {
        let &Layout { log, transient, .. } = layout;
        let channels = layout.coded_channels;
        let bands = || layout.bands.clone();
        let total = 8 * range.len() as i32;
        let now = &mut self.history.now;
        read_coarse(range, now, bands(), channels, log, intra);
        let resolution = read_resolution(range, bands(), transient, log);
        let spread = read_spread(range);
        let frame = Frame {
            bands: bands(),
            channels,
            log,
        };
        let caps = frame.caps();
        let (extra, left) = read_extra(range, &frame, &caps);
        let trim = if range.tell_eighths() + 6 * BIT <= left {
            range.symbol(&TRIM_ODDS, 7) as i32
        } else {
            5
        };
        let mut left = total * BIT - range.tell_eighths() - 1;
        let may_fill = transient && log >= 2 && left >= (log as i32 + 2) * BIT;
        let for_fill = if may_fill { BIT } else { 0 };
        left -= for_fill;
        let allocation = frame.allocate(range, &extra, &caps, trim, left);
        read_fine(range, now, bands(), channels, &allocation.fine);

        let settings = Settings {
            bands: bands(),
            log,
            transient,
            spread,
            resolution: &resolution,
            allocation: &allocation,
            total: total * BIT - for_fill,
            mono_out: self.memory.len() == 1,
        };
        let size = SHORT << log;
        let (x, y) = self.shapes.split_at_mut(size);
        let (lower, seed) = (&mut self.lower, &mut self.seed);
        let filled = read_shapes(range, &settings, [x, y], channels, lower, seed);
        let fill = may_fill && range.plain_bits(1) != 0;
        read_rest(range, now, bands(), channels, &allocation);
        if fill {
            let shapes = &mut self.shapes[..channels * size];
            let bits = &allocation.shape;
            fill_holes(shapes, layout, &filled, &self.history, bits, self.seed);
        }
    }

    /// Makes samples of the bands, at the end of the memory.
    fn finish_frame(&mut self, layout: &Layout, header: &Header) {
        let size = SHORT << layout.log;
        let channels = layout.coded_channels;
        if header.silence {
            self.history.now[..channels].fill([SILENT; BANDS]);
        }
        for memory in &mut self.memory {
            memory.advance(size);
        }
        if self.loss.plain_overlap {
            self.pitches.prepare_overlap(&mut self.memory, size);
        }
        self.spectrum.synthesise(
            &mut self.memory,
            &self.shapes[..channels * size],
            &self.history.now,
            layout,
            header.silence,
        );
        self.pitches.filter(&mut self.memory, size, header.pitch);
        if channels == 1 {
            self.history.now[1] = self.history.now[0];
        }
        let blocks = self.loss.duration + (1 << layout.log);
        self.history
            .finish(layout.bands.clone(), layout.transient, blocks);
        self.loss.over();
    }
}

/// The start of a frame.
struct Header {
    silence: bool,
    pitch: Pitch,
    /// Short blocks instead of a long one.
    transient: bool,
    /// The levels don't depend on the last frame.
    intra: bool,
}
impl Header {
    fn read(range: &mut RangeDecoder, first_band: usize, log: usize) -> Self {
        let total = 8 * range.len() as i32;
        let silence = read_silence(range);
        let pitch = if first_band == 0 && range.tell() + 16 <= total {
            read_pitch(range)
        } else {
            Pitch::NONE
        };
        let transient = log > 0 && range.tell() + 3 <= total && range.bit(3);
        let intra = range.tell() + 3 <= total && range.bit(3);
        Self {
            silence,
            pitch,
            transient,
            intra,
        }
    }
}

fn read_spread(range: &mut RangeDecoder) -> Spread {
    if range.tell() + 4 > 8 * range.len() as i32 {
        return Spread::Normal;
    }
    match range.symbol(&SPREAD_ODDS, 5) {
        0 => Spread::None,
        1 => Spread::Light,
        2 => Spread::Normal,
        _ => Spread::Aggressive,
    }
}

/// A frame without any sound is marked by its first bit, or by having no bits left. Then all bits count as read.
fn read_silence(range: &mut RangeDecoder) -> bool {
    let silence = match range.tell() {
        used if used >= 8 * range.len() as i32 => true,
        1 => range.bit(15),
        _ => false,
    };
    if silence {
        range.finish();
    }
    silence
}

fn read_pitch(range: &mut RangeDecoder) -> Pitch {
    if !range.bit(1) {
        return Pitch::NONE;
    }
    let octave = range.number(6);
    let period = (16 << octave) + range.plain_bits(4 + octave) - 1;
    let gain = range.plain_bits(3) + 1;
    let taps = if range.tell() + 2 <= 8 * range.len() as i32 {
        range.symbol(&TAP_ODDS, 2)
    } else {
        0
    };
    Pitch {
        period: period as usize,
        gain: 0.09375 * gain as f32,
        taps,
    }
}

/// Reads for each band how its resolution in time and frequency changes.
fn read_resolution(
    range: &mut RangeDecoder,
    bands: Range<usize>,
    transient: bool,
    log: usize,
) -> [i8; BANDS] {
    let mut total = 8 * range.len() as i32;
    let (first, next) = if transient { (2, 4) } else { (4, 5) };
    let choice = log > 0 && range.tell() + (first as i32) < total;
    total -= i32::from(choice);
    let mut odds = first;
    let (mut now, mut any) = (0, 0);
    let mut out = [0; BANDS];
    for out in &mut out[bands.clone()] {
        if range.tell() + odds as i32 <= total {
            now ^= usize::from(range.bit(odds));
            any |= now;
        }
        *out = now as i8;
        odds = next;
    }
    let row = &RESOLUTION[log][4 * usize::from(transient)..][..4];
    let second = choice && row[any] != row[2 + any] && range.bit(1);
    for out in &mut out[bands] {
        *out = row[2 * usize::from(second) + *out as usize];
    }
    out
}

/// Reads which bands get more bits than usual, in eighths. Also returns the eighths of bits left for everything else,
/// counted from the start of the frame.
fn read_extra(range: &mut RangeDecoder, frame: &Frame, caps: &[i32; BANDS]) -> ([i32; BANDS], i32) {
    let mut left = 8 * range.len() as i32 * BIT;
    let mut first = 6;
    let mut extra = [0; BANDS];
    for i in frame.bands.clone() {
        let numbers = ((frame.channels * (EDGES[i + 1] - EDGES[i])) << frame.log) as i32;
        // 6 bits, but at most 1 and at least 1/8 for each coefficient.
        let step = (numbers * BIT).min(numbers.max(6 * BIT));
        let mut odds = first;
        while range.tell_eighths() + odds * BIT < left && extra[i] < caps[i] {
            if !range.bit(odds as u32) {
                break;
            }
            extra[i] += step;
            left -= step;
            odds = 1;
        }
        if extra[i] > 0 {
            first = (first - 1).max(2);
        }
    }
    (extra, left)
}
