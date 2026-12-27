// SPDX-License-Identifier: MPL-2.0
//! Turns the sound packets of a demuxer into samples.
//!
//! ```no_run
//! # fn play(samples: &[f32], format: huitzil_audio::AudioFormat) {}
//! # fn silence(packet: &huitzil_core::Packet) {}
//! # fn sound(track: &huitzil_core::Track, packets: Vec<huitzil_core::Packet>) -> Result<(), huitzil_audio::Error> {
//! let mut decoder = huitzil_audio::AudioDecoder::new(track)?;
//! let mut samples = Vec::new(); // reused for every packet
//! for packet in &packets {
//!     match decoder.decode(packet, &mut samples) {
//!         Ok(_) => play(&samples, decoder.format()),
//!         Err(_) => silence(packet), // for as long as the packet lasts
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! PCM, FLAC, ALAC, MP1 to MP3, Vorbis and Opus are built in, each behind a feature: `pcm`, `flac`, `alac`, `mp3`,
//! `vorbis`, `opus`. For anything else, or to use the decoder of the platform, implement [`Codec`] and [`Decoder`] and hand
//! it to [`Codecs`].
//!
//! Samples are 32-bit floats with full scale 1, interleaved in the channel order of WAVE files. That is exact for
//! integers of up to 24 bits. A frame here means one sample per channel.
#![forbid(unsafe_code)]
use huitzil_core::{Packet, SideDataKind, Track};
use std::{fmt, sync::Arc};
#[cfg(feature = "alac")]
mod alac;
#[cfg(any(feature = "flac", feature = "alac"))]
mod bits;
#[cfg(feature = "flac")]
mod flac;
#[cfg(feature = "mp3")]
mod mpa;
#[cfg(feature = "opus")]
mod opus;
#[cfg(feature = "pcm")]
mod pcm;
#[cfg(test)]
mod tests;
#[cfg(feature = "vorbis")]
mod vorbis;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// No codec takes the track or its settings.
    Unsupported,
    /// Nothing of this packet can be used. The next one can be fine.
    Damaged,
    /// From a decoder that isn't part of this crate, in its own words.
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
    /// Can be zero, for example while a cut lasts.
    pub frames: usize,
    /// Frames cut off at the front. The first one left is that much later than the packet's time.
    pub cut_start: usize,
    /// Whether the format differs from that of the last samples, or from what the track says if these are the first ones.
    /// Never without samples.
    pub format_changed: bool,
}

/// Decodes the packets of one track. Cuts and new settings are not its business, [`AudioDecoder`] sees to them.
pub trait Decoder: Send {
    /// Replace out with interleaved samples at full scale 1, before any cuts.
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error>;
    /// Forget the packets so far, for example after a seek.
    fn reset(&mut self);
}
/// Makes decoders for one or more formats.
pub trait Codec: Send + Sync {
    fn name(&self) -> &str;
    /// A quick check. Opening can still fail.
    fn supports(&self, track: &Track) -> bool;
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error>;
}

/// The codecs to choose from, in order.
#[derive(Clone)]
pub struct Codecs(Vec<Arc<dyn Codec>>);
impl Default for Codecs {
    fn default() -> Self {
        Self::builtin()
    }
}
impl Codecs {
    /// Those of this crate that are compiled in.
    pub fn builtin() -> Self {
        let codecs = Self::empty();
        #[cfg(feature = "pcm")]
        let codecs = codecs.fall_back(pcm::Pcm);
        #[cfg(feature = "flac")]
        let codecs = codecs.fall_back(flac::Flac);
        #[cfg(feature = "alac")]
        let codecs = codecs.fall_back(alac::Alac);
        #[cfg(feature = "mp3")]
        let codecs = codecs.fall_back(mpa::Mpeg);
        #[cfg(feature = "vorbis")]
        let codecs = codecs.fall_back(vorbis::Vorbis);
        #[cfg(feature = "opus")]
        let codecs = codecs.fall_back(opus::Opus);
        codecs
    }
    pub fn empty() -> Self {
        Self(Vec::new())
    }
    /// Try this one before all others.
    pub fn prefer(mut self, codec: impl Codec + 'static) -> Self {
        self.0.insert(0, Arc::new(codec));
        self
    }
    /// Try this one after all others.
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
    /// Takes the first codec that supports the track and can make a decoder for it.
    pub fn open(&self, track: &Track) -> Result<AudioDecoder, Error> {
        let (index, decoder) = self.select(track, None)?;
        Ok(AudioDecoder {
            codecs: self.clone(),
            index,
            decoder: Some(decoder),
            track: track.clone(),
            format: AudioFormat::initial(track),
            heard: AudioFormat::initial(track),
            lead: 0,
        })
    }
}

/// The sound of one track, whichever codec decodes it.
pub struct AudioDecoder {
    codecs: Codecs,
    index: usize,
    decoder: Option<Box<dyn Decoder>>,
    track: Track,
    format: AudioFormat,
    /// Of the last samples that were given out.
    heard: AudioFormat,
    lead: u64,
}
impl AudioDecoder {
    /// With the built-in codecs.
    pub fn new(track: &Track) -> Result<Self, Error> {
        Codecs::builtin().open(track)
    }
    pub fn codec_name(&self) -> &str {
        self.codecs.0[self.index].name()
    }
    /// As the track says until the first packet is decoded, then as it really is.
    pub fn format(&self) -> AudioFormat {
        self.format
    }
    /// Call this after every seek.
    pub fn reset(&mut self) {
        self.lead = 0;
        if let Some(d) = &mut self.decoder {
            d.reset()
        }
    }
    /// Replaces `out` with the samples of the packet, without the parts the file says to cut.
    /// On an error `out` is empty: play silence for the packet's duration and go on. (AUD-D03)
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
        }
        if self.decoder.is_none() {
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
        self.format = format;
        let count = out.len() / channels;
        if count == 0 {
            // VOR-D11. The start that the packet was to lose is what the decoder has left out itself.
            self.lead = self.lead.saturating_sub(p.trim_start_samples.into());
        }
        let cut_start = self.lead.min(count as u64) as usize;
        self.lead -= cut_start as u64;
        let frames = (count - cut_start).saturating_sub(p.trim_end_samples as usize);
        out.truncate((cut_start + frames) * channels);
        out.drain(..cut_start * channels);
        let format_changed = frames > 0 && format != self.heard;
        if frames > 0 {
            self.heard = format;
        }
        Ok(Decoded {
            frames,
            cut_start,
            format_changed,
        })
    }
}
