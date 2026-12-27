// SPDX-License-Identifier: MPL-2.0
//! PKS-D06. Keep a dense snapshot of the accepted tracks.
use crate::types::Track;
#[cfg(feature = "hls")]
use crate::{engine::Engine, memory::Payload, queue::Entry, types::*};
#[cfg(feature = "hls")]
use huitzil::ffi::*;

pub struct Media {
    #[cfg(feature = "hls")]
    pub(crate) index: u32,
    pub(crate) fields: Track,
    pub(crate) extra: Vec<u8>,
    pub(crate) dv: Vec<u8>,
}
impl Media {
    pub fn descriptor(&self) -> Track {
        let mut t = self.fields;
        if !self.extra.is_empty() {
            t.extradata = self.extra.as_ptr()
        }
        if !self.dv.is_empty() {
            t.dolby_vision = self.dv.as_ptr()
        }
        t
    }
    #[cfg(feature = "hls")]
    pub fn set_start(&mut self, start: i64) {
        self.fields.start = start
    }
    pub(crate) fn us(&self, t: i64) -> i64 {
        if t == i64::MIN {
            return t;
        }
        let v = i128::from(t) * i128::from(self.fields.tb_num) * 1_000_000
            / i128::from(self.fields.tb_den);
        v.clamp(i64::MIN.into(), i64::MAX.into()) as _
    }
}
const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];
// Output rate of a configuration that starts with SBR or PS. The sample entry may hold the core rate instead.
pub(crate) fn explicit_sbr_rate(bytes: &[u8]) -> Option<u32> {
    let mut word = [0; 16];
    let n = bytes.len().min(16);
    word[..n].copy_from_slice(&bytes[..n]);
    let word = u128::from_be_bytes(word);
    let mut pos = 0;
    let mut bits = |count: usize| {
        pos += count;
        (pos <= n * 8).then(|| (word >> (128 - pos) & ((1 << count) - 1)) as u32)
    };
    if !matches!(bits(5)?, 5 | 29) {
        return None;
    }
    // Core rate, channels, then the output rate. Index 15 is followed by a 24-bit rate.
    if bits(4)? == 15 {
        bits(24)?;
    }
    bits(4)?;
    match bits(4)? {
        15 => bits(24).filter(|rate| *rate > 0),
        index => RATES.get(index as usize).copied(),
    }
}
// Rate of a plain AAC-LC configuration. Index 15 is followed by a 24-bit rate.
pub(crate) fn lc_rate(bytes: &[u8]) -> Option<u32> {
    let [a, b, ..] = *bytes else { return None };
    if a >> 3 != 2 {
        return None;
    }
    match (a & 7) << 1 | b >> 7 {
        15 => Some(u32::from_be_bytes(bytes.get(1..5)?.try_into().unwrap()) >> 7 & 0xffffff),
        index => RATES.get(usize::from(index)).copied(),
    }
}
pub(crate) fn aac(bytes: &[u8]) -> bool {
    explicit_sbr_rate(bytes).is_some() || lc_rate(bytes).is_some_and(|rate| rate > 24000)
}
#[cfg(feature = "hls")]
pub fn discover(e: &Engine) -> Result<Vec<Media>, i32> {
    let mut tracks = Vec::<Media>::new();
    for index in 0..e.count()? {
        let (t, extra, dv) = e.track(index)?;
        if !matches!(t.kind, HUITZIL_VIDEO | HUITZIL_AUDIO) {
            continue;
        }
        if tracks.iter().any(|m| m.fields.kind == t.kind)
            || (t.kind == HUITZIL_VIDEO && extra.is_empty())
            || t.tb_num == 0
            || t.tb_den == 0
        {
            return Err(UNSUPPORTED);
        }
        let (codec, packaging) = match (t.kind, t.codec) {
            (HUITZIL_VIDEO, HUITZIL_CODEC_H264 | HUITZIL_CODEC_HEVC)
                if t.width > 0 && t.height > 0 && t.valid & 3 == 3 =>
            {
                (t.codec, t.bitstream)
            }
            (HUITZIL_AUDIO, c)
                if t.sample_rate > 0
                    && t.channels > 0
                    && t.valid & (HUITZIL_SAMPLE_RATE | HUITZIL_CHANNELS)
                        == HUITZIL_SAMPLE_RATE | HUITZIL_CHANNELS =>
            {
                match c {
                    HUITZIL_CODEC_AAC if extra.is_empty() && t.sample_rate > 24000 => (16, ADTS),
                    HUITZIL_CODEC_AAC if aac(&extra) => (16, 0),
                    HUITZIL_CODEC_AC3 => (17, 0),
                    HUITZIL_CODEC_EAC3 => (18, 0),
                    _ => return Err(UNSUPPORTED),
                }
            }
            _ => return Err(UNSUPPORTED),
        };
        let fields = Track {
            kind: t.kind,
            codec,
            packaging,
            tb_num: t.tb_num,
            tb_den: t.tb_den,
            start: i64::MIN,
            extradata_size: extra.len() as _,
            valid: t.valid & 8191,
            width: t.width,
            height: t.height,
            fps_num: t.fps_num,
            fps_den: t.fps_den,
            sar_num: t.sar_num,
            sar_den: t.sar_den,
            field_order: t.field_order,
            rotation: t.rotation,
            primaries: t.primaries,
            transfer: t.transfer,
            matrix: t.matrix,
            full_range: t.full_range,
            mastering_xy: t.mastering_xy,
            max_luminance: t.max_luminance,
            min_luminance: t.min_luminance,
            max_cll: t.max_cll,
            max_fall: t.max_fall,
            dolby_vision_size: dv.len() as _,
            sample_rate: if codec == 16 {
                explicit_sbr_rate(&extra).unwrap_or(t.sample_rate)
            } else {
                t.sample_rate
            },
            channels: t.channels,
            bits_per_sample: t.bits_per_sample,
            ..Track::new()
        };
        tracks.push(Media {
            index,
            fields,
            extra,
            dv,
        })
    }
    if !tracks.iter().any(|m| m.fields.kind == HUITZIL_VIDEO) {
        return Err(UNSUPPORTED);
    }
    Ok(tracks)
}
#[cfg(feature = "hls")]
pub fn entry(tracks: &[Media], mut payload: Payload) -> Result<Entry, i32> {
    let p = &mut payload.packet;
    let (id, m) = tracks
        .iter()
        .enumerate()
        .find(|(_, m)| m.index == p.track)
        .ok_or(INTERNAL)?;
    p.track = id as _;
    let start = m.us(p.pts);
    let end = if p.pts == i64::MIN || p.duration == i64::MIN {
        i64::MIN
    } else {
        m.us(p.pts.saturating_add(p.duration))
    };
    Ok(Entry {
        payload,
        start,
        end,
        video: m.fields.kind == HUITZIL_VIDEO,
    })
}
