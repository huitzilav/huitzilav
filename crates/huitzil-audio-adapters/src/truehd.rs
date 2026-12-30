// SPDX-License-Identifier: MPL-2.0
use huitzil_audio::{AudioFormat, Codec, Decoder, Error};
use huitzil_core::{CodecId, Track};
use std::sync::Arc;
use truehd::process::{decode, extract::Frame, parse::Parser};
use truehd::structs::{access_unit::AccessUnit, channel::ChannelLabel as L};

/// ADA-D31. The library's number for the largest presentation of at most 8 channels.
const EIGHT: usize = 2;
/// ADA-D32. The speakers of MLP by the number of its channel assignment, as `ffprobe` names them in files of FFmpeg's
/// encoder, which can't make numbers 5 and 6.
const MLP: [u32; 13] = [
    0x4, 0x3, 0x103, 0x33, 0xb, 0, 0, 0x7, 0x107, 0x37, 0xf, 0x10f, 0x3f,
];
/// Bytes of the longest access unit: 12 bits count its words.
const LONGEST: usize = 0xfff * 2;

/// Dolby TrueHD and its predecessor MLP (Meridian Lossless Packing) in up to 8 channels.
///
/// Of Dolby Atmos it plays the 7.1 or 5.1 channels that every such stream has for players without objects.
#[derive(Debug, Clone, Copy, Default)]
pub struct TrueHd;

impl Codec for TrueHd {
    fn name(&self) -> &str {
        "truehd"
    }
    fn supports(&self, track: &Track) -> bool {
        matches!(track.codec.codec, CodecId::TrueHd | CodecId::Mlp)
    }
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error> {
        if !self.supports(track) {
            return Err(Error::Unsupported);
        }
        let mut parser = Parser::default();
        parser.set_required_presentations(&[false, false, true, false]);
        // Whether an encoder kept to the buffer model doesn't change the samples.
        parser.set_check_fifo(false);
        Ok(Box::new(Hd {
            parser,
            decoder: decode::Decoder::default(),
            frame: Frame {
                timestamp: None,
                data: Arc::new([0; LONGEST]),
                index: 0,
                offset: 0,
            },
            unit: AccessUnit::default(),
            decoded: decode::DecodedAccessUnit::default(),
            order: [0; 8],
            layout: 0,
        }))
    }
}

struct Hd {
    parser: Parser,
    decoder: decode::Decoder,
    // These three are only kept for their memory.
    frame: Frame,
    unit: AccessUnit,
    decoded: decode::DecodedAccessUnit,
    /// ADA-D32. As of the last major sync.
    order: [usize; 8],
    layout: u32,
}
impl Hd {
    /// ADA-D30. One packet is one access unit, so it needs no search for the start of the next.
    fn unit(&mut self, data: &[u8]) -> Result<(), Error> {
        let &[a, b, ..] = data else {
            return Err(Error::Damaged);
        };
        let length = (usize::from(a & 15) << 8 | usize::from(b)) * 2;
        let data = data.get(..length).ok_or(Error::Damaged)?;
        // The parser goes by the length in the unit. Behind it are zeros instead of the last packet, in case it reads on.
        let (unit, rest) = Arc::make_mut(&mut self.frame.data).split_at_mut(length);
        unit.copy_from_slice(data);
        rest.fill(0);
        self.frame.index += 1;
        self.parser
            .parse_into(&self.frame, &mut self.unit)
            .map_err(|_| Error::Damaged)?;
        // The list of joins would grow for as long as the stream plays.
        self.parser.take_branches();
        self.decoder
            .decode_presentation_into(&self.unit, EIGHT, &mut self.decoded)
            .map_err(|_| Error::Damaged)?;
        if let Some(sync) = &self.unit.major_sync_info {
            let d = &self.decoded;
            (self.order, self.layout) = wave_order(&d.channel_labels, d.channel_count);
            if d.channel_labels.is_empty() {
                // MLP, where only one and two channels have names. The others come in WAVE order.
                let speakers = MLP.get(usize::from(sync.format_info.fbb_channel_assignment));
                let fits = |s: &&u32| s.count_ones() as usize == d.channel_count;
                self.layout = speakers.filter(fits).copied().unwrap_or(0);
            } else if self.layout == 0 {
                // Six channels have no name for one at the back. The stream says it with those of eight.
                let all = sync.format_info.eightch_decoder_channel_assignment;
                let labels = L::from_eightch_channel(all, sync.flags).unwrap_or_default();
                (self.order, self.layout) = wave_order(&labels, d.channel_count);
            }
        }
        Ok(())
    }
}
impl Decoder for Hd {
    fn reset(&mut self) {
        self.parser.reset_for_next_major_sync();
        self.decoder.reset_for_next_major_sync();
    }
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        out.clear();
        if let Err(e) = self.unit(data) {
            // ADA-D33. Until the next major sync every packet ends here.
            self.reset();
            return Err(e);
        }
        let d = &self.decoded;
        let channels = d.channel_count;
        let rows = d.pcm_data.get(..d.sample_length).ok_or(Error::Damaged)?;
        let order = self.order.get(..channels).ok_or(Error::Damaged)?;
        let mut format = AudioFormat::new(d.sampling_frequency, channels as u16);
        format.layout = self.layout;
        // ADA-D34. The samples of a duplicate were in the packet before.
        if !d.is_duplicate {
            for row in rows {
                // Exact, because samples have 24 bits.
                out.extend(order.iter().map(|&i| row[i] as f32 / 8388608.0));
            }
        }
        Ok(format)
    }
}

/// ADA-D32. Which channel comes at each place in WAVE order, and the speaker mask. If a label is unknown, missing or
/// taken twice, the channels stay as they are and the mask is zero.
fn wave_order(labels: &[L], channels: usize) -> ([usize; 8], u32) {
    let bit = |l: &L| match l {
        L::L => 0,
        L::R => 1,
        L::C => 2,
        L::LFE => 3,
        L::Lb => 4,
        L::Rb => 5,
        L::Lsc => 6,
        L::Rsc => 7,
        L::Cb => 8,
        L::Ls => 9,
        L::Rs => 10,
        L::Tc => 11,
        L::Tfl => 12,
        L::Tfc => 13,
        L::Tfr => 14,
        L::Tbl => 15,
        L::Tbr => 17,
        // WAVE has no place for the others.
        _ => 31,
    };
    let mut order = [0, 1, 2, 3, 4, 5, 6, 7];
    let layout = labels.iter().fold(0u32, |mask, l| mask | 1 << bit(l));
    let known = layout >> 31 == 0 && layout.count_ones() as usize == labels.len();
    match order.get_mut(..channels) {
        Some(used) if known && labels.len() == channels => {
            used.sort_unstable_by_key(|&i| bit(&labels[i]));
            (order, layout)
        }
        _ => (order, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::{L, wave_order};

    /// ADA-D32. FFmpeg's encoder can't make files with these.
    #[test]
    fn places_of_eight_channels() {
        let order = |labels: &[L]| {
            let (order, layout) = wave_order(labels, labels.len());
            (order[..labels.len().min(8)].to_vec(), layout)
        };
        let front = [L::L, L::R, L::C, L::LFE, L::Ls, L::Rs];
        let with = |more: [L; 2]| [&front[..], &more].concat();
        let as_it_comes: Vec<usize> = (0..8).collect();
        let sorted = vec![0, 1, 2, 3, 6, 7, 4, 5];
        assert_eq!(order(&with([L::Lb, L::Rb])), (sorted.clone(), 0x63f));
        assert_eq!(order(&with([L::Lsc, L::Rsc])), (sorted, 0x6cf));
        let above = order(&with([L::Tfl, L::Tfr]));
        assert_eq!(above, (as_it_comes.clone(), 0x560f));
        // No place in WAVE, and one taken twice.
        assert_eq!(order(&with([L::Lw, L::Rw])), (as_it_comes.clone(), 0));
        assert_eq!(order(&with([L::Ls, L::Rs])), (as_it_comes, 0));
        // Fewer labels than channels, and too many of both.
        assert_eq!(wave_order(&front, 8).1, 0);
        assert_eq!(wave_order(&[L::L; 9], 9).1, 0);
    }
}
