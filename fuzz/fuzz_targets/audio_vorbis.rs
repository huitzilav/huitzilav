// SPDX-License-Identifier: MPL-2.0
#![no_main]

//! Vorbis settings and packets.
//!
//! The first byte chooses the settings: 0 takes them from the input (two bytes for their length, then the settings), any
//! other value those of a fixture. Random settings are almost never valid, so changes to a fixture get much further.
//! Then come up to 64 steps, each with a byte that says what it is:
//!
//! - 0: change one byte of the settings (two bytes for the place, one for the change). The decoder is opened again before the
//!   next packet
//! - 1: reset
//! - 2: a packet from the input (one byte for its length)
//! - 3: the next packet of the fixture
//! - 4: the next packet of the fixture with one byte changed (two bytes for the place, one for the change)
//! - 5: the next packet of the fixture, cut short (two bytes for the length)

use huitzil_audio::AudioDecoder;
use huitzil_container::{any::AnyDemuxer, detect_format};
use huitzil_core::{HeapAllocator, Limits, Packet, PacketBuf, Track};
use huitzil_fuzz::{Control, Host};
use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

macro_rules! fixtures {
    ($($name:literal)*) => {
        [$(include_bytes!(concat!("../../crates/huitzil-audio/tests/fixtures/vorbis/", $name)).as_slice()),*]
    };
}
struct Fixture {
    track: Track,
    packets: Vec<Vec<u8>>,
}
static FIXTURES: LazyLock<Vec<Fixture>> = LazyLock::new(|| {
    let files = fixtures![
        "floor0.ogg" "submaps.ogg" "large_book.ogg" "mono_8k.ogg" "bursts_48k.mkv" "builtin_44k.mkv" "ch6.ogg"
    ];
    files.into_iter().map(load).collect()
});

fn load(data: &'static [u8]) -> Fixture {
    let (control, _) = Control::split(&[0; 8]).expect("eight bytes");
    let source = Host::new(control).source(data.into());
    let format = detect_format(data).expect("a known format");
    let mut demuxer = AnyDemuxer::open(format, source, HeapAllocator, Limits::default())
        .unwrap_or_else(|_| panic!("a good file"));
    let track = demuxer.tracks()[0].clone();
    let mut packets = Vec::new();
    while let Ok(Some(p)) = demuxer.read_packet() {
        packets.push(p.data.to_vec());
    }
    Fixture { track, packets }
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

fn run(mut input: Input) -> Option<()> {
    let choice = usize::from(input.byte()?);
    let fixture = &FIXTURES[choice.saturating_sub(1) % FIXTURES.len()];
    let mut track = fixture.track.clone();
    if choice == 0 {
        let size = input.number()?;
        track.codec.extradata = input.take(size).to_vec();
    }
    let mut decoder: Option<AudioDecoder> = None;
    let mut changed = true;
    let mut next = fixture.packets.iter().cycle();
    let mut out = Vec::new();
    for _ in 0..64 {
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
                assert!(decoded.frames <= 4096);
                assert!(out.iter().all(|x| x.is_finite()));
            }
            Err(_) => assert!(out.is_empty()),
        }
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    run(Input(data));
});
