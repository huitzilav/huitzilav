// SPDX-License-Identifier: MPL-2.0
use crate::foreign;
use huitzil_audio::{AudioFormat, Codec, Decoder, Error};
use huitzil_core::{CodecId, Track};
use ruaac::{AacDecoder, AudioSpecificConfig, ChannelPosition as P, FrameInfo, SbrStatus};

/// ADA-D04. Samples beyond this come from damaged data. Real ones hardly pass 1.
const LOUDEST: f32 = 64.0;

/// ADA-D05. How many packets may bring the first word of parametric stereo: a good second at 48 kHz.
const PATIENCE: u8 = 32;

/// AAC-LC and HE-AAC (versions 1 and 2) in any number of channels, with or without ADTS headers in the packets.
///
/// The settings of a track often don't say that it is HE-AAC, and ADTS headers never do. The packets show it then, so
/// the rate and the number of channels can be higher than those of the track.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ruaac;

impl Codec for Ruaac {
    fn name(&self) -> &str {
        "ruaac"
    }
    fn supports(&self, track: &Track) -> bool {
        let c = &track.codec;
        c.codec == CodecId::Aac
            && (c.extradata.is_empty() || AudioSpecificConfig::parse(&c.extradata).is_ok())
    }
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error> {
        if track.codec.codec != CodecId::Aac {
            return Err(Error::Unsupported);
        }
        let config = &track.codec.extradata;
        let mut aac = Aac {
            adts: config.is_empty().then_some([0; 3]),
            inner: None,
            patience: PATIENCE,
            planes: Vec::new(),
        };
        if aac.adts.is_none() {
            aac.open(AudioSpecificConfig::parse(config))?;
        }
        Ok(Box::new(aac))
    }
}

struct Aac {
    /// What the last ADTS header said, if there are any: the profile, the rate and the channels.
    adts: Option<[u8; 3]>,
    inner: Option<AacDecoder>,
    /// How many more packets to search for parametric stereo.
    patience: u8,
    /// The samples of one channel after the other.
    planes: Vec<f32>,
}
impl Aac {
    fn open(
        &mut self,
        config: Result<AudioSpecificConfig, ruaac::ConfigError>,
    ) -> Result<(), Error> {
        self.inner = None;
        let config = config.map_err(|_| Error::Unsupported)?;
        self.inner = Some(AacDecoder::new(&config).map_err(|_| Error::Unsupported)?);
        self.patience = PATIENCE;
        Ok(())
    }
    /// ADA-D05. A decoder for what the packet has beyond the settings, if there is anything.
    fn beyond(&self, data: &[u8]) -> Option<AacDecoder> {
        let known = self.inner.as_ref()?.config();
        let found = known.detect_sbr([data]).ok()?;
        let says = |c: &AudioSpecificConfig| (c.output_sample_rate(), c.channels());
        (says(&found) != says(known)).then(|| AacDecoder::new(&found).ok())?
    }
}
impl Decoder for Aac {
    fn reset(&mut self) {
        if let Some(d) = &mut self.inner {
            d.reset();
        }
    }
    fn decode(&mut self, mut data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        if self.adts.is_some() {
            let (header, block) = adts(data)?;
            data = block;
            if self.inner.is_none() || self.adts != Some(header) {
                self.adts = Some(header);
                let [profile, rate, channels] = header;
                self.open(AudioSpecificConfig::from_adts(profile, rate, channels))?;
            }
        }
        let d = self.inner.as_mut().ok_or(Error::Unsupported)?;
        let mut info = packet(d, data, &mut self.planes)?;
        let search = match info.sbr {
            SbrStatus::NotDecoded => true,
            SbrStatus::Decoded if info.channels == 1 => self.patience > 0,
            _ => false,
        };
        if search {
            self.patience = self.patience.saturating_sub(1);
            if let Some(better) = self.beyond(data) {
                info = packet(self.inner.insert(better), data, &mut self.planes)?;
            }
        }
        let d = self.inner.as_mut().ok_or(Error::Unsupported)?;
        let length = info.samples;
        let planes = &self.planes[..length * info.channels];
        if !planes.iter().all(|s| s.abs() <= LOUDEST) {
            // The next packet would be mixed with it.
            d.reset();
            return Err(Error::Damaged);
        }
        let mut format = AudioFormat::new(info.sample_rate, info.channels as u16);
        let (order, layout) = wave_order(d.channel_layout());
        format.layout = layout;
        out.clear();
        out.resize(planes.len(), 0.0);
        for (to, &from) in order.iter().enumerate() {
            let plane = &planes[from * length..][..length];
            for (frame, &sample) in out.chunks_exact_mut(info.channels).zip(plane) {
                frame[to] = sample;
            }
        }
        Ok(format)
    }
}

fn packet(d: &mut AacDecoder, data: &[u8], planes: &mut Vec<f32>) -> Result<FrameInfo, Error> {
    // Without a channel configuration the first packet says how many there are.
    let most = match d.channels() {
        0 => ruaac::MAX_CHANNELS,
        n => n,
    };
    planes.resize(d.frame_length() * most, 0.0);
    d.decode(data, planes).map_err(foreign)
}

/// ADA-D02. What an ADTS header says about the settings, and the block behind it.
fn adts(data: &[u8]) -> Result<([u8; 3], &[u8]), Error> {
    let [a, b, c, d, e, f, g, ..] = *data else {
        return Err(Error::Damaged);
    };
    if a != 0xff || b & 0xf6 != 0xf0 {
        return Err(Error::Damaged);
    }
    if g & 3 != 0 {
        // Several blocks in one frame. Nobody makes them.
        return Err(Error::Unsupported);
    }
    let length = usize::from(d & 3) << 11 | usize::from(e) << 3 | usize::from(f >> 5);
    let header = if b & 1 == 0 { 9 } else { 7 };
    let block = data.get(header..length).ok_or(Error::Damaged)?;
    Ok(([c >> 6, c >> 2 & 15, (c & 1) << 2 | d >> 6], block))
}

/// ADA-D03. Which channel comes at each place in WAVE order, and the speaker mask. If a place is unknown or taken
/// twice, the channels stay as they are and the mask is zero.
fn wave_order(places: &[P]) -> (Vec<usize>, u32) {
    // Of two pairs in front, the inner one comes first. The library calls it the outer one.
    let two_pairs = places.contains(&P::FrontLeftOfCenter);
    let bit = |p: &P| match p {
        P::FrontLeft if two_pairs => 6,
        P::FrontRight if two_pairs => 7,
        P::FrontLeft | P::FrontLeftOfCenter => 0,
        P::FrontRight | P::FrontRightOfCenter => 1,
        P::FrontCenter => 2,
        P::Lfe => 3,
        P::BackLeft => 4,
        P::BackRight => 5,
        P::BackCenter => 8,
        P::SideLeft => 9,
        P::SideRight => 10,
        P::TopFrontLeft => 12,
        P::TopFrontRight => 14,
        _ => 31,
    };
    let layout = places.iter().fold(0u32, |mask, p| mask | 1 << bit(p));
    let mut order: Vec<usize> = (0..places.len()).collect();
    if layout >> 31 != 0 || layout.count_ones() as usize != places.len() {
        return (order, 0);
    }
    order.sort_by_key(|&i| bit(&places[i]));
    (order, layout)
}
