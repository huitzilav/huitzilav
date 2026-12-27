// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (src/opus_multistream_decoder.c, src/opus_multistream_encoder.c).
// Copyright (c) 2011 Xiph.Org Foundation
// Written by Jean-Marc Valin
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Opus, ported from libopus: always 48 kHz, and the same samples as libopus.
mod celt;
mod packet;
mod range;
mod settings;
mod silk;
mod stream;
#[cfg(test)]
mod tests;

use crate::{AudioFormat, Codec, Decoder, Error};
use huitzil_core::{CodecId, Track};
use packet::{LONGEST, Packet};
use settings::{SILENT, Settings};
use stream::Stream;

const RATE: u32 = 48000;

pub(super) struct Opus;
impl Codec for Opus {
    fn name(&self) -> &str {
        "opus"
    }
    fn supports(&self, track: &Track) -> bool {
        track.codec.codec == CodecId::Opus && Settings::of(track).is_some()
    }
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error> {
        if track.codec.codec != CodecId::Opus {
            return Err(Error::Unsupported);
        }
        let settings = Settings::of(track).ok_or(Error::Unsupported)?;
        Ok(Box::new(OpusDecoder::new(settings)))
    }
}

struct OpusDecoder {
    settings: Settings,
    /// Pairs first.
    streams: Vec<Stream>,
    /// The sound of one stream.
    sound: Vec<f32>,
}

impl OpusDecoder {
    fn new(settings: Settings) -> Self {
        let streams = (0..settings.streams)
            .map(|i| Stream::new(if i < settings.pairs { 2 } else { 1 }))
            .collect();
        Self {
            settings,
            streams,
            sound: vec![0.; 2 * LONGEST],
        }
    }

    /// The samples per channel, if the packets of all streams are fine and equally long.
    fn length(&self, mut data: &[u8]) -> Option<usize> {
        let mut samples = None;
        for i in 1..=self.streams.len() {
            let (packet, rest) = Packet::read(data, i < self.streams.len())?;
            if *samples.get_or_insert(packet.samples()) != packet.samples() {
                return None;
            }
            data = rest;
        }
        samples
    }

    fn decode_streams(&mut self, mut data: &[u8], samples: usize, out: &mut [f32]) -> Option<()> {
        let (channels, count) = (self.settings.map.len(), self.streams.len());
        let mut first = 0;
        for (i, stream) in self.streams.iter_mut().enumerate() {
            let (packet, rest) = Packet::read(data, i + 1 < count)?;
            data = rest;
            let width = if i < self.settings.pairs { 2 } else { 1 };
            let sound = &mut self.sound[..width * samples];
            stream.decode(&packet, sound)?;
            for (place, &from) in self.settings.map.iter().enumerate() {
                let Some(channel) = usize::from(from).checked_sub(first).filter(|&c| c < width)
                else {
                    continue;
                };
                if from == SILENT {
                    continue;
                }
                let frames = out.chunks_exact_mut(channels);
                for (frame, sound) in frames.zip(sound.chunks_exact(width)) {
                    frame[place] = sound[channel] * self.settings.gain;
                }
            }
            first += width;
        }
        Some(())
    }
}

impl Decoder for OpusDecoder {
    fn reset(&mut self) {
        self.streams.iter_mut().for_each(Stream::reset);
    }
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        let samples = self.length(data).ok_or(Error::Damaged)?;
        let channels = self.settings.map.len();
        out.clear();
        out.resize(samples * channels, 0.);
        self.decode_streams(data, samples, out)
            .ok_or(Error::Damaged)?;
        Ok(AudioFormat::new(RATE, channels as u16))
    }
}
