// SPDX-License-Identifier: MPL-2.0
pub fn id3_end(b: &[u8]) -> Option<usize> {
    if !b.starts_with(b"ID3") {
        return None;
    }
    let size = b.get(6..10)?.iter().try_fold(0usize, |n, &v| {
        (v < 128).then_some(n * 128 + usize::from(v))
    })?;
    Some(size + 10 + if b[3] == 4 && b[5] & 16 != 0 { 10 } else { 0 })
}

pub fn detect_format(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"#EXTM3U") {
        return Some("hls");
    }
    if b.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("mkv");
    }
    if b.starts_with(b"fLaC") || id3_end(b).and_then(|n| b.get(n..n + 4)) == Some(b"fLaC") {
        return Some("flac");
    }
    if b.starts_with(b"OggS") {
        return Some("ogg");
    }
    if b.starts_with(b"RIFF") && matches!(b.get(8..12), Some(b"AVI " | b"AVIX")) {
        return Some("avi");
    }
    if matches!(b.get(..4), Some(b"RIFF" | b"RF64" | b"BW64")) && b.get(8..12) == Some(b"WAVE") {
        return Some("wav");
    }
    if bmff(b) {
        return Some("mp4");
    }
    for stride in [188, 192, 204] {
        if b.windows(2 * stride + 1)
            .any(|w| w[0] == 0x47 && w[stride] == 0x47 && w[2 * stride] == 0x47)
        {
            return Some("ts");
        }
    }
    #[cfg(feature = "rawaudio")]
    if crate::rawaudio::sniff(b) {
        return Some("rawaudio");
    }
    #[cfg(any(feature = "ass", feature = "srt", feature = "webvtt"))]
    if let Some(name) = crate::subtitles::detect(b) {
        return Some(name);
    }
    #[cfg(feature = "sup")]
    if crate::sup::detect(b) {
        return Some("sup");
    }
    None
}

fn bmff(mut b: &[u8]) -> bool {
    while let Some(header) = b.get(..8) {
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let (len, min) = if size == 1 {
            let Some(ext) = b.get(8..16).and_then(|x| x.try_into().ok()) else {
                return false;
            };
            (u64::from_be_bytes(ext), 16)
        } else {
            (size as u64, 8)
        };
        if len != 0 && len < min {
            return false;
        }
        if matches!(&header[4..], b"ftyp" | b"styp" | b"moov" | b"moof") {
            return true;
        }
        if len == 0 || len > b.len() as u64 {
            return false;
        }
        b = &b[len as usize..];
    }
    false
}
