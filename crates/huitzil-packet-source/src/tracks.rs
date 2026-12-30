// SPDX-License-Identifier: MPL-2.0
//! PKS-D06. Keep a dense snapshot of the accepted tracks.
use crate::types::Track;
#[cfg(feature = "hls")]
use crate::{engine::Engine, memory::Payload, queue::Entry, types::*};
#[cfg(feature = "hls")]
use huitzil::ffi::*;
#[cfg(feature = "hls")]
use huitzil_container::aac::output_rate;

pub struct Media {
    #[cfg(feature = "hls")]
    pub(crate) index: u32,
    pub(crate) fields: Track,
    pub(crate) extra: Vec<u8>,
    pub(crate) dv: Vec<u8>,
    pub(crate) first_keyframe: Vec<u8>,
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
        if !self.first_keyframe.is_empty() {
            t.first_keyframe = self.first_keyframe.as_ptr();
            t.first_keyframe_size = self.first_keyframe.len() as _;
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
                    HUITZIL_CODEC_AAC if output_rate(&extra).is_some() => (16, 0),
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
                output_rate(&extra).unwrap_or(t.sample_rate)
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
            first_keyframe: Vec::new(),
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
