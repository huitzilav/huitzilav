// SPDX-License-Identifier: MPL-2.0
use crate::foreign;
use fdk_aac_rs::decoder::{
    ConcealMethod, DecodeFlags, Decoder as Library, DecoderError, DecoderParam, LimiterMode,
    StreamInfo, Transport,
};
use huitzil_audio::{AudioFormat, Codec, Decoder, Error};
use huitzil_core::{CodecId, Track};

/// Eight channels, and the longest frame there is: 1024 samples with the rate raised to four times.
const LARGEST: usize = 8 * 4096;

/// ADA-D20. A LATM packet can hold this many frames, a bare one only one. The library would go on making up frames from
/// an empty packet of xHE-AAC.
const MOST_FRAMES: usize = 64;

/// Every kind of AAC up to 7.1, including xHE-AAC, the low-delay ones and those in LATM.
///
/// `Ruaac` decodes AAC-LC and HE-AAC in less than half the time and gives floats. This one computes with 16 bits.
#[derive(Debug, Clone, Copy, Default)]
pub struct FdkAac;

impl Codec for FdkAac {
    fn name(&self) -> &str {
        "fdk-aac-rs"
    }
    fn supports(&self, track: &Track) -> bool {
        matches!(track.codec.codec, CodecId::Aac | CodecId::AacLatm)
    }
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error> {
        let form = match track.codec.codec {
            CodecId::Aac if track.codec.extradata.is_empty() => Form::Adts,
            CodecId::Aac => Form::Settings(track.codec.extradata.clone()),
            CodecId::AacLatm => Form::Latm,
            _ => return Err(Error::Unsupported),
        };
        Ok(Box::new(Fdk {
            library: open(&form).map_err(|_| Error::Unsupported)?,
            form,
            apart: false,
            samples: vec![0; LARGEST],
        }))
    }
}

/// How the packets come.
enum Form {
    /// Bare, with these settings from the track.
    Settings(Vec<u8>),
    Adts,
    Latm,
}

fn open(form: &Form) -> Result<Library, DecoderError> {
    let mut library = match form {
        Form::Settings(settings) => Library::with_config(settings)?,
        Form::Adts => Library::new(Transport::Adts)?,
        Form::Latm => Library::new(Transport::Loas)?,
    };
    // ADA-D21. The limiter would delay the sound.
    library.set(DecoderParam::Limiter(LimiterMode::Off))?;
    library.set(DecoderParam::DrcReferenceLevel(-1))?;
    library.set(DecoderParam::ConcealMethod(
        ConcealMethod::NoiseSubstitution,
    ))?;
    library.set(DecoderParam::MaxOutputChannels(8))?;
    Ok(library)
}

struct Fdk {
    library: Library,
    form: Form,
    /// ADA-D23. The next frame has nothing to do with the last one.
    apart: bool,
    samples: Vec<i16>,
}
impl Fdk {
    fn open_again(&mut self) {
        if let Ok(library) = open(&self.form) {
            self.library = library;
        }
    }
    /// ADA-D20. Everything that is in the packet, although it's one frame nearly always.
    fn packet(&mut self, mut data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        let bare = matches!(self.form, Form::Settings(_));
        let most = if bare { 1 } else { MOST_FRAMES };
        let mut format = None;
        while !data.is_empty() {
            let taken = self.library.fill(data).map_err(foreign)?;
            if taken == 0 {
                self.open_again();
                return Err(Error::Damaged);
            }
            data = &data[taken..];
            for _ in 0..most {
                let flags = if self.apart {
                    DecodeFlags::INTR | DecodeFlags::CLRHIST
                } else {
                    DecodeFlags::empty()
                };
                match self.library.decode_frame(&mut self.samples, flags) {
                    // The library made something up for a frame that it couldn't read.
                    Ok(frame) if frame.error().is_some() => return Err(Error::Damaged),
                    Ok(frame) => {
                        self.apart = false;
                        let found = describe(&self.library.stream_info())?;
                        if *format.get_or_insert(found) != found {
                            return Err(Error::Damaged);
                        }
                        out.extend(frame.samples().iter().map(|&s| f32::from(s) / 32768.0));
                    }
                    Err(DecoderError::NotEnoughBits) => break,
                    Err(_) => return Err(Error::Damaged),
                }
            }
        }
        format.ok_or(Error::Damaged)
    }
}
impl Decoder for Fdk {
    fn reset(&mut self) {
        // Only some packets of LATM have the settings, so keep those.
        if matches!(self.form, Form::Latm) {
            self.apart = true;
        } else {
            self.open_again();
        }
    }
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        out.clear();
        let format = self.packet(data, out);
        if format.is_err() {
            out.clear();
        }
        // The next packet starts on its own. LATM would lose its settings.
        if !matches!(self.form, Form::Latm) {
            self.library
                .set(DecoderParam::TpdecClearBuffer)
                .map_err(foreign)?;
        }
        format
    }
}

/// ADA-D22. The library puts the channels into WAVE order and says what each one is.
fn describe(info: &StreamInfo) -> Result<AudioFormat, Error> {
    let rate = u32::try_from(info.sample_rate()).map_err(|_| Error::Damaged)?;
    let channels = u16::try_from(info.num_channels()).map_err(|_| Error::Damaged)?;
    if rate == 0 || channels == 0 {
        return Err(Error::Damaged);
    }
    let mut format = AudioFormat::new(rate, channels);
    format.layout = layout(info.channel_types(), info.channel_indices());
    Ok(format)
}

/// The speakers, or 0 if one isn't known or they aren't in WAVE order.
fn layout(kinds: &[i32], indices: &[u8]) -> u32 {
    let count = |kind| kinds.iter().filter(|&&k| k == kind).count();
    let (front, back) = (count(1), count(3));
    let mut layout = 0;
    for (&kind, &index) in kinds.iter().zip(indices) {
        let place = match (kind, usize::from(index)) {
            // The middle comes first, then the pairs from the inside to the outside.
            (1, 0) if front % 2 == 1 => 0x4,
            (1, i) if i + 2 == front => 0x1,
            (1, i) if i + 1 == front => 0x2,
            (1, i) if i + 4 == front => 0x40,
            (1, i) if i + 3 == front => 0x80,
            (2, 0) => 0x200,
            (2, 1) => 0x400,
            (3, 0) if back == 1 => 0x100,
            // Two pairs: the sides first.
            (3, 0) if back == 4 => 0x200,
            (3, 1) if back == 4 => 0x400,
            (3, 2) if back == 4 => 0x10,
            (3, 3) if back == 4 => 0x20,
            (3, 0) => 0x10,
            (3, 1) => 0x20,
            (3, 2) => 0x100,
            (4, 0) => 0x8,
            _ => return 0,
        };
        if place <= layout {
            return 0;
        }
        layout |= place;
    }
    layout
}
