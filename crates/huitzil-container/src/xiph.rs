// SPDX-License-Identifier: MPL-2.0
/// Parsed Vorbis header info needed to compute per-packet sample counts (Vorbis I §4.3.1).
#[derive(Debug, Clone)]
pub(crate) struct VorbisState {
    pub(crate) blocksize_0: u32,
    pub(crate) blocksize_1: u32,
    /// `mode_blockflags[i] == true` means mode `i` uses `blocksize_1`, else `blocksize_0`.
    pub(crate) mode_blockflags: Vec<bool>,
    pub(crate) mode_bits: u8,
    pub(crate) prev_blocksize: Option<u32>,
}

impl VorbisState {
    /// Parses a Xiph-laced 3-header Vorbis `CodecPrivate` (RFC 9559 / draft-ietf-cellar-codec).
    pub(crate) fn from_codec_private(cp: &[u8]) -> Option<Self> {
        if cp.is_empty() || cp[0] != 2 {
            return None;
        }
        let mut pos = 1usize;
        let mut sizes = [0usize; 2];
        for s in &mut sizes {
            let mut total = 0usize;
            loop {
                let b = *cp.get(pos)?;
                pos += 1;
                total = total.checked_add(usize::from(b))?;
                if b < 255 {
                    break;
                }
            }
            *s = total;
        }
        let id_end = pos.checked_add(sizes[0])?;
        let comment_end = id_end.checked_add(sizes[1])?;
        if comment_end >= cp.len() {
            return None;
        }
        let id_hdr = &cp[pos..id_end];
        let setup_hdr = &cp[comment_end..];

        // Identification header: [1, 'v','o','r','b','i','s', ...], length >= 30
        if id_hdr.len() < 30 || &id_hdr[0..7] != b"\x01vorbis" {
            return None;
        }
        let bs_byte = id_hdr[28];
        let bs0_exp = bs_byte & 0x0F;
        let bs1_exp = (bs_byte >> 4) & 0x0F;
        if !(6..=13).contains(&bs0_exp) || !(6..=13).contains(&bs1_exp) || bs0_exp > bs1_exp {
            return None;
        }
        let blocksize_0 = 1u32 << bs0_exp;
        let blocksize_1 = 1u32 << bs1_exp;

        // Setup header: [5, 'v','o','r','b','i','s', ...].
        // Walk backwards from the framing bit at the end of the setup header to find the modes table
        // (Vorbis I §4.2.4: modes are the last structure before the framing bit).
        let mode_blockflags = parse_vorbis_setup_modes(setup_hdr)?;
        if mode_blockflags.is_empty() {
            return None;
        }
        let mode_bits = ilog(mode_blockflags.len().saturating_sub(1) as u32);
        Some(Self {
            blocksize_0,
            blocksize_1,
            mode_blockflags,
            mode_bits,
            prev_blocksize: None,
        })
    }

    pub(crate) fn reset(&mut self) {
        self.prev_blocksize = None;
    }

    /// Computes the output sample count for a Vorbis audio packet (Vorbis I §4.3.1).
    pub(crate) fn packet_samples(&mut self, data: &[u8]) -> Option<u32> {
        let first = *data.first()?;
        // Bit 0 must be 0 for an audio packet.
        if (first & 1) != 0 {
            return None;
        }
        let mode_idx = if self.mode_bits == 0 {
            0usize
        } else {
            let mask = (1u8 << self.mode_bits) - 1;
            ((first >> 1) & mask) as usize
        };
        let long_flag = *self.mode_blockflags.get(mode_idx)?;
        let cur_bs = if long_flag {
            self.blocksize_1
        } else {
            self.blocksize_0
        };
        let samples = match self.prev_blocksize {
            Some(prev) => (prev + cur_bs) / 4,
            None => 0,
        };
        self.prev_blocksize = Some(cur_bs);
        Some(samples)
    }
}

fn ilog(mut v: u32) -> u8 {
    let mut r = 0u8;
    while v > 0 {
        r += 1;
        v >>= 1;
    }
    r
}

/// Extracts the Vorbis mode `blockflag` list from the end of a Vorbis setup header.
///
/// In Vorbis I §4.2.4, the setup header ends with:
/// - `vorbis_mode_count` (6 bits, minus 1)
/// - `mode_count` entries of: `blockflag` (1 bit), `windowtype` (16 bits, must be 0),
///   `transformtype` (16 bits, must be 0), `mapping` (8 bits) — 41 bits each
/// - `framing_flag` (1 bit, must be 1), padded to byte boundary with 0 bits.
fn parse_vorbis_setup_modes(setup: &[u8]) -> Option<Vec<bool>> {
    if setup.len() < 8 || &setup[0..7] != b"\x05vorbis" {
        return None;
    }
    // Find the highest set bit in the setup header (the framing bit).
    let mut bit_len = setup.len() * 8;
    while bit_len > 0 {
        bit_len -= 1;
        if get_bit_lsb(setup, bit_len) {
            break;
        }
    }
    if bit_len < 56 {
        return None;
    }
    // Try mode counts from 1..=64; each mode is 41 bits, preceded by 6-bit (count - 1).
    // A suffix alone can look like a single mode with a zero count.
    for count in (1usize..=64).rev() {
        let needed = 6 + count * 41;
        if needed > bit_len {
            continue;
        }
        let start = bit_len - needed;
        let stored_count = read_bits_lsb(setup, start, 6) as usize + 1;
        if stored_count != count {
            continue;
        }
        let mut flags = Vec::with_capacity(count);
        let mut valid = true;
        let mut cursor = start + 6;
        for _ in 0..count {
            let blockflag = get_bit_lsb(setup, cursor);
            let windowtype = read_bits_lsb(setup, cursor + 1, 16);
            let transformtype = read_bits_lsb(setup, cursor + 17, 16);
            // mapping is 8 bits at cursor + 33
            if windowtype != 0 || transformtype != 0 {
                valid = false;
                break;
            }
            flags.push(blockflag);
            cursor += 41;
        }
        if valid {
            return Some(flags);
        }
    }
    None
}

#[inline]
fn get_bit_lsb(data: &[u8], bit_idx: usize) -> bool {
    (data[bit_idx / 8] >> (bit_idx % 8)) & 1 != 0
}

fn read_bits_lsb(data: &[u8], bit_idx: usize, count: usize) -> u32 {
    let mut val = 0u32;
    for i in 0..count {
        if get_bit_lsb(data, bit_idx + i) {
            val |= 1u32 << i;
        }
    }
    val
}

/// Computes the number of 48 kHz output samples in an Opus packet from its TOC byte (RFC 6716 §3.1).
pub(crate) fn opus_packet_samples(data: &[u8]) -> Option<u32> {
    let toc = *data.first()?;
    let config = toc >> 3;
    // Frame duration in 48 kHz samples:
    let frame_samples: u32 = match config {
        0 | 4 | 8 | 12 | 14 => 480, // 10 ms
        1 | 5 | 9 | 13 | 15 => 960, // 20 ms
        2 | 6 | 10 => 1920,         // 40 ms
        3 | 7 | 11 => 2880,         // 60 ms
        16 | 20 | 24 | 28 => 120,   // 2.5 ms
        17 | 21 | 25 | 29 => 240,   // 5 ms
        18 | 22 | 26 | 30 => 480,   // 10 ms
        19 | 23 | 27 | 31 => 960,   // 20 ms
        _ => return None,
    };
    let frame_count: u32 = match toc & 0x03 {
        0 => 1,
        1 | 2 => 2,
        3 => {
            let count_byte = *data.get(1)?;
            u32::from(count_byte & 0x3F)
        }
        _ => return None,
    };
    if frame_count == 0 {
        return None;
    }
    frame_samples.checked_mul(frame_count)
}
