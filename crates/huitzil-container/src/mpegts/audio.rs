// SPDX-License-Identifier: MPL-2.0
//! Framed audio splitting, per-codec frame header parsing, and untagged payload sniffing.
//!
//! Implements rules TS-D12, TS-D28, and TS-D29 (TS-B12, TS-B28, TS-B29).

use super::bits::BitReader;
use crate::audio_frames::*;
use std::collections::VecDeque;

use huitzil_core::{AudioParams, CodecId};

/// Open choice (§9): maximum non-major-sync TrueHD frames dropped after a seek
/// before giving up on waiting for a major sync (TS-D29 / TS-B29).
pub(crate) const TRUEHD_POST_SEEK_DROP_LIMIT: usize = 64;

/// A completed framed audio packet emitted by [`AudioFramer`].
#[derive(Debug)]
pub(crate) struct AudioFrame {
    pub(crate) data: super::Payload,
    pub(crate) pts: Option<i64>,
    pub(crate) dts: Option<i64>,
    pub(crate) duration: i64,
    pub(crate) pos: u64,
    pub(crate) keyframe: bool,
    #[allow(dead_code)]
    pub(crate) corrupt: bool,
}

/// Optional codec/metadata updates discovered from audio frame headers.
#[derive(Debug, Default)]
pub(crate) struct AudioUpdates {
    pub(crate) refined_codec: Option<CodecId>,
    pub(crate) params: Option<AudioParams>,
    pub(crate) extradata: Option<Vec<u8>>,
}

/// Sniffs untagged `stream_type = 0x06` or non-HDMV `0x82`/`0x83`/`0x85`/`0x8A` payload (TS-D12 / TS-B12).
pub(crate) fn sniff_audio_codec(stream_type: u8, payload: &[u8]) -> Option<CodecId> {
    if stream_type == 0x06 {
        // Check DTS, AC-3/E-AC-3, ADTS AAC
        if payload.len() >= 4 && payload[0..4] == [0x7F, 0xFE, 0x80, 0x01] {
            return Some(CodecId::Dts);
        }
        if payload.len() >= 6 && payload[0] == 0x0B && payload[1] == 0x77 {
            let bsid = payload[5] >> 3;
            if bsid <= 10 {
                return Some(CodecId::Ac3);
            } else if bsid <= 16 {
                return Some(CodecId::Eac3);
            }
        }
        if payload.len() >= 7 && payload[0] == 0xFF && (payload[1] & 0xF6) == 0xF0 {
            return Some(CodecId::Aac);
        }
        return None;
    }
    if stream_type == 0x83 {
        if payload.len() >= 8 && payload[4..8] == [0xF8, 0x72, 0x6F, 0xBA] {
            return Some(CodecId::TrueHd);
        }
        return None;
    }
    if matches!(stream_type, 0x82 | 0x85 | 0x8A) {
        if payload.len() >= 10 && parse_dts_frame(payload).is_some() {
            return Some(CodecId::Dts);
        }
        return None;
    }
    None
}

#[derive(Debug, Clone)]
struct PesMeta {
    start: usize,
    end: usize,
    pts: Option<i64>,
    pos: u64,
    corrupt: bool,
    consumed: bool,
}

/// Returns whether this codec uses the 1-frame hold behaviour (TS-D28 / TS-B28).
pub(crate) fn uses_frame_hold(codec: CodecId) -> bool {
    matches!(codec, CodecId::Ac3 | CodecId::Eac3 | CodecId::Dts)
}

/// Returns whether this codec is handled by [`AudioFramer`].
pub(crate) fn is_framed_audio(codec: CodecId) -> bool {
    matches!(
        codec,
        CodecId::Aac
            | CodecId::AacLatm
            | CodecId::Ac3
            | CodecId::Eac3
            | CodecId::Mp1
            | CodecId::Mp2
            | CodecId::Mp3
            | CodecId::Dts
            | CodecId::Opus
            | CodecId::TrueHd
    )
}

const DTS_CORE_SYNC: [u8; 4] = [0x7F, 0xFE, 0x80, 0x01];

/// First byte of every frame. `None`: TrueHD minor units have no sync word.
fn frame_start_byte(codec: CodecId) -> Option<u8> {
    match codec {
        CodecId::Aac | CodecId::Mp1 | CodecId::Mp2 | CodecId::Mp3 => Some(0xFF),
        CodecId::AacLatm => Some(0x56),
        CodecId::Ac3 | CodecId::Eac3 => Some(0x0B),
        CodecId::Dts | CodecId::Opus => Some(0x7F),
        _ => None,
    }
}

/// Framed audio splitter with running timestamp accumulator (TS-D28, TS-D29).
#[derive(Debug)]
pub(crate) struct AudioFramer {
    codec: CodecId,
    buf: super::AssemblyBuffer,
    spans: VecDeque<PesMeta>,
    /// Bytes of 255 already read in the size field of an incomplete Opus header at the buffer's start.
    opus_size_run: usize,
    /// Running timestamp anchor: `(base_pts, accumulated_samples, sample_rate)`.
    ts_base: Option<i64>,
    ts_samples: u64,
    sample_rate: u32,
    channels: u16,
    /// Optional held frame for AC-3, E-AC-3, DTS (TS-D28).
    held: Option<AudioFrame>,
    /// TS-D49. The beginning of an extension substream that belongs to the held DTS frame.
    extension: Vec<u8>,
    /// TrueHD post-seek major-sync wait state (TS-D29).
    truehd_wait_major_sync: bool,
    truehd_dropped: usize,
    truehd_saved_pts: Option<i64>,
    truehd_saved_pos: Option<u64>,
    /// Last TrueHD major sync samples/rate.
    truehd_samples: u64,
    truehd_rate: u32,
    /// Look for the profile in each frame. Nobody asks for it any more once the tracks are fixed.
    pub(crate) inspect: bool,
}

impl AudioFramer {
    pub(crate) fn new(codec: CodecId) -> Self {
        Self {
            codec,
            buf: super::AssemblyBuffer::default(),
            spans: VecDeque::new(),
            opus_size_run: 0,
            ts_base: None,
            ts_samples: 0,
            sample_rate: if codec == CodecId::Opus { 48_000 } else { 0 },
            channels: 0,
            held: None,
            extension: Vec::new(),
            truehd_wait_major_sync: false,
            truehd_dropped: 0,
            truehd_saved_pts: None,
            truehd_saved_pos: None,
            truehd_samples: 40,
            truehd_rate: 48_000,
            inspect: true,
        }
    }

    pub(crate) fn set_codec(&mut self, codec: CodecId) {
        self.codec = codec;
    }

    pub(crate) fn reset(&mut self, after_seek: bool) {
        self.buf.clear();
        self.spans.clear();
        self.opus_size_run = 0;
        self.ts_base = None;
        self.ts_samples = 0;
        self.held = None;
        self.extension.clear();
        self.truehd_wait_major_sync = after_seek && self.codec == CodecId::TrueHd;
        self.truehd_dropped = 0;
        self.truehd_saved_pts = None;
        self.truehd_saved_pos = None;
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.buf.len() + self.extension.len() + self.held.as_ref().map_or(0, |h| h.data.len)
    }

    /// Pushes a PES payload into `out` and returns codec/param updates.
    pub(crate) fn push_into(
        &mut self,
        allocator: &mut impl huitzil_core::Allocator,
        payload: &[u8],
        pts: Option<i64>,
        pos: u64,
        corrupt: bool,
        out: &mut Vec<AudioFrame>,
    ) -> AudioUpdates {
        let mut updates = AudioUpdates::default();

        let Some(payload) = self.join_extension(allocator, payload, corrupt, &mut updates) else {
            return updates;
        };

        // Release previously held frame when a new PES arrives (TS-D28 / TS-B28).
        if let Some(h) = self.held.take() {
            if self.codec == CodecId::Dts {
                self.update_profile(&h, &mut updates);
            }
            out.push(h);
        }

        if payload.is_empty() {
            return updates;
        }

        let start = self.buf.len();
        self.buf.extend_from_slice(payload);
        let end = self.buf.len();
        self.spans.push_back(PesMeta {
            start,
            end,
            pts,
            pos,
            corrupt,
            consumed: false,
        });

        let before = out.len();
        while let ParseStep::Frame(frame) = self.try_parse_next(allocator, &mut updates) {
            out.push(frame);
        }

        if uses_frame_hold(self.codec) && out.len() > before {
            // Hold the last frame of this PES until the next PES or EOF (TS-D28).
            self.held = out.pop();
        }

        updates
    }

    #[cfg(test)]
    pub(crate) fn push(
        &mut self,
        allocator: &mut impl huitzil_core::Allocator,
        payload: &[u8],
        pts: Option<i64>,
        pos: u64,
        corrupt: bool,
    ) -> (Vec<AudioFrame>, AudioUpdates) {
        let mut out = Vec::new();
        let updates = self.push_into(allocator, payload, pts, pos, corrupt, &mut out);
        (out, updates)
    }

    /// Flushes any held frame at EOF (TS-D18, TS-D28).
    pub(crate) fn flush(&mut self) -> Vec<AudioFrame> {
        let mut out = Vec::new();
        if let Some(h) = self.held.take() {
            out.push(h);
        }
        out
    }

    /// TS-D49. Blu-ray sends the extension substream of a DTS frame, its HD part, in a PES of its own behind that
    /// of the core. It belongs into the held frame. Gives back what is left for the parser, nothing if all belongs
    /// to the held frame.
    fn join_extension<'a>(
        &mut self,
        allocator: &mut impl huitzil_core::Allocator,
        payload: &'a [u8],
        corrupt: bool,
        updates: &mut AudioUpdates,
    ) -> Option<&'a [u8]> {
        if self.codec != CodecId::Dts || self.held.is_none() {
            return Some(payload);
        }
        if self.extension.is_empty() {
            if !self.buf.is_empty() || !payload.starts_with(&DTS_EXTENSION_SYNC) {
                return Some(payload);
            }
        } else if payload.starts_with(&DTS_CORE_SYNC) {
            // The rest of the extension was lost. The core plays without it.
            self.extension.clear();
            return Some(payload);
        }
        let before = self.extension.len();
        self.extension.extend_from_slice(payload);
        if self.extension.len() < 10 {
            return None;
        }
        // A length that ends in front of this payload is wrong, or an earlier one would have completed it.
        let length = dts_extension_len(&self.extension).filter(|&len| len >= 10 && len > before);
        let Some(len) = length else {
            self.extension.clear();
            return Some(payload);
        };
        let rest = self.extension.len().checked_sub(len)?;
        let held = self.held.as_mut()?;
        if let Ok(core) = &held.data.buffer {
            let frame = [core.as_slice(), &self.extension[..len]].concat();
            held.data = super::Payload::copy(allocator, &frame);
            held.corrupt |= corrupt;
        }
        self.extension.clear();
        if let Some(held) = self.held.take() {
            self.update_profile(&held, updates);
            self.held = Some(held);
        }
        (rest > 0).then(|| &payload[payload.len() - rest..])
    }

    /// TS-D44. The profile of a whole DTS frame, extension included.
    fn update_profile(&self, frame: &AudioFrame, updates: &mut AudioUpdates) {
        if !self.inspect || self.sample_rate == 0 || self.channels == 0 {
            return;
        }
        if let Ok(data) = &frame.data.buffer {
            updates.params = Some(AudioParams {
                profile: merge_profile(
                    updates.params,
                    crate::audio_profile(self.codec, data.as_slice()),
                ),
                sample_rate: self.sample_rate,
                channels: self.channels,
                bits_per_sample: None,
            });
        }
    }

    fn try_parse_next(
        &mut self,
        allocator: &mut impl huitzil_core::Allocator,
        updates: &mut AudioUpdates,
    ) -> ParseStep {
        // Scan for sync word and parse one frame.
        let mut skip = 0usize;
        while skip < self.buf.len() {
            let mut slice = &self.buf[skip..];
            if let Some(first) = frame_start_byte(self.codec)
                && slice[0] != first
            {
                let Some(next) = memchr::memchr(first, slice) else {
                    break;
                };
                skip += next;
                slice = &slice[next..];
            }
            let mut opus_size_run = std::mem::take(&mut self.opus_size_run);
            super::count_steps(1);
            let parsed = match self.codec {
                CodecId::Aac => parse_adts_frame(slice),
                CodecId::AacLatm => parse_latm_frame(slice),
                CodecId::Ac3 | CodecId::Eac3 => parse_ac3_eac3_frame(slice),
                CodecId::Mp1 | CodecId::Mp2 | CodecId::Mp3 => parse_mpeg_audio_frame(slice),
                CodecId::Dts => parse_dts_frame(slice),
                CodecId::Opus => parse_opus_ts_frame(slice, &mut opus_size_run),
                CodecId::TrueHd => parse_truehd_frame(slice, self.truehd_rate, self.truehd_samples),
                _ => return ParseStep::NeedMore,
            };

            match parsed {
                Some(FrameMatch::NeedMore) => {
                    if skip > 0 {
                        self.drain_prefix(skip);
                    }
                    self.opus_size_run = opus_size_run;
                    return ParseStep::NeedMore;
                }
                Some(FrameMatch::Complete(info)) => {
                    if skip > 0 {
                        self.drain_prefix(skip);
                    }
                    let frame_len = info.total_len;
                    let payload_bytes =
                        super::Payload::copy(allocator, &self.buf[info.payload_offset..frame_len]);

                    // Determine metadata from the PES containing byte 0 of this frame.
                    let (pes_pts, frame_pos, frame_corrupt) = self.take_meta_for_frame(frame_len);

                    // Update codec / sample_rate / channels / extradata.
                    if let Some(rc) = info.refined_codec
                        && rc != self.codec
                    {
                        self.codec = rc;
                        updates.refined_codec = Some(rc);
                    }
                    if info.sample_rate > 0 {
                        self.sample_rate = info.sample_rate;
                        if self.codec == CodecId::TrueHd {
                            self.truehd_rate = info.sample_rate;
                            self.truehd_samples = info.samples;
                        }
                    }
                    if info.channels > 0 {
                        self.channels = info.channels;
                    }
                    // TS-D49. An extension may still follow in the next PES.
                    let open_end = self.codec == CodecId::Dts && frame_len == self.buf.len();
                    if self.sample_rate > 0 && self.channels > 0 {
                        updates.params = Some(AudioParams {
                            // TS-D44, TS-D45: inspect only the buffered access unit.
                            profile: merge_profile(
                                updates.params,
                                (self.inspect && !open_end)
                                    .then(|| {
                                        crate::audio_profile(
                                            self.codec,
                                            &self.buf[info.payload_offset..frame_len],
                                        )
                                    })
                                    .flatten(),
                            ),
                            sample_rate: self.sample_rate,
                            channels: self.channels,
                            bits_per_sample: None,
                        });
                    }
                    if let Some(ed) = info.extradata {
                        updates.extradata = Some(ed);
                    }

                    let sr = if info.sample_rate > 0 {
                        info.sample_rate
                    } else {
                        self.sample_rate
                    };

                    // Running timestamp without drift on samples/sample_rate grid (TS-D28).
                    let frame_pts = if let Some(p) = pes_pts {
                        self.ts_base = Some(p);
                        self.ts_samples = info.samples;
                        Some(p)
                    } else if let Some(base) = self.ts_base {
                        let p = if sr > 0 {
                            base + ((self.ts_samples * 90_000) / u64::from(sr)) as i64
                        } else {
                            base
                        };
                        self.ts_samples = self.ts_samples.saturating_add(info.samples);
                        Some(p)
                    } else {
                        None
                    };

                    let duration = if sr > 0 {
                        ((info.samples * 90_000) / u64::from(sr)) as i64
                    } else {
                        0
                    };

                    self.drain_prefix(frame_len);

                    // TrueHD post-seek major-sync wait (TS-D29 / TS-B29).
                    if self.truehd_wait_major_sync {
                        if !info.keyframe {
                            if self.truehd_saved_pts.is_none() {
                                self.truehd_saved_pts = frame_pts;
                                self.truehd_saved_pos = Some(frame_pos);
                            }
                            self.truehd_dropped += 1;
                            if self.truehd_dropped < TRUEHD_POST_SEEK_DROP_LIMIT {
                                skip = 0;
                                continue;
                            }
                            self.truehd_wait_major_sync = false;
                        } else {
                            self.truehd_wait_major_sync = false;
                            let inherited_pts = self.truehd_saved_pts.take().or(frame_pts);
                            let inherited_pos = self.truehd_saved_pos.take().unwrap_or(frame_pos);
                            return ParseStep::Frame(AudioFrame {
                                data: payload_bytes,
                                pts: inherited_pts,
                                dts: inherited_pts,
                                duration,
                                pos: inherited_pos,
                                keyframe: true,
                                corrupt: frame_corrupt,
                            });
                        }
                    }

                    return ParseStep::Frame(AudioFrame {
                        data: payload_bytes,
                        pts: frame_pts,
                        dts: frame_pts,
                        duration,
                        pos: frame_pos,
                        keyframe: info.keyframe,
                        corrupt: frame_corrupt,
                    });
                }
                None => {
                    skip += 1;
                }
            }
        }
        // No valid sync found in buffer; keep up to 4 trailing bytes in case a sync word straddles.
        let keep = self.buf.len().min(4);
        let drop_n = self.buf.len() - keep;
        if drop_n > 0 {
            self.drain_prefix(drop_n);
        }
        ParseStep::NeedMore
    }

    fn take_meta_for_frame(&mut self, frame_len: usize) -> (Option<i64>, u64, bool) {
        let mut corrupt = false;
        for s in &self.spans {
            if s.corrupt && s.start < frame_len && s.end > 0 {
                corrupt = true;
            }
        }
        for s in &mut self.spans {
            if s.start == 0 && s.end > 0 {
                if !s.consumed {
                    s.consumed = true;
                    return (s.pts, s.pos, corrupt);
                }
                return (None, s.pos, corrupt);
            }
            if s.start < frame_len && s.end > 0 {
                if !s.consumed {
                    s.consumed = true;
                    return (s.pts, s.pos, corrupt);
                }
                return (None, s.pos, corrupt);
            }
        }
        (None, 0, corrupt)
    }

    fn drain_prefix(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        self.buf.consume(n);
        while let Some(front) = self.spans.front() {
            if front.end <= n {
                self.spans.pop_front();
            } else {
                break;
            }
        }
        for s in &mut self.spans {
            s.start = s.start.saturating_sub(n);
            s.end = s.end.saturating_sub(n);
        }
    }
}

enum ParseStep {
    Frame(AudioFrame),
    NeedMore,
}

/// AAC / LATM (LOAS) frame parser (TS-D29 / TS-B29).
fn parse_latm_frame(data: &[u8]) -> Option<FrameMatch> {
    if data.len() < 3 {
        if data[0] == 0x56 && (data.len() == 1 || (data[1] & 0xE0) == 0xE0) {
            return Some(FrameMatch::NeedMore);
        }
        return None;
    }
    if data[0] != 0x56 || (data[1] & 0xE0) != 0xE0 {
        return None;
    }
    let payload_len = (usize::from(data[1] & 0x1F) << 8) | usize::from(data[2]);
    let total_len = 3 + payload_len;
    if data.len() < total_len {
        return Some(FrameMatch::NeedMore);
    }
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut extradata = None;
    if payload_len >= 4 {
        let pay = &data[3..total_len];
        // useSameStreamMux == 0 -> parse minimal StreamMuxConfig for AudioSpecificConfig.
        if (pay[0] & 0x80) == 0
            && let Some((sr, ch, asc)) = parse_latm_asc(pay)
        {
            sample_rate = sr;
            channels = ch;
            extradata = Some(asc);
        }
    }
    Some(FrameMatch::Complete(FrameInfo {
        total_len,
        payload_offset: 0,
        sample_rate,
        channels,
        samples: 1024,
        keyframe: true,
        refined_codec: None,
        extradata,
    }))
}

fn parse_latm_asc(pay: &[u8]) -> Option<(u32, u16, Vec<u8>)> {
    // Minimal bitstream reader for audioMuxVersion=0, allStreamsSameTimeFraming=1, numSubFrames=0, numProgram=0, numLayer=0.
    let mut br = BitReader::new(pay);
    let _use_same = br.read_bits(1)?;
    let audio_mux_version = br.read_bits(1)?;
    if audio_mux_version != 0 {
        return None;
    }
    let _all_same = br.read_bits(1)?;
    let _num_subframes = br.read_bits(6)?;
    let _num_program = br.read_bits(4)?;
    let _num_layer = br.read_bits(3)?;
    // AudioSpecificConfig: audioObjectType (5), samplingFrequencyIndex (4), channelConfiguration (4)
    let aot = br.read_bits(5)?;
    let sf_idx = br.read_bits(4)? as usize;
    const SR: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let sr = *SR.get(sf_idx)?;
    let ch_cfg = br.read_bits(4)?;
    let ch: u16 = match ch_cfg {
        1..=6 => ch_cfg as u16,
        7 => 8,
        _ => 2,
    };
    let b0 = ((aot as u8) << 3) | ((sf_idx as u8) >> 1);
    let b1 = (((sf_idx as u8) & 1) << 7) | ((ch_cfg as u8) << 3);
    Some((sr, ch, vec![b0, b1]))
}

/// Opus-in-TS access-unit parser (TS-D29 / TS-B29). `size_run` counts the size bytes of 255
/// that an earlier call with less data already read.
fn parse_opus_ts_frame(data: &[u8], size_run: &mut usize) -> Option<FrameMatch> {
    if data.len() < 3 {
        if data[0] == 0x7F && (data.len() == 1 || (data[1] & 0xE0) == 0xE0) {
            return Some(FrameMatch::NeedMore);
        }
        return None;
    }
    if data[0] != 0x7F || (data[1] & 0xE0) != 0xE0 {
        return None;
    }
    let start_trim_flag = (data[1] & 0x10) != 0;
    let end_trim_flag = (data[1] & 0x08) != 0;
    let control_ext_flag = (data[1] & 0x04) != 0;

    let mut pos = 2 + *size_run;
    let mut payload_size = 255 * *size_run;
    loop {
        if pos >= data.len() {
            return Some(FrameMatch::NeedMore);
        }
        super::count_steps(1);
        let b = usize::from(data[pos]);
        pos += 1;
        payload_size += b;
        if b != 255 {
            break;
        }
        *size_run += 1;
    }
    if start_trim_flag {
        pos += 2;
    }
    if end_trim_flag {
        pos += 2;
    }
    if control_ext_flag {
        if pos >= data.len() {
            return Some(FrameMatch::NeedMore);
        }
        let ext_len = usize::from(data[pos]);
        pos += 1 + ext_len;
    }
    let total_len = pos.saturating_add(payload_size);
    if data.len() < total_len {
        return Some(FrameMatch::NeedMore);
    }
    let samples = if payload_size > 0 {
        opus_packet_samples(&data[pos..total_len])
    } else {
        960
    };
    Some(FrameMatch::Complete(FrameInfo {
        total_len,
        payload_offset: pos, // strip control header
        sample_rate: 48_000,
        channels: 0,
        samples,
        keyframe: true,
        refined_codec: None,
        extradata: None,
    }))
}

/// Computes sample count at 48 kHz from an Opus packet TOC byte (RFC 6716 §3.1 Table 2).
fn opus_packet_samples(pkt: &[u8]) -> u64 {
    if pkt.is_empty() {
        return 960;
    }
    let toc = pkt[0];
    let config = toc >> 3;
    let frame_samples: u64 = match config {
        // SILK-only (NB 0..3, MB 4..7, WB 8..11): 10, 20, 40, 60 ms
        0 | 4 | 8 => 480,   // 10 ms
        1 | 5 | 9 => 960,   // 20 ms
        2 | 6 | 10 => 1920, // 40 ms
        3 | 7 | 11 => 2880, // 60 ms
        // Hybrid (SWB 12..13, FB 14..15): 10, 20 ms
        12 | 14 => 480, // 10 ms
        13 | 15 => 960, // 20 ms
        // CELT-only (NB 16..19, WB 20..23, SWB 24..27, FB 28..31): 2.5, 5, 10, 20 ms
        16 | 20 | 24 | 28 => 120, // 2.5 ms
        17 | 21 | 25 | 29 => 240, // 5 ms
        18 | 22 | 26 | 30 => 480, // 10 ms
        19 | 23 | 27 | 31 => 960, // 20 ms
        _ => 960,
    };
    let code = toc & 0x03;
    let num_frames: u64 = match code {
        0 => 1,
        1 | 2 => 2,
        3 if pkt.len() >= 2 => u64::from(pkt[1] & 0x3F).max(1),
        _ => 1,
    };
    frame_samples * num_frames
}

// TS-D45: minor syncs and independent substreams must not erase a
// presentation found earlier in this PES or the open probe.
pub(super) fn merge_profile(
    previous: Option<AudioParams>,
    current: Option<huitzil_core::AudioProfile>,
) -> Option<huitzil_core::AudioProfile> {
    use huitzil_core::AudioProfile::{Eac3, Eac3Atmos};
    match (previous.and_then(|a| a.profile), current) {
        (Some(Eac3Atmos), Some(Eac3)) => Some(Eac3Atmos),
        (old, new) => new.or(old),
    }
}

#[test]
fn adts_frame_retains_corruption_across_compaction() {
    let mut parser = AudioFramer::new(CodecId::Aac);
    let mut alloc = huitzil_core::HeapAllocator;
    let frame = [0xff, 0xf1, 0x50, 0x80, 1, 0x1f, 0xfc, 42];
    let input = [frame.as_slice(), &frame[..3]].concat();
    let (out, _) = parser.push(&mut alloc, &input, Some(1), 10, true);
    assert_eq!(out.len(), 1);
    assert_eq!(parser.buf.start, frame.len());
    assert_eq!(parser.buffered_bytes(), 3);
    let input = [&frame[3..], frame.as_slice()].concat();
    let (out, _) = parser.push(&mut alloc, &input, Some(2), 20, false);
    assert_eq!(out.len(), 2);
    assert!(out[0].corrupt);
    assert_eq!(out[0].pos, 10);
    assert!(!out[1].corrupt);
    assert_eq!((out[1].pts, out[1].pos), (Some(2), 20));
    for packet in out {
        assert_eq!(packet.data.buffer.as_deref().expect("allocated"), frame);
    }
    assert_eq!(parser.buffered_bytes(), 0);
}
