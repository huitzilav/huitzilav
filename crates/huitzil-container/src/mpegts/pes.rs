// SPDX-License-Identifier: MPL-2.0
//! PES reassembly, header parsing, 33-bit timestamp wrap unwrapping, and unframed payload helpers.
//!
//! Implements rules TS-D15 through TS-D18 and TS-D30 (TS-B15..TS-B18, TS-B30).

/// 33-bit MPEG-TS timestamp modulus (`2^33` ticks at 90 kHz ≈ 26.5 hours).
pub(crate) const WRAP_MOD: i64 = 1i64 << 33;
/// Half the 33-bit timestamp range (`2^32`).
pub(crate) const WRAP_HALF: i64 = 1i64 << 32;
/// Open choice (§9): if the first 33-bit timestamp seen is within this window below `2^33`
/// (`2^31` ticks ≈ 6.6 hours), pre-wrap timestamps are unwrapped as negative so post-wrap
/// timestamps continue smoothly from `0` (TS-D17 / TS-B17).
pub(crate) const WRAP_WINDOW: i64 = 1i64 << 31;

/// Unwraps 33-bit MPEG-TS PTS/DTS values to signed 64-bit timestamps (TS-D17 / TS-B17).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WrapUnwrapper {
    initialized: bool,
    /// Reference unwrapped timestamp for wrap disambiguation.
    ref_ts: i64,
}

impl WrapUnwrapper {
    /// Unwraps a 33-bit timestamp `raw` (`0..2^33`) into a signed 64-bit timestamp.
    pub(crate) fn unwrap(&mut self, raw: u64) -> i64 {
        let r = (raw & ((WRAP_MOD as u64) - 1)) as i64;
        if !self.initialized {
            self.initialized = true;
            let initial = if r >= WRAP_MOD - WRAP_WINDOW {
                r - WRAP_MOD
            } else {
                r
            };
            self.ref_ts = initial;
            return initial;
        }
        // Find the multiple of WRAP_MOD that places `r` closest to `self.ref_ts`.
        let k = (self.ref_ts - r).div_euclid(WRAP_MOD);
        let mut cand = r + k * WRAP_MOD;
        if self.ref_ts - cand > WRAP_HALF {
            cand += WRAP_MOD;
        } else if cand - self.ref_ts > WRAP_HALF {
            cand -= WRAP_MOD;
        }
        // Advance reference slowly when moving forward to support >26.5h streams,
        // without jumping wildly on small B-frame reorderings.
        if cand > self.ref_ts && cand - self.ref_ts < WRAP_HALF / 2 {
            self.ref_ts = cand;
        }
        cand
    }
}

/// Folds MPEG-TS clock restarts and broadcast/IPTV ad-splice discontinuities into a monotonic
/// 90 kHz timeline while preserving `PTS - DTS` deltas and A/V sync across interleaved packets.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClockFold {
    offset: i64,
    last_raw: Option<i64>,
    last_out: i64,
    /// `(old_offset, old_raw)` retained across a splice so 1-2 interleaved packets from the old
    /// clock still map cleanly without triggering a second fold.
    prev_clock: Option<(i64, i64)>,
    pending_discontinuity: bool,
    /// When `true`, also fold large unflagged backward/forward jumps (for raw IPTV streams that
    /// omit MPEG-TS `discontinuity_indicator`). Defaults to `false` so unflagged jumps pass
    /// through to callers like `huitzil-hls` (`HLS-D19`).
    fold_unflagged: bool,
}

impl ClockFold {
    /// Normal backward jump threshold without explicit `discontinuity_indicator` (10 s at 90 kHz).
    const BACK_JUMP_TICKS: i64 = 900_000;
    /// Normal forward jump threshold without explicit `discontinuity_indicator` (60 s at 90 kHz).
    const FWD_JUMP_TICKS: i64 = 5_400_000;
    /// Tighter backward threshold after an explicit TS `discontinuity_indicator` (2 s at 90 kHz).
    const DISC_BACK_TICKS: i64 = 180_000;
    /// Tighter forward threshold after an explicit TS `discontinuity_indicator` (10 s at 90 kHz).
    const DISC_FWD_TICKS: i64 = 900_000;
    /// Default continuation step across a folded discontinuity (~33.3 ms at 90 kHz).
    const STEP_TICKS: i64 = 3_000;

    pub(crate) fn reset(&mut self) {
        let fold_unflagged = self.fold_unflagged;
        *self = Self {
            fold_unflagged,
            ..Self::default()
        };
    }

    pub(crate) fn set_fold_unflagged(&mut self, enable: bool) {
        self.fold_unflagged = enable;
    }

    pub(crate) fn mark_discontinuity(&mut self) {
        self.pending_discontinuity = true;
    }

    /// Computes the additive 90 kHz shift to apply to both `pts` and `dts` of a PES packet.
    pub(crate) fn shift_for(&mut self, unwrapped: i64, is_av: bool) -> i64 {
        if let Some((old_off, old_raw)) = self.prev_clock
            && (unwrapped.saturating_sub(old_raw)).abs() <= Self::BACK_JUMP_TICKS
        {
            return old_off;
        }
        if !is_av {
            return self.offset;
        }
        let Some(prev_raw) = self.last_raw else {
            self.last_raw = Some(unwrapped);
            self.last_out = unwrapped;
            return self.offset;
        };
        let delta = unwrapped.saturating_sub(prev_raw);
        let should_fold = if self.pending_discontinuity {
            !(-Self::DISC_BACK_TICKS..=Self::DISC_FWD_TICKS).contains(&delta)
        } else if self.fold_unflagged {
            !(-Self::BACK_JUMP_TICKS..=Self::FWD_JUMP_TICKS).contains(&delta)
        } else {
            false
        };
        if should_fold {
            self.prev_clock = Some((self.offset, prev_raw));
            self.offset = self
                .last_out
                .saturating_add(Self::STEP_TICKS)
                .saturating_sub(unwrapped);
            self.pending_discontinuity = false;
        }
        self.last_raw = Some(unwrapped);
        let out = unwrapped.saturating_add(self.offset);
        if out > self.last_out {
            self.last_out = out;
        }
        self.offset
    }
}

#[cfg(test)]
mod clock_fold_tests {
    use super::ClockFold;

    #[test]
    fn folds_backward_clock_restart_and_preserves_interleaved_tail() {
        let mut cf = ClockFold::default();
        cf.set_fold_unflagged(true);
        // Stream plays from 100s to 101s (9_000_000..9_090_000 ticks at 90 kHz).
        assert_eq!(cf.shift_for(9_000_000, true), 0);
        assert_eq!(cf.shift_for(9_090_000, true), 0);

        // Encoder resets clock to 0 -> folded to 9_093_000.
        let s = cf.shift_for(0, true);
        assert_eq!(s, 9_093_000);

        // One stale interleaved audio packet from the old clock (9_087_000) still uses old offset 0.
        assert_eq!(cf.shift_for(9_087_000, true), 0);

        // Next packet on new clock (3_000) uses new offset -> 9_096_000.
        assert_eq!(cf.shift_for(3_000, true) + 3_000, 9_096_000);

        // Subtitle on new clock gets the same offset.
        assert_eq!(cf.shift_for(6_000, false) + 6_000, 9_099_000);
    }

    #[test]
    fn explicit_discontinuity_folds_smaller_forward_jump() {
        let mut cf = ClockFold::default();
        assert_eq!(cf.shift_for(90_000, true), 0);
        cf.mark_discontinuity();
        // +20s jump (1_800_000 > DISC_FWD_TICKS 900_000) folds cleanly.
        let s = cf.shift_for(1_890_000, true);
        assert_eq!(1_890_000 + s, 93_000);
    }
}

/// A completed raw PES packet ready for header parsing.
#[derive(Debug)]
pub(crate) struct RawPes {
    pub(crate) pid: u16,
    pub(crate) pos: u64,
    pub(crate) corrupt: bool,
    pub(crate) data: Vec<u8>,
}

/// Parsed PES packet payload and metadata (TS-D16 / TS-B16).
#[derive(Debug)]
pub(crate) struct ParsedPes<'a> {
    pub(crate) stream_id: u8,
    pub(crate) stream_id_extension: Option<u8>,
    pub(crate) pts: Option<u64>,
    pub(crate) dts: Option<u64>,
    pub(crate) payload: &'a [u8],
}

/// Parses a completed PES packet starting with `00 00 01` (TS-D16 / TS-B16).
pub(crate) fn parse_pes(data: &[u8]) -> Option<ParsedPes<'_>> {
    if data.len() < 6 || data[0] != 0x00 || data[1] != 0x00 || data[2] != 0x01 {
        return None;
    }
    let stream_id = data[3];
    // Stream IDs without an optional MPEG-2 PES header (ITU-T H.222.0 Table 2-21).
    let no_opt_header = matches!(
        stream_id,
        0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF
    );
    if no_opt_header {
        return Some(ParsedPes {
            stream_id,
            stream_id_extension: None,
            pts: None,
            dts: None,
            payload: &data[6..],
        });
    }

    if data.len() < 9 || (data[6] & 0xC0) != 0x80 {
        return Some(ParsedPes {
            stream_id,
            stream_id_extension: None,
            pts: None,
            dts: None,
            payload: &data[6..],
        });
    }

    let flags = data[7];
    let header_data_len = usize::from(data[8]);
    let payload_start = 9usize.saturating_add(header_data_len);
    if payload_start > data.len() {
        return None;
    }

    let pts_dts_flags = flags >> 6;
    let mut pts = None;
    let mut dts = None;
    let mut opt_pos = 9usize;

    if (pts_dts_flags & 0x02) != 0 && opt_pos + 5 <= payload_start {
        pts = Some(parse_ts_33(&data[opt_pos..opt_pos + 5]));
        opt_pos += 5;
        if pts_dts_flags == 0x03 && opt_pos + 5 <= payload_start {
            dts = Some(parse_ts_33(&data[opt_pos..opt_pos + 5]));
            opt_pos += 5;
        }
    }

    // Parse PES_extension_flag_2 -> stream_id_extension if present (TS-D13 / TS-B13, TS-B16).
    let mut stream_id_extension = None;
    if (flags & 0x01) != 0 {
        // Skip optional fields before PES_extension_field:
        // ESCR (bit 5: 6 bytes), ES_rate (bit 4: 3 bytes), DSM_trick_mode (bit 3: 1 byte),
        // additional_copy_info (bit 2: 1 byte), PES_CRC (bit 1: 2 bytes).
        if (flags & 0x20) != 0 {
            opt_pos = opt_pos.saturating_add(6);
        }
        if (flags & 0x10) != 0 {
            opt_pos = opt_pos.saturating_add(3);
        }
        if (flags & 0x08) != 0 {
            opt_pos = opt_pos.saturating_add(1);
        }
        if (flags & 0x04) != 0 {
            opt_pos = opt_pos.saturating_add(1);
        }
        if (flags & 0x02) != 0 {
            opt_pos = opt_pos.saturating_add(2);
        }
        if opt_pos < payload_start {
            let ext_flags = data[opt_pos];
            opt_pos += 1;
            if (ext_flags & 0x80) != 0 {
                opt_pos = opt_pos.saturating_add(16); // PES_private_data
            }
            if (ext_flags & 0x40) != 0 && opt_pos < payload_start {
                let pack_field_len = usize::from(data[opt_pos]);
                opt_pos = opt_pos.saturating_add(1 + pack_field_len);
            }
            if (ext_flags & 0x20) != 0 {
                opt_pos = opt_pos.saturating_add(2); // program_packet_sequence_counter
            }
            if (ext_flags & 0x10) != 0 {
                opt_pos = opt_pos.saturating_add(2); // P-STD_buffer
            }
            if (ext_flags & 0x01) != 0 && opt_pos + 2 <= payload_start {
                // PES_extension_flag_2
                let ext2_len = usize::from(data[opt_pos] & 0x7F);
                opt_pos += 1;
                if ext2_len >= 1 && opt_pos < payload_start && (data[opt_pos] & 0x80) == 0 {
                    stream_id_extension = Some(data[opt_pos] & 0x7F);
                }
            }
        }
    }

    Some(ParsedPes {
        stream_id,
        stream_id_extension,
        pts,
        dts,
        payload: &data[payload_start..],
    })
}

/// Extracts a 33-bit PTS or DTS from 5 PES header bytes (ITU-T H.222.0 §2.4.3.7).
#[inline]
fn parse_ts_33(b: &[u8]) -> u64 {
    let p32_30 = u64::from((b[0] >> 1) & 0x07);
    let p29_22 = u64::from(b[1]);
    let p21_15 = u64::from(b[2] >> 1);
    let p14_07 = u64::from(b[3]);
    let p06_00 = u64::from(b[4] >> 1);
    (p32_30 << 30) | (p29_22 << 22) | (p21_15 << 15) | (p14_07 << 7) | p06_00
}

/// Parses Blu-ray LPCM 4-byte header to compute `(sample_rate, channels, duration_90k)` (TS-D30 / TS-B30).
pub(crate) fn parse_pcm_bluray_header(payload: &[u8]) -> Option<(u32, u16, i64)> {
    if payload.len() < 4 {
        return None;
    }
    let audio_data_len = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    let channel_assignment = payload[2] >> 4;
    let sampling_freq = payload[2] & 0x0F;
    let bits_per_sample_code = payload[3] >> 6;

    let sample_rate: u32 = match sampling_freq {
        1 => 48_000,
        4 => 96_000,
        5 => 192_000,
        _ => return None,
    };
    let channels: u16 = match channel_assignment {
        1 => 1,
        3 => 2,
        4 => 3,
        5 => 3,
        6 => 4,
        7 => 4,
        8 => 5,
        9 => 6,
        10 => 7,
        11 => 8,
        _ => return Some((sample_rate, 0, 0)), // reserved -> duration 0, no div-by-zero
    };
    let bytes_per_sample: usize = match bits_per_sample_code {
        1 => 2, // 16-bit
        2 => 3, // 20-bit (packed in 3 bytes)
        3 => 3, // 24-bit
        _ => return Some((sample_rate, channels, 0)),
    };
    // Blu-ray LPCM pads odd channel counts to an even number of channels in the payload.
    let coded_channels = usize::from(if channels % 2 == 1 {
        channels + 1
    } else {
        channels
    });
    let frame_bytes = coded_channels * bytes_per_sample;
    if frame_bytes == 0 {
        return Some((sample_rate, channels, 0));
    }
    let data_bytes = audio_data_len.min(payload.len().saturating_sub(4));
    let samples = (data_bytes / frame_bytes) as u64;
    let duration = ((samples * 90_000) / u64::from(sample_rate)) as i64;
    Some((sample_rate, channels, duration))
}

/// Strips DVB subtitle PES wrapper (`0x20 xx ... 0xFF`) if present (TS-D30 / TS-B30).
pub(crate) fn strip_dvb_subtitle(payload: &[u8]) -> &[u8] {
    if payload.len() >= 3 && payload[0] == 0x20 && *payload.last().unwrap_or(&0) == 0xFF {
        &payload[2..payload.len() - 1]
    } else {
        payload
    }
}

/// Extracts `(width, height)` from an HDMV PGS Presentation Composition Segment (`0x16`) (TS-D30 / TS-B30).
pub(crate) fn parse_pgs_dimensions(payload: &[u8]) -> Option<(u16, u16)> {
    let mut pos = 0;
    while pos + 3 <= payload.len() {
        let seg_type = payload[pos];
        let seg_len = usize::from(u16::from_be_bytes([payload[pos + 1], payload[pos + 2]]));
        pos += 3;
        if pos + seg_len > payload.len() {
            break;
        }
        if seg_type == 0x16 && seg_len >= 4 {
            let w = u16::from_be_bytes([payload[pos], payload[pos + 1]]);
            let h = u16::from_be_bytes([payload[pos + 2], payload[pos + 3]]);
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
        pos += seg_len;
    }
    None
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves that `WrapUnwrapper::unwrap` never panics or overflows for any two successive
    /// 33-bit raw timestamps (`< 2^33`) from a fresh `WrapUnwrapper`, and that a forward step
    /// of `1..(2^32)` ticks (including across the `2^33` wrap) yields a strictly increasing
    /// output with exact delta. Also checks an already-initialized `WrapUnwrapper` with
    /// `ref_ts` in `[-2^50, 2^50]` (~350,000 years at 90 kHz).
    #[kani::proof]
    fn kani_wrap_unwrapper() {
        let raw1: u64 = kani::any();
        let raw2: u64 = kani::any();
        kani::assume(raw1 < (WRAP_MOD as u64));
        kani::assume(raw2 < (WRAP_MOD as u64));

        let mut u = WrapUnwrapper::default();
        let t1 = u.unwrap(raw1);
        let t2 = u.unwrap(raw2);

        let fwd_delta = raw2.wrapping_sub(raw1) & ((WRAP_MOD as u64) - 1);
        if fwd_delta > 0 && fwd_delta < (WRAP_HALF as u64) {
            assert!(t2 > t1);
            assert_eq!(t2 - t1, fwd_delta as i64);
        }

        // Also check from an arbitrary initialized epoch well inside i64 range.
        let ref_ts: i64 = kani::any();
        kani::assume(ref_ts >= -(1i64 << 50) && ref_ts <= (1i64 << 50));
        let mut u2 = WrapUnwrapper {
            initialized: true,
            ref_ts,
        };
        let a = u2.unwrap(raw1);
        let _b = u2.unwrap(raw2);
        assert!((a - ref_ts).abs() <= WRAP_HALF);
    }
}
