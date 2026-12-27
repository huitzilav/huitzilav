// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/dec_API.c, silk/control.h, silk/API.h).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! SILK, the half of Opus for speech: linear prediction at 8, 12 or 16 kHz.
//!
//! All of it is integer arithmetic, and the samples are the same as those of libopus.
mod books;
mod channel;
mod comfort;
mod conceal;
mod filter;
mod indices;
mod math;
mod pulses;
mod spectrum;
mod stereo;
mod synthesis;
mod tables;
#[cfg(test)]
mod tests;
mod upsample;

use super::range::RangeDecoder;
use channel::{Channel, LONGEST, Shape};
use indices::Coding;
use stereo::{Stereo, Weights};
use upsample::Upsampler;

/// What the packet header says about its SILK part.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::opus) struct Settings {
    /// 8000, 12000 or 16000.
    pub rate: u32,
    /// 1 or 2.
    pub coded_channels: usize,
    /// 10, 20, 40 or 60.
    pub milliseconds: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::opus) enum Kind {
    Normal,
    /// Decode the redundant copy of the frame before, which this packet may carry. What has no copy is made up.
    Redundant,
    Lost,
}

/// A frame with the two samples before it in front.
type Frame = [i16; 2 + LONGEST];

pub(in crate::opus) struct Silk {
    channels: usize,
    coded_channels: usize,
    middle: Channel,
    side: Channel,
    upsamplers: [Upsampler; 2],
    stereo: Stereo,
    /// The last frame had no side channel.
    mid_only: bool,
    /// Of the current packet, with the number of its frames that are done.
    settings: Option<Settings>,
    done: usize,
}

impl Silk {
    /// For 1 or 2 output channels.
    pub fn new(channels: usize) -> Self {
        debug_assert!(channels == 1 || channels == 2);
        Self {
            channels,
            coded_channels: 0,
            middle: Channel::new(),
            side: Channel::new(),
            upsamplers: Default::default(),
            stereo: Stereo::default(),
            mid_only: false,
            settings: None,
            done: 0,
        }
    }

    pub fn reset(&mut self) {
        // Whether the last packet was stereo stays, as in libopus.
        *self = Self {
            coded_channels: self.coded_channels,
            ..Self::new(self.channels)
        };
    }

    /// Decodes the next frame of the packet: 10 or 20 ms, interleaved at 48,000 Hz into `out`. `first` with the first one
    /// of a packet.
    ///
    /// Returns the number of samples per channel, or `None` if there is no such frame or `out` is too short. Any data
    /// gives some sound, so damage only shows in [`RangeDecoder::tell`]. `Lost` doesn't read from `range`.
    pub fn decode(
        &mut self,
        range: &mut RangeDecoder,
        settings: &Settings,
        kind: Kind,
        first: bool,
        out: &mut [f32],
    ) -> Option<usize> {
        let (shape, frames) = frames(settings)?;
        let samples = 240 * shape.parts;
        let out = out.get_mut(..samples * self.channels)?;
        let first = first || self.done == 0;
        if !first && (self.settings != Some(*settings) || self.done >= frames) {
            return None;
        }
        let was_stereo = self.coded_channels == 2;
        let same_rate = shape.khz == self.middle.shape.khz;
        if first {
            self.start(settings, shape);
            if kind != Kind::Lost {
                self.read_header(range, frames, kind == Kind::Normal);
            }
        }
        let mut weights = self.stereo.weights;
        let mut mid_only = false;
        let stereo = settings.coded_channels == 2;
        if stereo {
            let side_coded = match kind {
                Kind::Normal => Some(self.side.flags.active[self.done]),
                Kind::Redundant if self.middle.flags.redundant[self.done] => {
                    Some(self.side.flags.redundant[self.done])
                }
                _ => None,
            };
            if let Some(side_coded) = side_coded {
                weights = stereo::read_weights(range);
                mid_only = !side_coded && stereo::read_mid_only(range);
            }
            if self.mid_only && !mid_only {
                self.side.forget();
            }
        }
        let mut frame: [Frame; 2] = [[0; 2 + LONGEST]; 2];
        let [middle, side] = &mut frame;
        let (middle, side) = (
            &mut middle[..2 + shape.frame()],
            &mut side[..2 + shape.frame()],
        );
        self.decode_channels(range, kind, stereo, mid_only, middle, side);
        self.done += 1;
        if stereo && self.channels == 2 {
            self.stereo.separate(weights, shape.khz, middle, side);
        } else {
            self.stereo.join_middle(middle);
        }
        self.write(middle, side, stereo, was_stereo && same_rate, out);
        if kind == Kind::Lost {
            // The next gain may be much lower than the last one.
            self.middle.last_gain = 10;
            if stereo {
                self.side.last_gain = 10;
            }
        } else {
            self.mid_only = mid_only;
        }
        Some(samples)
    }

    /// Prepares for a packet.
    fn start(&mut self, settings: &Settings, shape: Shape) {
        self.settings = Some(*settings);
        self.done = 0;
        let joins = settings.coded_channels > self.coded_channels;
        if joins {
            self.side = Channel::new();
        }
        if self.middle.set_shape(shape) {
            self.upsamplers[0] = Upsampler::new(shape.khz);
        }
        if settings.coded_channels == 2 {
            if self.side.set_shape(shape) {
                self.upsamplers[1] = Upsampler::new(shape.khz);
            }
            if joins && self.channels == 2 {
                self.stereo.weights = Weights::default();
                self.stereo.side = [0; 2];
                self.upsamplers[1] = self.upsamplers[0].clone();
            }
        }
        self.coded_channels = settings.coded_channels;
    }

    /// Reads which frames have voice and which have a redundant copy, and goes past the copies if they aren't wanted.
    fn read_header(&mut self, range: &mut RangeDecoder, frames: usize, skip: bool) {
        let mut channels = [&mut self.middle, &mut self.side];
        let channels = &mut channels[..self.coded_channels];
        let mut any = [false; 2];
        for (channel, any) in channels.iter_mut().zip(&mut any) {
            for active in &mut channel.flags.active[..frames] {
                *active = range.bit(1);
            }
            *any = range.bit(1);
        }
        for (channel, any) in channels.iter_mut().zip(any) {
            let which = match (any, frames) {
                (false, _) => 0,
                (true, 1) => 1,
                (true, 2) => 1 + range.symbol(&tables::REDUNDANT_OF_2, 8),
                (true, _) => 1 + range.symbol(&tables::REDUNDANT_OF_3, 8),
            };
            channel.flags.redundant = [0, 1, 2].map(|i| which >> i & 1 == 1);
        }
        if !skip {
            return;
        }
        for i in 0..frames {
            if let [middle, side] = &channels[..]
                && middle.flags.redundant[i]
            {
                stereo::read_weights(range);
                if !side.flags.redundant[i] {
                    stereo::read_mid_only(range);
                }
            }
            for channel in channels.iter_mut().filter(|c| c.flags.redundant[i]) {
                let coding = after_redundant(channel, i);
                channel.skip(range, coding);
            }
        }
    }

    fn decode_channels(
        &mut self,
        range: &mut RangeDecoder,
        kind: Kind,
        stereo: bool,
        mid_only: bool,
        middle: &mut [i16],
        side: &mut [i16],
    ) {
        let i = self.done;
        let has_side = match kind {
            Kind::Normal => !mid_only,
            Kind::Redundant => !self.mid_only || self.side.flags.redundant[i],
            Kind::Lost => !self.mid_only,
        };
        let coding = |channel: &Channel, is_side: bool| match kind {
            _ if i == 0 => Coding::Independent,
            Kind::Redundant => after_redundant(channel, i),
            _ if is_side && self.mid_only => Coding::Unscaled,
            _ => Coding::Conditional,
        };
        let mut run = |channel: &mut Channel, coding: Coding, out: &mut [i16]| match kind {
            Kind::Normal => channel.decode(range, channel.flags.active[i], coding, out),
            Kind::Redundant if channel.flags.redundant[i] => {
                channel.decode(range, true, coding, out)
            }
            _ => channel.conceal(out),
        };
        let how = coding(&self.middle, false);
        run(&mut self.middle, how, &mut middle[2..]);
        if stereo && has_side {
            let how = coding(&self.side, true);
            run(&mut self.side, how, &mut side[2..]);
        }
    }

    /// Goes to 48 kHz and to the output channels. `collapsed` if the packet before was still stereo.
    fn write(
        &mut self,
        left: &[i16],
        right: &[i16],
        stereo: bool,
        collapsed: bool,
        out: &mut [f32],
    ) {
        const LONGEST_OUT: usize = 960;
        let mut buffer = [0i16; LONGEST_OUT];
        let buffer = &mut buffer[..out.len() / self.channels];
        // The newest sample waits, because the right channel is only finished up to the one before.
        let ready = 1..left.len() - 1;
        self.upsamplers[0].run(&left[ready.clone()], buffer);
        let float = |x: i16| f32::from(x) * (1. / 32768.);
        if self.channels == 1 {
            for (out, &x) in out.iter_mut().zip(&*buffer) {
                *out = float(x);
            }
            return;
        }
        for (out, &x) in out.as_chunks_mut::<2>().0.iter_mut().zip(&*buffer) {
            out.fill(float(x));
        }
        if stereo || collapsed {
            // Without a second channel the right one still ends on its own filter.
            let input = if stereo { right } else { left };
            self.upsamplers[1].run(&input[ready], buffer);
            for (out, &x) in out.as_chunks_mut::<2>().0.iter_mut().zip(&*buffer) {
                out[1] = float(x);
            }
        }
    }
}

/// How the redundant copy of frame `i` is coded.
fn after_redundant(channel: &Channel, i: usize) -> Coding {
    if i > 0 && channel.flags.redundant[i - 1] {
        Coding::Conditional
    } else {
        Coding::Independent
    }
}

/// The shape and number of the frames in a packet.
fn frames(settings: &Settings) -> Option<(Shape, usize)> {
    let khz = match settings.rate {
        8000 => 8,
        12000 => 12,
        16000 => 16,
        _ => return None,
    };
    let (parts, frames) = match settings.milliseconds {
        10 => (2, 1),
        20 => (4, 1),
        40 => (4, 2),
        60 => (4, 3),
        _ => return None,
    };
    matches!(settings.coded_channels, 1 | 2).then_some((Shape { khz, parts }, frames))
}
