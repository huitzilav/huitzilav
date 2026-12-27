// SPDX-License-Identifier: MPL-2.0
use crate::foreign;
use huitzil_audio::{AudioFormat, Codec, Decoder, Error};
use huitzil_core::{CodecId, Track};
use opus_pure::{OpusDecoder, multistream::OpusMSDecoder, packet::MAX_PACKET_SAMPLES};

const RATE: u32 = 48000;

/// Opus with up to eight channels in their usual order, always at 48 kHz.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpusPure;

struct Settings<'a> {
    channels: u8,
    gain: i16,
    family: u8,
    /// The number of streams, how many of them are pairs, and the channel of each. Empty if left out.
    table: &'a [u8],
}

/// ADA-D10. RFC 7845 §5.1 or what an MP4 file keeps in `dOps`, where the numbers have the other byte order.
fn settings(data: &[u8]) -> Result<Settings<'_>, Error> {
    let (data, matroska) = match data.strip_prefix(b"OpusHead") {
        Some(rest) => (rest, true),
        None => (data, false),
    };
    let (head, table) = data.split_at_checked(11).ok_or(Error::Unsupported)?;
    let gain = [head[8], head[9]];
    let s = Settings {
        channels: head[1],
        gain: if matroska {
            i16::from_le_bytes(gain)
        } else {
            i16::from_be_bytes(gain)
        },
        family: head[10],
        table,
    };
    // The upper half of the version is for changes that old readers can't handle.
    let known = head[0] < 16
        && match s.family {
            0 => (1..=2).contains(&s.channels),
            1 => (1..=8).contains(&s.channels),
            _ => false,
        };
    known.then_some(s).ok_or(Error::Unsupported)
}

impl Codec for OpusPure {
    fn name(&self) -> &str {
        "opus-pure"
    }
    fn supports(&self, track: &Track) -> bool {
        track.codec.codec == CodecId::Opus && settings(&track.codec.extradata).is_ok()
    }
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error> {
        if track.codec.codec != CodecId::Opus {
            return Err(Error::Unsupported);
        }
        let s = settings(&track.codec.extradata)?;
        let channels = usize::from(s.channels);
        let inner = if s.family == 0 {
            let mut d = OpusDecoder::new(RATE as i32, channels).map_err(foreign)?;
            d.gain_q8 = s.gain.into();
            Inner::One(Box::new(d))
        } else {
            let mut d = OpusMSDecoder::new(RATE as i32, channels, s.family).map_err(foreign)?;
            // The library knows the usual arrangement only.
            let l = d.layout();
            if let [streams, pairs, map @ ..] = s.table
                && (usize::from(*streams) != l.nb_streams
                    || usize::from(*pairs) != l.nb_coupled_streams
                    || map.get(..channels) != Some(&l.mapping))
            {
                return Err(Error::Unsupported);
            }
            for stream in d.streams_mut() {
                stream.gain_q8 = s.gain.into();
            }
            Inner::Several(Box::new(d))
        };
        Ok(Box::new(Opus { channels, inner }))
    }
}

enum Inner {
    One(Box<OpusDecoder>),
    Several(Box<OpusMSDecoder>),
}
struct Opus {
    channels: usize,
    inner: Inner,
}
impl Decoder for Opus {
    fn reset(&mut self) {
        // Neither can fail with the settings that made the decoder.
        let _ = match &mut self.inner {
            Inner::One(d) => d.reset_state(),
            Inner::Several(d) => d.reset_state(),
        };
    }
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        if data.is_empty() {
            // The library would invent a sound for a lost packet.
            return Err(Error::Damaged);
        }
        out.clear();
        out.resize(MAX_PACKET_SAMPLES * self.channels, 0.0);
        let frames = match &mut self.inner {
            Inner::One(d) => d.decode(data, MAX_PACKET_SAMPLES, out),
            Inner::Several(d) => d.decode(data, MAX_PACKET_SAMPLES, out),
        }
        .map_err(foreign)?;
        out.truncate(frames * self.channels);
        to_wave_order(out, self.channels);
        Ok(AudioFormat::new(RATE, self.channels as u16))
    }
}

/// ADA-D11. Opus has the channel order of Vorbis.
fn to_wave_order(samples: &mut [f32], channels: usize) {
    let order: &[usize] = match channels {
        3 => &[0, 2, 1],
        5 => &[0, 2, 1, 3, 4],
        6 => &[0, 2, 1, 5, 3, 4],
        7 => &[0, 2, 1, 6, 5, 3, 4],
        8 => &[0, 2, 1, 7, 5, 6, 3, 4],
        _ => return,
    };
    let mut frame = [0.0; 8];
    for out in samples.chunks_exact_mut(channels) {
        frame[..channels].copy_from_slice(out);
        for (sample, &from) in out.iter_mut().zip(order) {
            *sample = frame[from];
        }
    }
}
