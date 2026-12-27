// SPDX-License-Identifier: MPL-2.0
//! Packet audio decoders. A frame has one sample per channel in WAVE order.
#![forbid(unsafe_code)]
use huitzil_core::{Packet, SideDataKind, Track};
use std::{fmt, sync::Arc};
#[cfg(feature = "flac")]
mod flac;
#[cfg(feature = "pcm")]
mod pcm;
#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unsupported,
    Damaged,
    Foreign(String),
    Allocation,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "unsupported audio track",
            Self::Damaged => "damaged audio packet",
            Self::Foreign(s) => s,
            Self::Allocation => "audio buffer allocation failed",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    /// WAVE speaker mask, or zero if unknown.
    pub layout: u32,
}
impl AudioFormat {
    /// Use the default WAVE speaker mask for one to eight channels, or zero otherwise.
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        // AUD-D01, RFC 9639 §9.1.3.
        let layout = [0, 4, 3, 7, 0x33, 0x37, 0x3f, 0x70f, 0x63f]
            .get(channels as usize)
            .copied()
            .unwrap_or(0);
        Self {
            sample_rate,
            channels,
            layout,
        }
    }
    fn initial(track: &Track) -> Self {
        track
            .codec
            .audio
            .map_or(Self::new(0, 0), |a| Self::new(a.sample_rate, a.channels))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    pub frames: usize,
    pub cut_start: usize,
    pub format_changed: bool,
}

pub trait Decoder: Send {
    /// Replace out with interleaved samples at full scale 1, before any cuts.
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error>;
    fn reset(&mut self);
}
pub trait Codec: Send + Sync {
    fn name(&self) -> &str;
    /// A quick check. Opening can still fail.
    fn supports(&self, track: &Track) -> bool;
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error>;
}

#[derive(Clone)]
pub struct Codecs(Vec<Arc<dyn Codec>>);
impl Default for Codecs {
    fn default() -> Self {
        Self::builtin()
    }
}
impl Codecs {
    pub fn builtin() -> Self {
        let codecs = Self::empty();
        #[cfg(feature = "pcm")]
        let codecs = codecs.fall_back(pcm::Pcm);
        #[cfg(feature = "flac")]
        let codecs = codecs.fall_back(flac::Flac);
        codecs
    }
    pub fn empty() -> Self {
        Self(Vec::new())
    }
    pub fn prefer(mut self, codec: impl Codec + 'static) -> Self {
        self.0.insert(0, Arc::new(codec));
        self
    }
    pub fn fall_back(mut self, codec: impl Codec + 'static) -> Self {
        self.0.push(Arc::new(codec));
        self
    }
    pub fn supports(&self, track: &Track) -> bool {
        self.0.iter().any(|c| c.supports(track))
    }
    // AUD-D02. Retry the current codec first on a change of settings.
    fn select(
        &self,
        track: &Track,
        current: Option<usize>,
    ) -> Result<(usize, Box<dyn Decoder>), Error> {
        let mut first = None;
        for i in current
            .into_iter()
            .chain((0..self.0.len()).filter(|&i| Some(i) != current))
        {
            let codec = &self.0[i];
            if codec.supports(track) {
                match codec.decoder(track) {
                    Ok(d) => return Ok((i, d)),
                    Err(e) => {
                        first.get_or_insert(e);
                    }
                }
            }
        }
        Err(first.unwrap_or(Error::Unsupported))
    }
    pub fn open(&self, track: &Track) -> Result<AudioDecoder, Error> {
        let (index, decoder) = self.select(track, None)?;
        Ok(AudioDecoder {
            codecs: self.clone(),
            index,
            decoder: Some(decoder),
            track: track.clone(),
            format: AudioFormat::initial(track),
            lead: 0,
        })
    }
}

pub struct AudioDecoder {
    codecs: Codecs,
    index: usize,
    decoder: Option<Box<dyn Decoder>>,
    track: Track,
    format: AudioFormat,
    lead: u64,
}
impl AudioDecoder {
    pub fn new(track: &Track) -> Result<Self, Error> {
        Codecs::builtin().open(track)
    }
    pub fn codec_name(&self) -> &str {
        self.codecs.0[self.index].name()
    }
    pub fn format(&self) -> AudioFormat {
        self.format
    }
    pub fn reset(&mut self) {
        self.lead = 0;
        if let Some(d) = &mut self.decoder {
            d.reset()
        }
    }
    /// AUD-D03. On error, out is empty. Replace the packet by silence for its duration.
    pub fn decode(&mut self, packet: &Packet, out: &mut Vec<f32>) -> Result<Decoded, Error> {
        out.clear();
        self.lead = self.lead.saturating_add(packet.trim_start_samples.into());
        let result = self.packet(packet, out);
        if result.is_err() {
            out.clear();
            let tb = self.track.time_base;
            if tb.den != 0 {
                let n = packet.duration.max(0) as u128
                    * tb.num as u128
                    * self.format.sample_rate as u128;
                let lost = (n + u128::from(tb.den / 2)) / u128::from(tb.den);
                self.lead = self.lead.saturating_sub(lost.min(u64::MAX as u128) as u64);
            }
        }
        result
    }
    fn packet(&mut self, p: &Packet, out: &mut Vec<f32>) -> Result<Decoded, Error> {
        if let Some(settings) = p
            .side_data
            .iter()
            .rfind(|s| s.kind == SideDataKind::NewExtradata)
        {
            self.decoder = None;
            self.track.codec.extradata.clone_from(&settings.data);
            let (i, d) = self.codecs.select(&self.track, Some(self.index))?;
            self.decoder = Some(d);
            self.index = i;
        }
        let format = self
            .decoder
            .as_mut()
            .ok_or(Error::Unsupported)?
            .decode(&p.data, out)?;
        let channels = format.channels as usize;
        if channels == 0 || format.sample_rate == 0 || !out.len().is_multiple_of(channels) {
            return Err(Error::Damaged);
        }
        let format_changed = format != self.format;
        self.format = format;
        let count = out.len() / channels;
        let cut_start = self.lead.min(count as u64) as usize;
        self.lead -= cut_start as u64;
        let frames = (count - cut_start).saturating_sub(p.trim_end_samples as usize);
        out.truncate((cut_start + frames) * channels);
        out.drain(..cut_start * channels);
        Ok(Decoded {
            frames,
            cut_start,
            format_changed,
        })
    }
}
