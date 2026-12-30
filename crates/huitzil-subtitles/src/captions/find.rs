// SPDX-License-Identifier: MPL-2.0
//! CC-D01, CC-D02. Walk the packet without copying picture data.
use huitzil_core::{CodecId, NalFormat};
use std::iter::from_fn;

pub(super) fn pairs(
    codec: CodecId,
    framing: Option<NalFormat>,
    mut data: &[u8],
) -> impl Iterator<Item = (u8, [u8; 2])> {
    let own = if codec == CodecId::Cea608 {
        std::mem::take(&mut data)
    } else {
        &[]
    };
    a53_triplets(codec, framing, data)
        .filter(|&(cc_type, _)| cc_type <= 1)
        .chain(quicktime(own))
}

/// Yields `(is_start, [d0, d1])` for CEA-708 DTVCC (`cc_type` 2 = data, 3 = start).
pub(super) fn dtvcc_triplets(
    codec: CodecId,
    framing: Option<NalFormat>,
    data: &[u8],
) -> impl Iterator<Item = (bool, [u8; 2])> {
    a53_triplets(codec, framing, data)
        .filter(|&(cc_type, _)| cc_type >= 2)
        .map(|(cc_type, pair)| (cc_type == 3, pair))
}

fn a53_triplets(
    codec: CodecId,
    framing: Option<NalFormat>,
    mut data: &[u8],
) -> impl Iterator<Item = (u8, [u8; 2])> {
    from_fn(move || {
        if codec != CodecId::Mpeg2Video
            && let Some(NalFormat::LengthPrefixed(n)) = framing
        {
            if !(1..=4).contains(&n) {
                return None;
            }
            let len = data
                .split_off(..n as usize)?
                .iter()
                .fold(0usize, |v, &b| v << 8 | b as usize);
            return data.split_off(..len.min(data.len()));
        }
        let start = start_code(data)? + 3;
        data = &data[start..];
        let end = start_code(data).unwrap_or(data.len());
        data.split_off(..end)
    })
    .filter_map(move |unit| {
        let (&first, rest) = unit.split_first()?;
        match codec {
            CodecId::H264 if first & 31 == 6 => Some(rest),
            CodecId::Hevc if matches!(first >> 1 & 63, 39 | 40) => rest.get(1..),
            CodecId::Mpeg2Video if first == 0xb2 => Some(rest),
            _ => None,
        }
    })
    .flat_map(move |payload| messages(payload, codec == CodecId::Mpeg2Video))
}

/// CC-D15. The boxes of a sample.
fn quicktime(mut data: &[u8]) -> impl Iterator<Item = (u8, [u8; 2])> {
    from_fn(move || {
        let (size, rest) = data.split_first_chunk()?;
        let (kind, rest) = rest.split_first_chunk::<4>()?;
        let (body, rest) =
            rest.split_at_checked((u32::from_be_bytes(*size) as usize).checked_sub(8)?)?;
        data = rest;
        Some(match kind {
            b"cdat" => (0, body),
            b"cdt2" => (1, body),
            _ => (0, &[][..]),
        })
    })
    .flat_map(|(field, body)| body.as_chunks().0.iter().map(move |&pair| (field, pair)))
}

/// Find the next Annex-B / MPEG-2 start code (`0x00 0x00 0x01`) using SIMD `memchr`.
pub(super) fn start_code(data: &[u8]) -> Option<usize> {
    let mut i = 2;
    while i < data.len() {
        let pos = i + memchr::memchr(1, &data[i..])?;
        if data[pos - 2] == 0 && data[pos - 1] == 0 {
            return Some(pos - 2);
        }
        i = pos + 1;
    }
    None
}

fn number(bytes: &mut impl Iterator<Item = u8>) -> Option<usize> {
    let mut total = 0usize;
    loop {
        let b = bytes.next()?;
        total = total.checked_add(b as usize)?;
        if b != 255 {
            return Some(total);
        }
    }
}

fn messages(data: &[u8], mpeg: bool) -> impl Iterator<Item = (u8, [u8; 2])> + '_ {
    let mut zeros = 0u8;
    let mut bytes = data.iter().copied().filter(move |&b| {
        let escape = !mpeg && zeros == 2 && b == 3;
        zeros = if b == 0 { zeros.saturating_add(1u8) } else { 0 };
        !escape
    });
    let mut left = 0;
    let mut count = 0;
    let mut first = true;
    from_fn(move || {
        loop {
            if count > 0 && left >= 3 {
                left -= 3;
                count -= 1;
                let flags = bytes.next()?;
                let pair = [bytes.next()?, bytes.next()?];
                if flags & 4 != 0 {
                    return Some((flags & 3, pair));
                }
                continue;
            }
            if mpeg {
                if !first {
                    return None;
                }
                first = false;
                left = data.len();
            } else {
                if left > 0 {
                    bytes.nth(left - 1)?;
                }
                let kind = number(&mut bytes)?;
                left = number(&mut bytes)?;
                count = 0;
                if kind != 4 {
                    continue;
                }
            }
            let prefix: &[u8] = if mpeg {
                b"GA94\x03"
            } else {
                b"\xb5\x00\x31GA94\x03"
            };
            if left < prefix.len() + 2 {
                continue;
            }
            left -= prefix.len() + 2;
            let mut matches = true;
            for &expected in prefix {
                matches &= bytes.next()? == expected;
            }
            let flags = bytes.next()?;
            bytes.next()?;
            if matches && flags & 64 != 0 {
                count = flags & 31;
            }
        }
    })
}
