// SPDX-License-Identifier: MPL-2.0
//! What a file says about its Opus track: RFC 7845 §5.1, and the `dOps` box of MP4 files.
use huitzil_core::Track;

/// Stands for a channel that no stream has.
pub(super) const SILENT: u8 = 255;

/// OPU-D03. For each number of channels the streams, how many of them are pairs, and the channel of each.
const USUAL: [&[u8]; 8] = [
    &[1, 0, 0],
    &[1, 1, 0, 1],
    &[2, 1, 0, 2, 1],
    &[2, 2, 0, 1, 2, 3],
    &[3, 2, 0, 4, 1, 2, 3],
    &[4, 2, 0, 4, 1, 2, 3, 5],
    &[4, 3, 0, 4, 1, 2, 3, 5, 6],
    &[5, 3, 0, 6, 1, 2, 3, 4, 5, 7],
];
/// OPU-D04. The Opus channel at each place in WAVE order.
const WAVE: [&[usize]; 8] = [
    &[0],
    &[0, 1],
    &[0, 2, 1],
    &[0, 1, 2, 3],
    &[0, 2, 1, 3, 4],
    &[0, 2, 1, 5, 3, 4],
    &[0, 2, 1, 6, 5, 3, 4],
    &[0, 2, 1, 7, 5, 6, 3, 4],
];

#[derive(Debug, PartialEq)]
pub(super) struct Settings {
    pub streams: usize,
    pub pairs: usize,
    /// For each place in WAVE order the channel, counted through all streams.
    pub map: Vec<u8>,
    pub gain: f32,
}
impl Settings {
    pub fn of(track: &Track) -> Option<Self> {
        let data = &track.codec.extradata;
        if data.is_empty() {
            // OPU-D02. One or two channels need no settings.
            let channels = track.codec.audio?.channels;
            return Self::new(channels.try_into().ok()?, 0, 0, &[]);
        }
        Self::read(data)
    }

    /// OPU-D01.
    pub fn read(data: &[u8]) -> Option<Self> {
        let (data, from_bytes): (_, fn([u8; 2]) -> i16) = match data.strip_prefix(b"OpusHead") {
            Some(data) => (data, i16::from_le_bytes),
            None => (data, i16::from_be_bytes),
        };
        let (head, table) = data.split_at_checked(11)?;
        // The upper half of the version is for changes that old readers can't handle.
        if head[0] >= 16 {
            return None;
        }
        Self::new(head[1], from_bytes([head[8], head[9]]), head[10], table)
    }

    fn new(channels: u8, gain: i16, family: u8, table: &[u8]) -> Option<Self> {
        let count = usize::from(channels);
        let usual = *USUAL.get(count.checked_sub(1)?)?;
        let table = match family {
            0 if count <= 2 => usual,
            1 if table.is_empty() => usual,
            1 => table,
            _ => return None,
        };
        let (&[streams, pairs], map) = table.split_first_chunk()?;
        let map = map.get(..count)?;
        let all = streams.checked_add(pairs)?;
        if streams == 0 || pairs > streams || map.iter().any(|&c| c >= all && c != SILENT) {
            return None;
        }
        Some(Self {
            streams: streams.into(),
            pairs: pairs.into(),
            map: WAVE[count - 1].iter().map(|&place| map[place]).collect(),
            gain: (std::f64::consts::LN_2 * f64::from(6.488_141e-4_f32 * f32::from(gain))).exp()
                as f32,
        })
    }
}
