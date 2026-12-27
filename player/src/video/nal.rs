// SPDX-License-Identifier: MPL-2.0
use crate::{Failure::Read, Result};
use huitzil_core::{CodecConfig, CodecId, NalFormat};

fn take<'a>(data: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (part, rest) = data.split_at_checked(n).ok_or(Read)?;
    *data = rest;
    Ok(part)
}

fn number(data: &mut &[u8], n: usize) -> Result<usize> {
    Ok(take(data, n)?
        .iter()
        .fold(0, |a, &b| a << 8 | usize::from(b)))
}

fn nal(out: &mut Vec<u8>, data: &[u8], hevc: bool) {
    if data.is_empty() || (hevc && (data[0] >> 1) & 63 >= 62) {
        return;
    }
    out.extend([0, 0, 0, 1]);
    out.extend_from_slice(data);
}

fn sets(out: &mut Vec<u8>, mut data: &[u8], hevc: bool) -> Result<()> {
    let count = if hevc {
        take(&mut data, 23)?[22]
    } else {
        take(&mut data, 5)?;
        2
    };
    for i in 0..count {
        let n = if hevc {
            take(&mut data, 1)?;
            number(&mut data, 2)?
        } else {
            number(&mut data, 1)? & if i == 0 { 31 } else { 255 }
        };
        for _ in 0..n {
            let len = number(&mut data, 2)?;
            nal(out, take(&mut data, len)?, hevc);
        }
    }
    Ok(())
}

pub fn prepare(
    out: &mut Vec<u8>,
    config: &CodecConfig,
    mut data: &[u8],
    first: bool,
) -> Result<()> {
    out.clear();
    let hevc = config.codec == CodecId::Hevc;
    if let Some(NalFormat::LengthPrefixed(k)) = config.nal_format {
        if !(1..=4).contains(&k) {
            return Err(Read);
        }
        if first {
            sets(out, &config.extradata, hevc)?
        }
        while !data.is_empty() {
            let len = number(&mut data, k.into())?;
            if len == 0 {
                return Err(Read);
            }
            nal(out, take(&mut data, len)?, hevc);
        }
    } else if hevc {
        let mut starts = data
            .windows(3)
            .enumerate()
            .filter_map(|(i, w)| (w == [0, 0, 1]).then_some(i))
            .peekable();
        while let Some(i) = starts.next() {
            let end = starts.peek().copied().unwrap_or(data.len());
            nal(out, &data[i + 3..end], true);
        }
    } else {
        out.extend_from_slice(data);
    }
    Ok(())
}

/// Whether no other picture refers to this one. False when in doubt.
pub fn disposable(config: &CodecConfig, mut data: &[u8]) -> bool {
    let hevc = config.codec == CodecId::Hevc;
    let Some(NalFormat::LengthPrefixed(k)) = config.nal_format else {
        return false;
    };
    if !(hevc || config.codec == CodecId::H264) {
        return false;
    }
    // An HEVC picture is only free of references from its own temporal layer, so it has to be in the
    // highest one. The track's settings tell how many there are, or 0 if that isn't known.
    let layers = config.extradata.get(21).map_or(0, |b| b >> 3 & 7);
    let mut slices = 0;
    while !data.is_empty() {
        let unit = number(&mut data, k.into()).and_then(|len| take(&mut data, len));
        let Ok(&[first, second, ..]) = unit else {
            return false;
        };
        let (slice, free) = if hevc {
            let kind = first >> 1 & 63;
            (
                kind < 32,
                kind < 16 && kind % 2 == 0 && second & 7 == layers,
            )
        } else {
            ((1..=5).contains(&(first & 31)), first & 0x60 == 0)
        };
        if slice && !free {
            return false;
        }
        slices += usize::from(slice);
    }
    slices > 0
}

// VideoParams contains colour and aspect ratio, but not chroma siting
// or depth. Get those from the same parameter sets as the decoder.
pub fn layout(config: &CodecConfig, data: &[u8]) -> (bool, bool) {
    use cros_codecs::codec::h265::parser::{Nalu, NaluType, Parser};
    if config.codec == CodecId::Hevc {
        let mut cursor = std::io::Cursor::new(data);
        while let Ok(nal) = Nalu::next(&mut cursor) {
            if nal.header.type_ == NaluType::SpsNut
                && let Ok(sps) = Parser::default().parse_sps(&nal)
            {
                let vui = &sps.vui_parameters;
                return (
                    sps.bit_depth_luma_minus8 == 2,
                    vui.chroma_loc_info_present_flag && vui.chroma_sample_loc_type_top_field == 2,
                );
            }
        }
    }
    if config.codec == CodecId::H264 {
        use cros_codecs::codec::h264::parser::{Nalu, NaluType, Parser};
        let mut cursor = std::io::Cursor::new(data);
        while let Ok(nal) = Nalu::next(&mut cursor) {
            if nal.header.type_ == NaluType::Sps
                && let Ok(sps) = Parser::default().parse_sps(&nal)
            {
                let vui = &sps.vui_parameters;
                return (
                    false,
                    vui.chroma_loc_info_present_flag && vui.chroma_sample_loc_type_top_field == 2,
                );
            }
        }
    }
    let ten = match config.codec {
        CodecId::Hevc if config.extradata.first() == Some(&1) => {
            config.extradata.get(17).is_some_and(|b| b & 7 == 2)
        }
        CodecId::Vp9 => {
            use cros_codecs::codec::vp9::parser::{BitDepth, Parser};
            Parser::default()
                .parse_frame(data, 0, data.len())
                .map_or_else(
                    |_| config.extradata.get(2).is_some_and(|b| b >> 4 == 10),
                    |f| f.header.bit_depth == BitDepth::Depth10,
                )
        }
        _ => false,
    };
    (ten, false)
}
