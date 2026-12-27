// SPDX-License-Identifier: MPL-2.0
//! Reads and decodes the files with another tone in each channel. `fixtures/make.sh` says how they were made.
use huitzil_audio::{AudioFormat, Codecs};
use huitzil_container::{any::AnyDemuxer, detect_format};
use huitzil_core::*;

struct File(&'static [u8]);
impl ByteSource for File {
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
pub fn read(data: &'static [u8]) -> (Track, Vec<Packet>) {
    let format = detect_format(data).unwrap();
    let limits = Limits::default();
    let mut demuxer = AnyDemuxer::open(format, File(data), HeapAllocator, limits).unwrap();
    let mut packets = vec![];
    while let Some(packet) = demuxer.read_packet().unwrap() {
        packets.push(packet);
    }
    (demuxer.tracks()[0].clone(), packets)
}
pub fn decode_with(codecs: &Codecs, track: &Track, packets: &[Packet]) -> (AudioFormat, Vec<f32>) {
    let mut decoder = codecs.open(track).unwrap();
    let (mut out, mut all) = (vec![], vec![]);
    for packet in packets {
        decoder.decode(packet, &mut out).unwrap();
        all.extend_from_slice(&out);
    }
    (decoder.format(), all)
}
/// How strong the tone of `hz` is in 0.2 s of one channel.
pub fn strength(samples: &[f32], format: AudioFormat, channel: usize, hz: usize) -> f64 {
    let frames = samples.chunks_exact(format.channels.into());
    let (mut re, mut im) = (0.0, 0.0);
    for (i, frame) in frames.skip(4800).take(9600).enumerate() {
        let angle = std::f64::consts::TAU * (i * hz) as f64 / 48000.0;
        re += f64::from(frame[channel]) * angle.cos();
        im += f64::from(frame[channel]) * angle.sin();
    }
    re.hypot(im) / 4800.0
}

/// How much the sound differs when it is decoded once more after a reset.
pub fn change_after_reset(codecs: &Codecs, data: &'static [u8]) -> f32 {
    let (track, packets) = read(data);
    let mut decoder = codecs.open(&track).unwrap();
    let [first, second] = [(); 2].map(|()| {
        let (mut out, mut all) = (vec![], vec![]);
        for packet in &packets {
            decoder.decode(packet, &mut out).unwrap();
            all.extend_from_slice(&out);
        }
        decoder.reset();
        all
    });
    assert_eq!(first.len(), second.len());
    let differences = first.iter().zip(&second).map(|(a, b)| (a - b).abs());
    differences.fold(0.0, f32::max)
}
/// Decodes packets with some bits changed or the end missing, and then good ones.
/// Returns how many of them were refused.
pub fn damage(codecs: &Codecs, data: &'static [u8]) -> usize {
    let (track, packets) = read(data);
    let mut decoder = codecs.open(&track).unwrap();
    let (mut out, mut refused) = (vec![], 0);
    let mut state = 1u32;
    for round in 0..20 {
        for packet in &packets {
            let mut p = packet.clone();
            let mut bytes = p.data.to_vec();
            for _ in 0..=round % 4 {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let at = (state >> 8) as usize % bytes.len();
                bytes[at] ^= 1 << (state >> 29);
            }
            bytes.truncate(bytes.len() - round % 3 * (bytes.len() / 7));
            p.data = PacketBuf::from_vec(bytes);
            if decoder.decode(&p, &mut out).is_err() {
                assert!(out.is_empty());
                refused += 1;
            }
        }
        let mut p = packets[0].clone();
        p.data = PacketBuf::from_vec(vec![]);
        assert!(decoder.decode(&p, &mut out).is_err());
    }
    decoder.reset();
    for packet in &packets {
        decoder.decode(packet, &mut out).unwrap();
    }
    refused
}

#[macro_export]
macro_rules! files {
    ($($name:literal $channels:literal $layout:literal $frames:literal,)*) => {
        [$(($name, include_bytes!(concat!("fixtures/", $name)).as_slice(), $channels, $layout, $frames)),*]
    };
}
