// SPDX-License-Identifier: MPL-2.0
use crate::audio_io::Error;
pub(crate) fn word(d: &[u8]) -> u16 {
    u16::from_le_bytes([d[0], d[1]])
}
pub(crate) fn long(d: &[u8]) -> u32 {
    u32::from_le_bytes(d[..4].try_into().unwrap())
}

pub(crate) struct WaveFormat {
    pub tag: u16,
    pub channels: u16,
    pub rate: u32,
    pub align: usize,
    pub bits: u8,
}
pub(crate) fn parse(d: &[u8]) -> Result<WaveFormat, Error> {
    if d.len() < 16 {
        return Err(Error::NoSync);
    }
    let mut tag = word(d);
    let channels = word(&d[2..]);
    let rate = long(&d[4..]);
    let align = usize::from(word(&d[12..]));
    let bits = u8::try_from(word(&d[14..])).map_err(|_| Error::NoSync)?;
    if tag == 65534 {
        if d.len() < 40
            || word(&d[16..]) < 22
            || d[26..40] != [0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]
        {
            return Err(Error::NoSync);
        }
        tag = word(&d[24..])
    }
    Ok(WaveFormat {
        tag,
        channels,
        rate,
        align,
        bits,
    })
}
