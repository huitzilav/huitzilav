// SPDX-License-Identifier: MPL-2.0
pub(super) fn dump(o: &str, key: &str) -> Vec<u8> {
    let mut bytes = vec![];
    let Some((_, raw)) = o.split_once(&format!("\"{key}\":")) else {
        return bytes;
    };
    for line in raw.split("\\n").skip(1) {
        let Some(hex) = line.get(10..49) else { break };
        if !line.starts_with(|c: char| c.is_ascii_hexdigit())
            || !line[0..8].bytes().all(|c| c.is_ascii_hexdigit())
        {
            break;
        }
        for group in hex.split_ascii_whitespace() {
            for pair in group.as_bytes().as_chunks::<2>().0 {
                if let Ok(n) = u8::from_str_radix(std::str::from_utf8(pair).unwrap_or_default(), 16)
                {
                    bytes.push(n)
                }
            }
        }
    }
    bytes
}

fn raw_aac(data: &[u8]) -> Option<&[u8]> {
    let [0xff, b, c, d, e, f, g, ..] = data else {
        return None;
    };
    let len = usize::from(d & 3) << 11 | usize::from(*e) << 3 | usize::from(f >> 5);
    if b & 0xf6 != 0xf0 || (c >> 2) & 15 >= 13 || len != data.len() || g & 3 != 0 {
        return None;
    }
    data.get(if b & 1 == 1 { 7 } else { 9 }..)
        .filter(|raw| !raw.is_empty())
}
fn nals(mut data: &[u8]) -> Option<Vec<&[u8]>> {
    let mut units = vec![];
    while !data.is_empty() {
        data = data
            .strip_prefix(&[0, 0, 0, 1])
            .or_else(|| data.strip_prefix(&[0, 0, 1]))?;
        let end = data
            .windows(3)
            .position(|w| w == [0, 0, 1])
            .map_or(data.len(), |i| {
                if i > 0 && data[i - 1] == 0 { i - 1 } else { i }
            });
        if end == 0 {
            return None;
        }
        units.push(&data[..end]);
        data = &data[end..];
    }
    Some(units)
}
pub(super) fn framing(codec: &str, a: &[u8], b: &[u8]) -> Option<&'static str> {
    match codec {
        "aac" if raw_aac(a) == Some(b) || raw_aac(b) == Some(a) => Some("aac_adts"),
        "h264" | "hevc" if a != b && nals(a)? == nals(b)? => Some("annexb_start_codes"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_frames() {
        let adts = [255, 241, 80, 128, 1, 31, 252, 42];
        assert_eq!(framing("aac", &[42], &adts), Some("aac_adts"));
        assert_eq!(framing("aac", &adts, &[43]), None);
        assert_eq!(framing("aac", &adts[..7], &[42]), None);
        let a = [0, 0, 1, 65, 2, 0, 0, 0, 1, 66];
        for codec in ["h264", "hevc"] {
            assert_eq!(
                framing(codec, &a, &[0, 0, 0, 1, 65, 2, 0, 0, 1, 66]),
                Some("annexb_start_codes")
            );
            assert_eq!(framing(codec, &a, &[0, 0, 0, 1, 65, 3, 0, 0, 1, 66]), None);
        }
    }
}
