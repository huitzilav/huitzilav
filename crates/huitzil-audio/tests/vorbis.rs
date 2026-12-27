// SPDX-License-Identifier: MPL-2.0
//! Vorbis files against the samples of other decoders. `fixtures/vorbis/make.sh` says how all of them were made.
#![forbid(unsafe_code)]
#![cfg(feature = "vorbis")]
mod vorbis_support;
use huitzil_audio::AudioDecoder;
use huitzil_container::any::AnyDemuxer;
use huitzil_container::detect_format;
use huitzil_core::*;
use vorbis_support::Random;

struct File {
    name: &'static str,
    data: &'static [u8],
    channels: usize,
    rate: u32,
    layout: u32,
}
macro_rules! files {
    ($($name:literal, $channels:literal, $rate:literal, $layout:literal;)*) => {
        [$(File {
            name: $name,
            data: include_bytes!(concat!("fixtures/vorbis/", $name)),
            channels: $channels,
            rate: $rate,
            layout: $layout,
        }),*]
    };
}
static FILES: [File; 14] = files! {
    "mono_8k.ogg", 1, 8000, 0x4;
    "bursts_48k.mkv", 2, 48000, 0x3;
    "bursts_96k.ogg", 2, 96000, 0x3;
    "noise_44k.webm", 2, 44100, 0x3;
    "builtin_44k.mkv", 2, 44100, 0x3;
    "ch3.mkv", 3, 48000, 0x7;
    "ch4.ogg", 4, 48000, 0x33;
    "ch5.mkv", 5, 48000, 0x37;
    "ch6.ogg", 6, 48000, 0x3f;
    "ch7.mkv", 7, 48000, 0x70f;
    "ch8.ogg", 8, 48000, 0x63f;
    "floor0.ogg", 1, 44100, 0x4;
    "submaps.ogg", 3, 32000, 0x7;
    "large_book.ogg", 4, 48000, 0x33;
};
/// For each file: the number of frames, the energy of each channel, and `STRETCHES` times a position with `STRETCH` frames.
static REFERENCE: &[u8] = include_bytes!("fixtures/vorbis/reference.bin");
const STRETCHES: usize = 4;
const STRETCH: usize = 64;

struct Input(&'static [u8]);
impl ByteSource for Input {
    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let data = self.0.get(at as usize..).unwrap_or_default();
        let n = buf.len().min(data.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        true
    }
}

fn load(file: &File) -> (Track, Vec<Packet>) {
    let format = detect_format(file.data).unwrap();
    let mut demuxer =
        AnyDemuxer::open(format, Input(file.data), HeapAllocator, Limits::default()).unwrap();
    let track = demuxer.tracks()[0].clone();
    let mut packets = vec![];
    while let Some(p) = demuxer.read_packet().unwrap() {
        packets.push(p);
    }
    (track, packets)
}

/// The samples of each packet, and nothing for a packet with an error.
fn decode(decoder: &mut AudioDecoder, packets: &[Packet]) -> Vec<Option<Vec<f32>>> {
    let mut out = vec![];
    packets
        .iter()
        .map(|p| {
            let result = decoder.decode(p, &mut out);
            assert!(out.iter().all(|x| x.is_finite()));
            assert!(result.is_ok() || out.is_empty());
            result.ok().map(|_| out.clone())
        })
        .collect()
}

fn energy(samples: &[f32], channels: usize, c: usize) -> f64 {
    let channel = samples.iter().skip(c).step_by(channels);
    channel.map(|&x| f64::from(x) * f64::from(x)).sum()
}

struct Reader(&'static [u8]);
impl Reader {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let (head, rest) = self.0.split_first_chunk().unwrap();
        self.0 = rest;
        *head
    }
    fn int(&mut self) -> usize {
        u32::from_le_bytes(self.take()) as usize
    }
}

#[test]
#[ignore = "writes the reference samples from raw files"]
fn write_reference() {
    let Some(folder) = std::env::var_os("HUITZIL_RAW") else {
        return;
    };
    let mut out = vec![];
    for file in &FILES {
        let path = std::path::Path::new(&folder).join(format!("{}.f32", file.name));
        let raw = std::fs::read(path).unwrap();
        let samples: Vec<f32> = raw
            .as_chunks()
            .0
            .iter()
            .map(|&b| f32::from_le_bytes(b))
            .collect();
        let frames = samples.len() / file.channels;
        out.extend((frames as u32).to_le_bytes());
        for c in 0..file.channels {
            out.extend(energy(&samples, file.channels, c).to_le_bytes());
        }
        let loudest = (0..samples.len())
            .max_by(|&a, &b| samples[a].abs().total_cmp(&samples[b].abs()))
            .unwrap();
        let last = frames - STRETCH;
        for at in [0, loudest / file.channels, frames / 3, last] {
            let at = at.min(last);
            out.extend((at as u32).to_le_bytes());
            for x in &samples[at * file.channels..][..STRETCH * file.channels] {
                out.extend(x.to_le_bytes());
            }
        }
    }
    let target = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/vorbis/reference.bin"
    );
    std::fs::write(target, out).unwrap();
}

/// VOR-D02 and VOR-D11 as well: order of the channels, and the number of samples with and without a lead-in in the file.
#[test]
fn files_match_other_decoders() {
    let mut reference = Reader(REFERENCE);
    for file in &FILES {
        let (track, packets) = load(file);
        let mut decoder = AudioDecoder::new(&track).unwrap();
        let blocks = decode(&mut decoder, &packets);
        let samples: Vec<f32> = blocks.into_iter().flat_map(Option::unwrap).collect();
        let format = decoder.format();
        assert_eq!(
            (format.sample_rate, format.channels as usize, format.layout),
            (file.rate, file.channels, file.layout),
            "{}",
            file.name
        );
        assert_eq!(
            samples.len(),
            reference.int() * file.channels,
            "{}",
            file.name
        );
        // The reference program works floor 0 out with less precision.
        let limit = if file.name == "floor0.ogg" {
            5e-6
        } else {
            3e-7
        };
        for c in 0..file.channels {
            let expected = f64::from_le_bytes(reference.take());
            let got = energy(&samples, file.channels, c);
            assert!(
                (got / expected - 1.).abs() < 20. * f64::from(limit),
                "{} {c}",
                file.name
            );
        }
        let peak = samples.iter().fold(1f32, |m, x| m.max(x.abs()));
        for _ in 0..STRETCHES {
            let at = reference.int();
            for (i, x) in samples[at * file.channels..][..STRETCH * file.channels]
                .iter()
                .enumerate()
            {
                let expected = f32::from_le_bytes(reference.take());
                assert!(
                    (x - expected).abs() <= limit * peak,
                    "{} from {at}, {i}: {x} instead of {expected}",
                    file.name
                );
            }
        }
    }
    assert!(reference.0.is_empty());
}

fn damage(packet: &mut Vec<u8>, kind: u32, random: &mut Random) {
    let at = random.next() as usize % packet.len();
    match kind {
        0 => packet[at] ^= 1 << (random.next() % 8),
        1 => packet.truncate(at),
        _ => packet[at..]
            .iter_mut()
            .for_each(|b| *b = random.next() as u8),
    }
}

/// VOR-D06 and VOR-D08: a damaged packet harms only itself and the next one.
fn check_damage(name: &str) {
    let mut random = Random(77);
    let file = FILES.iter().find(|f| f.name.starts_with(name)).unwrap();
    let (track, packets) = load(file);
    let mut decoder = AudioDecoder::new(&track).unwrap();
    let good = decode(&mut decoder, &packets);
    let step = (packets.len() / 12).max(1);
    for i in (1..packets.len()).step_by(step) {
        for kind in 0..3 {
            let mut some = packets[i - 1..packets.len().min(i + 4)].to_vec();
            let mut data = some[1].data.to_vec();
            damage(&mut data, kind, &mut random);
            some[1].data = PacketBuf::from_vec(data);
            some[0].trim_start_samples = 0;
            decoder.reset();
            let bad = decode(&mut decoder, &some);
            for (j, block) in bad.iter().enumerate().skip(3) {
                assert_eq!(*block, good[i - 1 + j], "{name} {i} {kind} {j}");
            }
        }
    }
}
macro_rules! damage_tests {
    ($($name:ident)*) => {
        mod damaged_packets {
            $(#[test]
            fn $name() {
                super::check_damage(stringify!($name));
            })*
        }
    };
}
damage_tests! {
    mono_8k bursts_48k bursts_96k noise_44k builtin_44k ch3 ch4 ch5 ch6 ch7 ch8 floor0 submaps large_book
}

fn check_headers(files: &[File], step: usize) {
    for file in files {
        let (mut track, packets) = load(file);
        let good = track.codec.extradata.clone();
        for at in (0..good.len()).step_by(step) {
            track.codec.extradata.clone_from(&good);
            track.codec.extradata[at] ^= 1 << (at % 8);
            if let Ok(mut decoder) = AudioDecoder::new(&track) {
                decode(&mut decoder, &packets[..4]);
            }
        }
    }
}
#[test]
fn damaged_headers() {
    check_headers(&FILES[..5], 67);
}
#[test]
fn damaged_headers_in_hand_made_streams() {
    check_headers(&FILES[11..], 1);
}

#[test]
fn starts_again_after_a_reset() {
    let (track, packets) = load(&FILES[2]);
    let mut decoder = AudioDecoder::new(&track).unwrap();
    let all = decode(&mut decoder, &packets);
    assert_eq!(all[0].as_deref(), Some(&[][..]));
    decoder.reset();
    let again = decode(&mut decoder, &packets[7..12]);
    assert_eq!(again[0].as_deref(), Some(&[][..]));
    assert_eq!(again[1..], all[8..12]);
}

/// Both block sizes are there, otherwise the files don't test the change between them.
#[test]
fn files_have_short_and_long_blocks() {
    for file in &FILES[1..4] {
        let (track, packets) = load(file);
        let mut decoder = AudioDecoder::new(&track).unwrap();
        let mut sizes: Vec<_> = decode(&mut decoder, &packets[2..packets.len() - 1])[1..]
            .iter()
            .map(|b| b.as_ref().unwrap().len() / 2)
            .collect();
        sizes.sort_unstable();
        sizes.dedup();
        assert!(sizes.len() >= 3, "{}: {sizes:?}", file.name);
    }
}
