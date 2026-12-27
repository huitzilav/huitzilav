// SPDX-License-Identifier: MPL-2.0
use super::{AudioFormat, crc};
// AUD-D06. RFC 9639 §8.2 and §10.3.
pub fn settings(data: &[u8]) -> Option<(u32, u32)> {
    let info = match data {
        [] => return Some((0, 0)),
        raw if raw.len() == 34 => raw,
        [b'f', b'L', b'a', b'C', 0 | 128, 0, 0, 34, rest @ ..]
        | [0, 0, 0, 0, 0 | 128, 0, 0, 34, rest @ ..] => rest.get(..34)?,
        _ => return None,
    };
    let v = u32::from_be_bytes(info[10..14].try_into().ok()?);
    Some((v >> 12, 1 + ((v >> 4) & 31)))
}
pub const LEFT_SIDE: u8 = 8;
pub const SIDE_RIGHT: u8 = 9;
pub const MID_SIDE: u8 = 10;
pub struct Header {
    pub format: AudioFormat,
    pub assignment: u8,
    pub depth: u32,
    pub count: usize,
    pub len: usize,
}
// AUD-D07. RFC 9639 §9.1.
pub fn parse(data: &[u8], (rate, bits): (u32, u32)) -> Option<Header> {
    let &[255, sync @ (248 | 249), codes, flags, first] = data.first_chunk()? else {
        return None;
    };
    let assignment = flags >> 4;
    if assignment > MID_SIDE || flags & 1 != 0 {
        return None;
    }
    let depth = [bits, 8, 12, 0, 16, 20, 24, 32][(flags >> 1 & 7) as usize];
    let n = first.leading_ones() as usize;
    if n == 1 || n > 6 + (sync & 1) as usize {
        return None;
    }
    let len = 4 + n.max(1);
    let mut number = u64::from(first & (127 >> n));
    for &b in data.get(5..len)? {
        if b & 192 != 128 {
            return None;
        }
        number = number * 64 + u64::from(b & 63);
    }
    // Minimum value by coded length, excluding overlong encodings (§9.1.5).
    if number < [0, 0, 128, 2048, 65536, 1 << 21, 1 << 26, 1 << 31][n] {
        return None;
    }
    let mut bytes = data[len..].iter().copied();
    let word = |b: &mut std::iter::Copied<std::slice::Iter<u8>>| {
        Some(u16::from_be_bytes([b.next()?, b.next()?]))
    };
    let count = match codes >> 4 {
        0 => return None,
        1 => 192,
        v @ 2..=5 => 144 << v,
        6 => bytes.next()? as usize + 1,
        7 => word(&mut bytes)?.checked_add(1)? as usize,
        v => 1 << v,
    };
    let sample_rate = match codes & 15 {
        15 => return None,
        14 => u32::from(word(&mut bytes)?) * 10,
        13 => word(&mut bytes)? as u32,
        12 => u32::from(bytes.next()?) * 1000,
        v => [
            rate, 88200, 176400, 192000, 8000, 16000, 22050, 24000, 32000, 44100, 48000, 96000,
        ][v as usize],
    };
    let len = data.len() - bytes.len();
    if depth < 4 || sample_rate == 0 || crc::header(&data[..len]) != bytes.next()? {
        return None;
    }
    let format = AudioFormat::new(
        sample_rate,
        if assignment < LEFT_SIDE {
            assignment as u16 + 1
        } else {
            2
        },
    );
    Some(Header {
        format,
        assignment,
        depth,
        count,
        len: len + 1,
    })
}
