// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{CodecId, FieldOrder, NalFormat, TrackKind};
use std::ffi::CString;
pub(super) struct Metadata {
    pub corrupt: bool,
    side: Vec<Side>,
    pub id: u32,
    pub enabled: bool,
    held: Option<Vec<u8>>,
    pub pending: Option<Vec<u8>>,
    language: Option<CString>,
    name: Option<CString>,
    track: huitzil_core::Track,
}
fn string(s: &Option<String>) -> Option<CString> {
    s.as_ref().and_then(|s| CString::new(s.as_bytes()).ok())
}
fn ns(n: Option<u64>) -> i64 {
    n.and_then(|n| n.try_into().ok()).unwrap_or(i64::MIN)
}
impl Side {
    pub(super) fn entry(kind: u32, id: u64, mapping_type: u64, bytes: &[u8]) -> Self {
        Self {
            struct_size: size_of::<Self>() as _,
            kind,
            id,
            mapping_type,
            data: if bytes.is_empty() {
                std::ptr::null()
            } else {
                bytes.as_ptr()
            },
            size: bytes.len() as _,
            profile: 255,
            level: 255,
            compatibility: 255,
            ..Default::default()
        }
    }
}
impl Metadata {
    pub fn new(t: &huitzil_core::Track) -> Self {
        let track = t.clone();
        // CAPI-D08. The cloned Vec allocation stays stable through destroy.
        let side = track
            .codec
            .video
            .as_ref()
            .and_then(|v| v.dolby_vision_config.as_deref())
            .filter(|b| !b.is_empty())
            .map(|b| {
                let mut side = Side {
                    struct_size: size_of::<Side>() as _,
                    kind: 1,
                    data: b.as_ptr(),
                    size: b.len() as _,
                    compatibility: 255,
                    profile: 255,
                    level: 255,
                    ..Default::default()
                };
                if let [_, _, a, c, ..] = b {
                    side.profile = a >> 1;
                    side.level = ((a & 1) << 5) | (c >> 3);
                    side.flags = c & 7;
                    if let Some(d) = b.get(4) {
                        side.compatibility = d >> 4;
                    }
                }
                side
            });
        Self {
            side: side
                .into_iter()
                .chain(
                    track
                        .block_addition_mappings
                        .iter()
                        .map(|m| Side::entry(2, m.id, m.mapping_type, &m.extra_data)),
                )
                .collect(),
            corrupt: false,
            id: t.id,
            enabled: true,
            held: None,
            pending: None,
            language: string(&t.language),
            name: string(&t.name),
            track,
        }
    }
    // CAPI-D23: a disabled track may cross several runs before delivery.
    pub fn stage_config(&mut self, bytes: Vec<u8>) {
        self.pending =
            (&bytes != self.held.as_ref().unwrap_or(&self.track.codec.extradata)).then_some(bytes);
    }

    pub fn delivered(&mut self) {
        if let Some(bytes) = self.pending.take() {
            self.held = Some(bytes)
        }
    }

    // CAPI-D04. Keep pointed-to storage stable even if the demuxer updates tracks.
    pub fn info(&self, current: Option<&huitzil_core::VideoParams>) -> Track {
        let t = &self.track;
        let c = &t.codec;
        let mut o = Track {
            struct_size: size_of::<Track>() as _,
            kind: match t.kind {
                TrackKind::Video => 1,
                TrackKind::Audio => 2,
                TrackKind::Subtitle => 3,
                TrackKind::Other => 4,
            },
            codec: codec(c.codec),
            tb_num: t.time_base.num,
            tb_den: t.time_base.den,
            duration: t.duration.unwrap_or(i64::MIN),
            language: self
                .language
                .as_ref()
                .map_or(std::ptr::null(), |s| s.as_ptr()),
            name: self.name.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            flags: [
                t.default,
                t.forced,
                t.hearing_impaired,
                t.visual_impaired,
                t.original,
                t.commentary,
            ]
            .into_iter()
            .enumerate()
            .fold(0, |v, (i, b)| v | ((b as u32) << i)),
            codec_delay_ns: ns(t.codec_delay_ns),
            seek_preroll_ns: ns(t.seek_preroll_ns),
            bitstream: match c.nal_format {
                Some(NalFormat::AnnexB) => 8,
                Some(NalFormat::LengthPrefixed(n)) => n.into(),
                None => 0,
            },
            ..Default::default()
        };
        if !self.side.is_empty() {
            o.side_data_count = self.side.len() as _;
            o.side_data = self.side.as_ptr();
        }
        if !c.extradata.is_empty() {
            o.extradata = c.extradata.as_ptr();
            o.extradata_size = c.extradata.len() as _;
        }
        if let CodecId::Unknown(tag) = c.codec {
            o.fourcc = tag
        }
        if let CodecId::Pcm {
            bits,
            float,
            big_endian,
        } = c.codec
        {
            o.pcm_float = float.into();
            o.pcm_big_endian = big_endian.into();
            o.bits_per_sample = bits.into();
            if bits != 0 {
                o.valid |= 4096
            }
        }
        if let Some(v) = &c.video {
            o.width = v.width.into();
            o.height = v.height.into();
            if v.width != 0 {
                o.valid |= 1
            }
            if v.height != 0 {
                o.valid |= 2
            }
            if let Some(r) = v.frame_rate {
                o.valid |= 4;
                o.fps_num = r.num;
                o.fps_den = r.den
            }
            if let Some(r) = v.sample_aspect_ratio {
                o.valid |= 8;
                o.sar_num = r.num;
                o.sar_den = r.den
            }
            if let Some(f) = v.field_order {
                o.valid |= 16;
                o.field_order = match f {
                    FieldOrder::Progressive => 1,
                    FieldOrder::TopFirst => 2,
                    FieldOrder::BottomFirst => 3,
                    FieldOrder::Interlaced => 4,
                }
            }
            if let Some(r) = v.rotation_degrees {
                o.valid |= 32;
                o.rotation = r.into()
            }
            // MP4-D42, MKV-D46. Only these scalar fields can gain values.
            let v = current.unwrap_or(v);
            if let Some(x) = v.color {
                o.valid |= 64;
                o.primaries = x.primaries.into();
                o.transfer = x.transfer.into();
                o.matrix = x.matrix.into();
                if let Some(b) = x.full_range {
                    o.valid |= 128;
                    o.full_range = b.into()
                }
            }
            if let Some(m) = v.mastering_display {
                o.valid |= 256;
                // CAPI-D21. The C array starts with red.
                let [green, blue, red] = m.primaries_xy;
                for (pair, (x, y)) in o.mastering_xy.as_chunks_mut::<2>().0.iter_mut().zip([
                    red,
                    green,
                    blue,
                    m.white_point_xy,
                ]) {
                    pair.copy_from_slice(&[x, y])
                }
                o.max_luminance = m.max_luminance;
                o.min_luminance = m.min_luminance
            }
            if let Some(l) = v.content_light {
                o.valid |= 512;
                o.max_cll = l.max_cll.into();
                o.max_fall = l.max_fall.into()
            }
        }
        if let Some(a) = c.audio {
            if a.sample_rate != 0 {
                o.valid |= 1024;
                o.sample_rate = a.sample_rate
            }
            if a.channels != 0 {
                o.valid |= 2048;
                o.channels = a.channels.into()
            }
            if let Some(b) = a.bits_per_sample {
                o.valid |= 4096;
                o.bits_per_sample = b.into()
            }
            if let Some(p) = a.profile {
                o.valid |= 8192;
                o.profile = profile(p)
            }
        }
        o
    }
}
