// SPDX-License-Identifier: MPL-2.0 AND Apache-2.0
//
// Translated to Rust and modified from Apple's ALAC reference decoder
// (github.com/macosforge/alac, commit c38887c, codec/ALACDecoder.cpp and
// codec/ALACAudioTypes.h).
// Copyright (c) 2011 Apple Inc. All rights reserved.
// Licensed under the Apache License, Version 2.0 (see LICENSES/Apache-2.0.txt).

mod entropy;
mod mix;
mod prediction;
mod settings;

use crate::bits::Bits;
use crate::{AudioFormat, Codec, Decoder, Error};
use huitzil_core::{CodecId, Track};
use settings::Settings;

const ID_SCE: u64 = 0;
const ID_CPE: u64 = 1;
const ID_LFE: u64 = 3;
const ID_DSE: u64 = 4;
const ID_FIL: u64 = 6;
const ID_END: u64 = 7;

// WAVE speaker masks matching ALACChannelLayoutTags in ALACAudioTypes.h (AUD-D24).
const CHANNEL_LAYOUTS: [u32; 9] = [
    0, 0x004, // 1: C
    0x003, // 2: L R
    0x007, // 3: L R C
    0x107, // 4: L R C BC
    0x037, // 5: L R C BL BR
    0x03f, // 6: L R C LFE BL BR
    0x13f, // 7: L R C LFE BL BR BC
    0x0ff, // 8: L R C LFE BL BR FLC FRC
];

// Maps each ALAC bitstream channel index to its WAVE output slot (AUD-D24).
const WAVE_SLOTS: [[usize; 8]; 9] = [
    [0; 8],
    [0, 0, 0, 0, 0, 0, 0, 0], // C -> C
    [0, 1, 0, 0, 0, 0, 0, 0], // L R -> L R
    [2, 0, 1, 0, 0, 0, 0, 0], // C L R -> L R C
    [2, 0, 1, 3, 0, 0, 0, 0], // C L R Cs -> L R C BC
    [2, 0, 1, 3, 4, 0, 0, 0], // C L R Ls Rs -> L R C BL BR
    [2, 0, 1, 4, 5, 3, 0, 0], // C L R Ls Rs LFE -> L R C LFE BL BR
    [2, 0, 1, 4, 5, 6, 3, 0], // C L R Ls Rs Cs LFE -> L R C LFE BL BR BC
    [2, 6, 7, 0, 1, 4, 5, 3], // C Lc Rc L R Ls Rs LFE -> L R C LFE BL BR FLC FRC
];

pub(super) struct Alac;

impl Codec for Alac {
    fn name(&self) -> &str {
        "alac"
    }
    fn supports(&self, track: &Track) -> bool {
        track.codec.codec == CodecId::Alac
    }
    fn decoder(&self, track: &Track) -> Result<Box<dyn Decoder>, Error> {
        let cfg = Settings::parse(&track.codec.extradata).ok_or(Error::Unsupported)?;
        let n = cfg.frame_length as usize;
        let ch = usize::from(cfg.channels);
        let mut mix_u = Vec::new();
        let mut mix_v = Vec::new();
        let mut predictor = Vec::new();
        let mut shift_buf = Vec::new();
        let mut planes = Vec::new();
        mix_u.try_reserve_exact(n).map_err(|_| Error::Allocation)?;
        mix_v.try_reserve_exact(n).map_err(|_| Error::Allocation)?;
        predictor
            .try_reserve_exact(n)
            .map_err(|_| Error::Allocation)?;
        shift_buf
            .try_reserve_exact(n * 2)
            .map_err(|_| Error::Allocation)?;
        if ch > 1 {
            planes
                .try_reserve_exact(n * ch)
                .map_err(|_| Error::Allocation)?;
        }
        Ok(Box::new(Frames {
            cfg,
            format: AudioFormat {
                sample_rate: cfg.sample_rate,
                channels: u16::from(cfg.channels),
                layout: CHANNEL_LAYOUTS[ch],
            },
            scale: 1.0 / (1i64 << (cfg.bit_depth - 1)) as f32,
            mix_u,
            mix_v,
            predictor,
            shift_buf,
            planes,
        }))
    }
}

struct Frames {
    cfg: Settings,
    format: AudioFormat,
    scale: f32,
    mix_u: Vec<i32>,
    mix_v: Vec<i32>,
    predictor: Vec<i32>,
    shift_buf: Vec<u16>,
    planes: Vec<i32>,
}

struct PredictorParams {
    mode: u8,
    den_shift: u8,
    pb_factor: u8,
    order: usize,
    coefs: [i16; 32],
}

fn read_predictor(b: &mut Bits<'_>) -> Option<PredictorParams> {
    let h1 = b.read(8)? as u8;
    let h2 = b.read(8)? as u8;
    let order = usize::from(h2 & 0x1f);
    let mut coefs = [0i16; 32];
    for c in &mut coefs[..order] {
        *c = b.read(16)? as i16;
    }
    Some(PredictorParams {
        mode: h1 >> 4,
        den_shift: h1 & 0x0f,
        pb_factor: h2 >> 5,
        order,
        coefs,
    })
}

fn read_element_header(b: &mut Bits<'_>, default_len: u32) -> Option<(u8, bool, u32)> {
    let _instance_tag = b.read(4)?;
    if b.read(12)? != 0 {
        return None;
    }
    let flags = b.read(4)? as u8;
    let partial = (flags >> 3) != 0;
    let bytes_shifted = (flags >> 1) & 0x03;
    if bytes_shifted == 3 {
        return None;
    }
    let escape = (flags & 1) != 0;
    let samples = if partial {
        let n = b.read(32)? as u32;
        if n == 0 || n > default_len {
            return None;
        }
        n
    } else {
        default_len
    };
    Some((bytes_shifted, escape, samples))
}

fn read_escape_sample(b: &mut Bits<'_>, bit_depth: u32) -> Option<i32> {
    let shift = 32 - bit_depth;
    let v = b.read(bit_depth)? as i32;
    Some(v.wrapping_shl(shift) >> shift)
}

fn read_shift_values(b: &mut Bits<'_>, out: &mut [u16], bytes_shifted: u8) -> Option<()> {
    let bits = u32::from(bytes_shifted) * 8;
    for s in out {
        *s = b.read(bits)? as u16;
    }
    Some(())
}

impl Frames {
    fn decode_channel(
        &mut self,
        b: &mut Bits<'_>,
        params: &PredictorParams,
        chan_bits: u32,
        num: usize,
        dst_is_v: bool,
    ) -> Option<()> {
        let pb = (u32::from(self.cfg.pb) * u32::from(params.pb_factor)) / 4;
        self.predictor.resize(num, 0);
        entropy::decode_residuals(
            b,
            &mut self.predictor,
            u32::from(self.cfg.mb),
            pb,
            u32::from(self.cfg.kb),
            chan_bits,
        )?;
        let out = if dst_is_v {
            self.mix_v.resize(num, 0);
            &mut self.mix_v[..num]
        } else {
            self.mix_u.resize(num, 0);
            &mut self.mix_u[..num]
        };
        if params.mode != 0 {
            prediction::predict_running_sum(&mut self.predictor[..num], chan_bits);
        }
        prediction::predict(
            &self.predictor[..num],
            out,
            &params.coefs[..params.order],
            chan_bits,
            u32::from(params.den_shift),
        );
        Some(())
    }

    fn decode_packet(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<(), Error> {
        let mut b = Bits::new(data);
        let channels = usize::from(self.cfg.channels);
        let slots = WAVE_SLOTS[channels];
        let mut ch_index = 0usize;
        let mut frame_samples = 0usize;
        let mut direct_written = false;

        while ch_index < channels {
            let tag = b.read(3).ok_or(Error::Damaged)?;
            match tag {
                ID_SCE | ID_LFE => {
                    let (mut bytes_shifted, escape, samples) =
                        read_element_header(&mut b, self.cfg.frame_length).ok_or(Error::Damaged)?;
                    let num = samples as usize;
                    if ch_index == 0 {
                        frame_samples = num;
                        if channels > 1 {
                            self.planes.resize(num * channels, 0);
                        }
                    } else if num != frame_samples {
                        return Err(Error::Damaged);
                    }

                    if !escape {
                        let shift_bits_width = bytes_shifted * 8;
                        if shift_bits_width >= self.cfg.bit_depth {
                            return Err(Error::Damaged);
                        }
                        let chan_bits = u32::from(self.cfg.bit_depth - shift_bits_width);
                        let _mix_bits = b.read(8).ok_or(Error::Damaged)?;
                        let _mix_res = b.read(8).ok_or(Error::Damaged)?;
                        let params = read_predictor(&mut b).ok_or(Error::Damaged)?;

                        let mut shift_reader = b;
                        if bytes_shifted != 0 {
                            b.skip(usize::from(shift_bits_width) * num)
                                .ok_or(Error::Damaged)?;
                        }
                        self.decode_channel(&mut b, &params, chan_bits, num, false)
                            .ok_or(Error::Damaged)?;
                        if bytes_shifted != 0 {
                            self.shift_buf.resize(num, 0);
                            read_shift_values(
                                &mut shift_reader,
                                &mut self.shift_buf[..num],
                                bytes_shifted,
                            )
                            .ok_or(Error::Damaged)?;
                        }
                    } else {
                        if bytes_shifted != 0 {
                            return Err(Error::Damaged);
                        }
                        self.mix_u.resize(num, 0);
                        let depth = u32::from(self.cfg.bit_depth);
                        for s in &mut self.mix_u[..num] {
                            *s = read_escape_sample(&mut b, depth).ok_or(Error::Damaged)?;
                        }
                        bytes_shifted = 0;
                    }

                    if channels == 1 {
                        out.try_reserve_exact(num).map_err(|_| Error::Allocation)?;
                        mix::write_mono_f32(
                            &self.mix_u[..num],
                            &self.shift_buf,
                            bytes_shifted,
                            self.cfg.bit_depth,
                            self.scale,
                            out,
                        );
                        direct_written = true;
                    } else {
                        let slot = slots[ch_index];
                        mix::finalize_mono(
                            &self.mix_u[..num],
                            &self.shift_buf,
                            bytes_shifted,
                            self.cfg.bit_depth,
                            &mut self.planes[slot * num..(slot + 1) * num],
                        );
                    }
                    ch_index += 1;
                }
                ID_CPE => {
                    if ch_index + 2 > channels {
                        return Err(Error::Damaged);
                    }
                    let (mut bytes_shifted, escape, samples) =
                        read_element_header(&mut b, self.cfg.frame_length).ok_or(Error::Damaged)?;
                    let num = samples as usize;
                    if ch_index == 0 {
                        frame_samples = num;
                        if channels > 2 {
                            self.planes.resize(num * channels, 0);
                        }
                    } else if num != frame_samples {
                        return Err(Error::Damaged);
                    }

                    let (mix_bits, mix_res) = if !escape {
                        let shift_bits_width = bytes_shifted * 8;
                        if shift_bits_width >= self.cfg.bit_depth {
                            return Err(Error::Damaged);
                        }
                        let chan_bits = u32::from(self.cfg.bit_depth - shift_bits_width) + 1;
                        if chan_bits > 32 {
                            return Err(Error::Damaged);
                        }
                        let mix_bits = b.read(8).ok_or(Error::Damaged)? as u8;
                        let mix_res = b.read(8).ok_or(Error::Damaged)? as i8;
                        if mix_res != 0 && mix_bits > 31 {
                            return Err(Error::Damaged);
                        }
                        let params_u = read_predictor(&mut b).ok_or(Error::Damaged)?;
                        let params_v = read_predictor(&mut b).ok_or(Error::Damaged)?;

                        let mut shift_reader = b;
                        if bytes_shifted != 0 {
                            b.skip(usize::from(shift_bits_width) * 2 * num)
                                .ok_or(Error::Damaged)?;
                        }
                        self.decode_channel(&mut b, &params_u, chan_bits, num, false)
                            .ok_or(Error::Damaged)?;
                        self.decode_channel(&mut b, &params_v, chan_bits, num, true)
                            .ok_or(Error::Damaged)?;
                        if bytes_shifted != 0 {
                            self.shift_buf.resize(num * 2, 0);
                            read_shift_values(
                                &mut shift_reader,
                                &mut self.shift_buf[..num * 2],
                                bytes_shifted,
                            )
                            .ok_or(Error::Damaged)?;
                        }
                        (mix_bits, mix_res)
                    } else {
                        if bytes_shifted != 0 {
                            return Err(Error::Damaged);
                        }
                        self.mix_u.resize(num, 0);
                        self.mix_v.resize(num, 0);
                        let depth = u32::from(self.cfg.bit_depth);
                        for i in 0..num {
                            self.mix_u[i] =
                                read_escape_sample(&mut b, depth).ok_or(Error::Damaged)?;
                            self.mix_v[i] =
                                read_escape_sample(&mut b, depth).ok_or(Error::Damaged)?;
                        }
                        bytes_shifted = 0;
                        (0, 0)
                    };

                    if channels == 2 && ch_index == 0 {
                        out.try_reserve_exact(num * 2)
                            .map_err(|_| Error::Allocation)?;
                        mix::write_stereo_f32(
                            &self.mix_u[..num],
                            &self.mix_v[..num],
                            &self.shift_buf,
                            bytes_shifted,
                            mix_bits,
                            mix_res,
                            self.cfg.bit_depth,
                            self.scale,
                            out,
                        );
                        direct_written = true;
                    } else {
                        let slot_l = slots[ch_index];
                        let slot_r = slots[ch_index + 1];
                        let (dst_l, dst_r) =
                            split_two_planes(&mut self.planes, num, slot_l, slot_r);
                        mix::unmix_pair(
                            &self.mix_u[..num],
                            &self.mix_v[..num],
                            &self.shift_buf,
                            bytes_shifted,
                            mix_bits,
                            mix_res,
                            self.cfg.bit_depth,
                            dst_l,
                            dst_r,
                        );
                    }
                    ch_index += 2;
                }
                ID_DSE => {
                    let _tag = b.read(4).ok_or(Error::Damaged)?;
                    let align = b.read(1).ok_or(Error::Damaged)?;
                    let mut count = b.read(8).ok_or(Error::Damaged)? as usize;
                    if count == 255 {
                        count += b.read(8).ok_or(Error::Damaged)? as usize;
                    }
                    if align != 0 {
                        b.byte_align();
                    }
                    b.skip(count * 8).ok_or(Error::Damaged)?;
                }
                ID_FIL => {
                    let mut count = b.read(4).ok_or(Error::Damaged)? as usize;
                    if count == 15 {
                        count = count + b.read(8).ok_or(Error::Damaged)? as usize - 1;
                    }
                    b.skip(count * 8).ok_or(Error::Damaged)?;
                }
                ID_END => {
                    b.byte_align();
                    break;
                }
                _ => return Err(Error::Damaged),
            }
        }

        if ch_index != channels {
            return Err(Error::Damaged);
        }
        if !direct_written {
            let total = frame_samples * channels;
            out.try_reserve_exact(total)
                .map_err(|_| Error::Allocation)?;
            interleave(
                &self.planes[..total],
                frame_samples,
                channels,
                self.scale,
                out,
            );
        }
        Ok(())
    }
}

fn split_two_planes(
    planes: &mut [i32],
    count: usize,
    a: usize,
    b: usize,
) -> (&mut [i32], &mut [i32]) {
    debug_assert_ne!(a, b);
    if a < b {
        let (left, right) = planes.split_at_mut(b * count);
        (&mut left[a * count..(a + 1) * count], &mut right[..count])
    } else {
        let (left, right) = planes.split_at_mut(a * count);
        (&mut right[..count], &mut left[b * count..(b + 1) * count])
    }
}

// Short blocks keep the part of the output that all channels write to in L1 cache.
fn interleave(planes: &[i32], count: usize, channels: usize, scale: f32, out: &mut Vec<f32>) {
    const BLOCK: usize = 64;
    out.resize(planes.len(), 0.0);
    for (n, block) in out.chunks_mut(BLOCK * channels).enumerate() {
        for (i, plane) in planes.chunks_exact(count).enumerate() {
            for (frame, &v) in block.chunks_exact_mut(channels).zip(&plane[n * BLOCK..]) {
                frame[i] = v as f32 * scale;
            }
        }
    }
}

impl Decoder for Frames {
    fn reset(&mut self) {}
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        out.clear();
        if let Err(e) = self.decode_packet(data, out) {
            out.clear();
            return Err(e);
        }
        Ok(self.format)
    }
}

#[cfg(test)]
mod tests;
