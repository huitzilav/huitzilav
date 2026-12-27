// SPDX-License-Identifier: MPL-2.0
//! Settings and packets for the sound decoders that need both.
//!
//! The first byte chooses the settings: 0 takes them from the input (two bytes for their length, then the settings), any
//! other value those of a fixture. Random settings are almost never valid, so changes to a fixture get much further.
//! The second byte is the packet of the fixture to start with. Then come up to 16 steps, each with a byte that says what it is:
//!
//! - 0: change one byte of the settings (two bytes for the place, one for the change). The decoder is opened again before the
//!   next packet
//! - 1: reset
//! - 2: a packet from the input (one byte for its length)
//! - 3: the next packet of the fixture
//! - 4: the next packet of the fixture with one byte changed (two bytes for the place, one for the change)
//! - 5: the next packet of the fixture, cut short (two bytes for the length)

use huitzil_audio::AudioDecoder;
use huitzil_core::{Packet, PacketBuf, Track};

/// A good stream to start from.
pub struct Fixture {
    pub track: Track,
    pub packets: Vec<Vec<u8>>,
}

struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
    fn number(&mut self) -> Option<usize> {
        Some(usize::from(self.byte()?) | usize::from(self.byte()?) << 8)
    }
    fn take(&mut self, n: usize) -> &'a [u8] {
        let (head, rest) = self.0.split_at(n.min(self.0.len()));
        self.0 = rest;
        head
    }
}

fn change(data: &mut [u8], place: usize, by: u8) {
    if !data.is_empty() {
        data[place % data.len()] ^= by;
    }
}

fn packet(data: Vec<u8>) -> Packet {
    Packet {
        track_id: 1,
        pts: None,
        dts: None,
        duration: 0,
        keyframe: true,
        pos: 0,
        data: PacketBuf::from_vec(data),
        trim_start_samples: 0,
        trim_end_samples: 0,
        side_data: Vec::new(),
    }
}

/// Does what the input says. No packet may give more than `longest` samples per channel.
pub fn run(fixtures: &[Fixture], longest: usize, input: &[u8]) {
    steps(fixtures, longest, Input(input));
}

fn steps(fixtures: &[Fixture], longest: usize, mut input: Input) -> Option<()> {
    let choice = usize::from(input.byte()?);
    let fixture = &fixtures[choice.saturating_sub(1) % fixtures.len()];
    let first = usize::from(input.byte()?);
    let mut track = fixture.track.clone();
    if choice == 0 {
        let size = input.number()?;
        track.codec.extradata = input.take(size).to_vec();
    }
    let mut decoder: Option<AudioDecoder> = None;
    let mut changed = true;
    let mut next = fixture.packets.iter().cycle().skip(first);
    let mut out = Vec::new();
    for _ in 0..16 {
        let data = match input.byte()? % 6 {
            0 => {
                let (place, by) = (input.number()?, input.byte()?);
                change(&mut track.codec.extradata, place, by);
                changed = true;
                continue;
            }
            1 => {
                if let Some(d) = &mut decoder {
                    d.reset();
                }
                continue;
            }
            2 => {
                let size = input.byte()?;
                input.take(size.into()).to_vec()
            }
            step => {
                let mut data = next.next()?.clone();
                match step {
                    4 => {
                        let (place, by) = (input.number()?, input.byte()?);
                        change(&mut data, place, by);
                    }
                    5 => data.truncate(input.number()?),
                    _ => {}
                }
                data
            }
        };
        if std::mem::take(&mut changed) {
            decoder = AudioDecoder::new(&track).ok();
        }
        let Some(decoder) = &mut decoder else {
            continue;
        };
        match decoder.decode(&packet(data), &mut out) {
            Ok(decoded) => {
                let format = decoder.format();
                assert_eq!(out.len(), decoded.frames * usize::from(format.channels));
                assert!(decoded.frames <= longest);
                assert!(out.iter().all(|x| x.is_finite()));
            }
            Err(_) => assert!(out.is_empty()),
        }
    }
    Some(())
}
