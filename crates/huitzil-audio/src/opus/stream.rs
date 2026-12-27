// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (src/opus_decoder.c).
// Copyright (c) 2010 Xiph.Org Foundation, Skype Limited
// Copyright (c) 2024 Arm Limited
// Written by Jean-Marc Valin and Koen Vos
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! One stream of one or two channels: runs SILK, CELT or both, and hides the change from one to the other.
use super::celt::{Celt, WINDOW};
use super::packet::{Kind, Mode, Packet};
use super::range::RangeDecoder;
use super::silk::{Settings, Silk};

/// Samples per channel in 20, 10, 5 and 2.5 ms.
const MS20: usize = 960;
const MS10: usize = 480;
const MS5: usize = 240;
const MS2_5: usize = 120;
/// The first band that hybrid frames leave to CELT.
const HYBRID_START: usize = 17;

pub(super) struct Stream {
    channels: usize,
    silk: Silk,
    celt: Celt,
    /// How the last frame was coded.
    before: Option<Mode>,
    /// The last frame ended with 5 ms of CELT, to get it going for the next one.
    celt_is_ready: bool,
    /// Of the last frame with SILK.
    speech: Settings,
    /// The end of the CELT bands of the last frame.
    bands: usize,
}

/// 5 ms of CELT that a packet carries besides its frame if the mode changes.
struct Extra<'a> {
    data: &'a [u8],
    /// The change was just before this frame. Otherwise it comes right after.
    at_start: bool,
}
impl<'a> Extra<'a> {
    /// Looks behind the SILK part of a frame. `range` then ends where the extra part starts.
    fn read(range: &mut RangeDecoder, data: &'a [u8], mode: Mode) -> Option<Self> {
        let hybrid = mode == Mode::Hybrid;
        let least = if hybrid { 37 } else { 17 };
        if range.tell() + least > 8 * data.len() as i32 || hybrid && !range.bit(12) {
            return None;
        }
        let at_start = range.bit(1);
        let size = if hybrid {
            range.number(256) as usize + 2
        } else {
            data.len() - (range.tell() as usize).div_ceil(8)
        };
        match data.len().checked_sub(size) {
            Some(start) if range.tell() <= 8 * start as i32 => {
                range.shorten(size);
                Some(Self {
                    data: &data[start..],
                    at_start,
                })
            }
            _ => {
                // Damaged. Nothing is left for CELT either.
                range.shorten(data.len());
                None
            }
        }
    }
}

impl Stream {
    pub fn new(channels: usize) -> Self {
        Self {
            channels,
            silk: Silk::new(channels),
            celt: Celt::new(channels),
            before: None,
            celt_is_ready: false,
            speech: Settings {
                rate: 16000,
                coded_channels: channels,
                milliseconds: 20,
            },
            bands: 21,
        }
    }

    pub fn reset(&mut self) {
        self.silk.reset();
        self.celt.reset();
        self.before = None;
        self.celt_is_ready = false;
    }

    /// Fills `out`, which holds as many samples as the packet has. `None` if the packet is damaged.
    pub fn decode(&mut self, packet: &Packet, out: &mut [f32]) -> Option<()> {
        let size = packet.kind.size * self.channels;
        for (data, out) in packet.frames().zip(out.chunks_exact_mut(size)) {
            if data.len() > 1 {
                self.decode_frame(&packet.kind, data, out)?;
            } else {
                // The encoder leaves frames out if there is hardly any sound.
                self.conceal(out);
            }
        }
        Some(())
    }

    fn decode_frame(&mut self, kind: &Kind, data: &[u8], out: &mut [f32]) -> Option<()> {
        let mode = kind.mode;
        let mut range = RangeDecoder::new(data);
        let short = MS5 * self.channels;
        let mut old = [0.; 2 * MS5];
        let old = &mut old[..short.min(out.len())];
        let mut extra_sound = [0.; 2 * MS5];
        let extra_sound = &mut extra_sound[..short];

        // Without an extra part, the old mode goes on for 5 ms and fades out.
        let mut fades = match self.before {
            None => false,
            Some(Mode::Celt) => mode != Mode::Celt,
            Some(_) => mode == Mode::Celt && !self.celt_is_ready,
        };
        let mut extra = None;
        if mode == Mode::Celt {
            if fades {
                self.conceal(old);
            }
        } else {
            self.decode_speech(&mut range, kind, out);
            extra = Extra::read(&mut range, data, mode);
            fades &= extra.is_none();
            if fades {
                self.conceal(old);
            }
        }

        self.bands = kind.bands;
        if let Some(extra) = extra.as_ref().filter(|e| e.at_start) {
            self.decode_extra(extra, kind, extra_sound);
        }
        let result = self.decode_music(&mut range, kind, extra.as_ref(), out);
        match &extra {
            Some(extra) if !extra.at_start => {
                self.celt.reset();
                self.decode_extra(extra, kind, extra_sound);
                let end = out.len() - short / 2;
                self.fade(&mut out[end..], |i, new, w| {
                    w * extra_sound[short / 2 + i] + (1. - w) * new
                });
            }
            // If the packet before was lost, CELT was not ready for this.
            Some(_) if !matches!(self.before, Some(Mode::Silk(_))) || self.celt_is_ready => {
                self.fade_in(extra_sound, out);
            }
            _ => {}
        }
        if fades {
            self.fade_in(old, out);
        }
        self.before = Some(mode);
        self.celt_is_ready = extra.is_some_and(|e| !e.at_start);
        result
    }

    /// The SILK part of a frame.
    fn decode_speech(&mut self, range: &mut RangeDecoder, kind: &Kind, out: &mut [f32]) {
        if self.before == Some(Mode::Celt) {
            self.silk.reset();
        }
        self.speech = Settings {
            rate: match kind.mode {
                Mode::Silk(rate) => rate,
                _ => 16000,
            },
            coded_channels: kind.channels,
            milliseconds: kind.size / 48,
        };
        for (i, out) in out.chunks_mut(MS20 * self.channels).enumerate() {
            let done = self.silk.decode(Some(range), &self.speech, i == 0, out);
            debug_assert_eq!(done, Some(out.len() / self.channels));
        }
    }

    /// The CELT part of a frame. `None` if it is damaged.
    fn decode_music(
        &mut self,
        range: &mut RangeDecoder,
        kind: &Kind,
        extra: Option<&Extra>,
        out: &mut [f32],
    ) -> Option<()> {
        let (bands, channels) = (kind.bands, kind.channels);
        let start = match kind.mode {
            Mode::Silk(_) => {
                let went_on = self.celt_is_ready && extra.is_some_and(|e| e.at_start);
                if self.before == Some(Mode::Hybrid) && !went_on {
                    // An empty frame lets the upper bands fade out.
                    let empty = &mut RangeDecoder::new(&[0xff, 0xff]);
                    self.celt
                        .decode(Some(empty), 0..bands, channels, MS2_5, true, out);
                }
                return Some(());
            }
            Mode::Hybrid => HYBRID_START,
            Mode::Celt => 0,
        };
        if self.before.is_some_and(|before| before != kind.mode) && !self.celt_is_ready {
            self.celt.reset();
        }
        let add = kind.mode == Mode::Hybrid;
        self.celt
            .decode(Some(range), start..bands, channels, kind.size, add, out)
    }

    fn decode_extra(&mut self, extra: &Extra, kind: &Kind, out: &mut [f32]) {
        let range = &mut RangeDecoder::new(extra.data);
        // Damage here is no reason to drop the frame.
        self.celt
            .decode(Some(range), 0..kind.bands, kind.channels, MS5, false, out);
    }

    /// Goes on with the sound of the last frame.
    fn conceal(&mut self, out: &mut [f32]) {
        let Some(before) = self.before else {
            out.fill(0.);
            return;
        };
        let mode = if self.celt_is_ready {
            Mode::Celt
        } else {
            before
        };
        let bands = match mode {
            Mode::Hybrid => HYBRID_START..self.bands,
            _ => 0..self.bands,
        };
        for out in out.chunks_mut(MS20 * self.channels) {
            if mode != Mode::Celt {
                self.conceal_speech(out);
            }
            if !matches!(mode, Mode::Silk(_)) {
                let (size, add) = (out.len() / self.channels, mode == Mode::Hybrid);
                self.celt.decode(None, bands.clone(), 1, size, add, out);
            }
        }
        self.before = Some(mode);
        self.celt_is_ready = false;
    }

    fn conceal_speech(&mut self, out: &mut [f32]) {
        // SILK can't do less than 10 ms.
        let mut whole = [0.; 2 * MS10];
        let shorter = out.len() < MS10 * self.channels;
        let sound = if shorter {
            &mut whole[..MS10 * self.channels]
        } else {
            &mut *out
        };
        self.speech.milliseconds = sound.len() / self.channels / 48;
        self.silk.decode(None, &self.speech, true, sound);
        if shorter {
            out.copy_from_slice(&whole[..out.len()]);
        }
    }

    /// Puts `old` in front of `out` and goes over to what is there.
    fn fade_in(&self, old: &[f32], out: &mut [f32]) {
        let part = MS2_5 * self.channels;
        // In a frame of only 2.5 ms the fade has to start at once.
        let start = old.len() - part;
        out[..start].copy_from_slice(&old[..start]);
        self.fade(&mut out[start..], |i, new, w| {
            w * new + (1. - w) * old[start + i]
        });
    }

    /// Changes 2.5 ms of `out`. `mix` gets the index, the sample and a weight that goes from 0 to 1.
    fn fade(&self, out: &mut [f32], mix: impl Fn(usize, f32, f32) -> f32) {
        let frames = out.chunks_exact_mut(self.channels).zip(WINDOW.iter());
        for (i, (frame, w)) in frames.enumerate() {
            for (c, sample) in frame.iter_mut().enumerate() {
                *sample = mix(i * self.channels + c, *sample, w * w);
            }
        }
    }
}
