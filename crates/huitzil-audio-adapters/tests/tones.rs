// SPDX-License-Identifier: MPL-2.0
//! Files with another tone in each channel. `fixtures/make.sh` says how they were made.
#![forbid(unsafe_code)]
#![cfg(all(feature = "aac", feature = "opus"))]
use huitzil_audio::{AudioFormat, Codecs, Error};
use huitzil_audio_adapters::{OpusPure, Ruaac};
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
fn read(data: &'static [u8]) -> (Track, Vec<Packet>) {
    let format = detect_format(data).unwrap();
    let limits = Limits::default();
    let mut demuxer = AnyDemuxer::open(format, File(data), HeapAllocator, limits).unwrap();
    let mut packets = vec![];
    while let Some(packet) = demuxer.read_packet().unwrap() {
        packets.push(packet);
    }
    (demuxer.tracks()[0].clone(), packets)
}
fn codecs() -> Codecs {
    Codecs::empty().fall_back(Ruaac).fall_back(OpusPure)
}
fn decode(track: &Track, packets: &[Packet]) -> (AudioFormat, Vec<f32>) {
    decode_with(&codecs(), track, packets)
}
fn decode_with(codecs: &Codecs, track: &Track, packets: &[Packet]) -> (AudioFormat, Vec<f32>) {
    let mut decoder = codecs.open(track).unwrap();
    let (mut out, mut all) = (vec![], vec![]);
    for packet in packets {
        decoder.decode(packet, &mut out).unwrap();
        all.extend_from_slice(&out);
    }
    (decoder.format(), all)
}
/// How strong the tone of `hz` is in 0.2 s of one channel.
fn strength(samples: &[f32], format: AudioFormat, channel: usize, hz: usize) -> f64 {
    let frames = samples.chunks_exact(format.channels.into());
    let (mut re, mut im) = (0.0, 0.0);
    for (i, frame) in frames.skip(4800).take(9600).enumerate() {
        let angle = std::f64::consts::TAU * (i * hz) as f64 / 48000.0;
        re += f64::from(frame[channel]) * angle.cos();
        im += f64::from(frame[channel]) * angle.sin();
    }
    re.hypot(im) / 4800.0
}

macro_rules! files {
    ($($name:literal $channels:literal $layout:literal $frames:literal,)*) => {
        [$(($name, include_bytes!(concat!("fixtures/", $name)).as_slice(), $channels, $layout, $frames)),*]
    };
}

// The tones last 19200 samples. The MP4 reader doesn't cut the padding at the end yet, and MPEG-TS can't say what to cut.
#[test]
fn every_channel_in_its_place() {
    for (name, data, channels, layout, frames) in files! {
        "aac-1.mkv" 1 0x4 19456,
        "aac-2.mp4" 2 0x3 19456,
        "aac-2.ts" 2 0x3 20480,
        "aac-3.mkv" 3 0x7 19456,
        "aac-4.mp4" 4 0x107 19456,
        "aac-5.mkv" 5 0x37 19456,
        "aac-6.mp4" 6 0x3f 19456,
        "aac-6.ts" 6 0x3f 20480,
        "aac-8.mkv" 8 0xff 19456,
        "opus-1.mkv" 1 0x4 19200,
        "opus-2.mp4" 2 0x3 19848,
        "opus-3.mkv" 3 0x7 19200,
        "opus-4.mp4" 4 0x33 19848,
        "opus-5.mkv" 5 0x37 19200,
        "opus-6.mkv" 6 0x3f 19200,
        "opus-6.mp4" 6 0x3f 19848,
        "opus-7.mkv" 7 0x70f 19200,
        "opus-8.mkv" 8 0x63f 19200,
    } {
        let (track, packets) = read(data);
        let (format, samples) = decode(&track, &packets);
        assert_eq!(
            (format.sample_rate, format.channels, format.layout),
            (48000, channels, layout),
            "{name}"
        );
        let count = samples.len() / usize::from(channels);
        assert_eq!(count, frames, "{name}");
        let bass = layout & 8 != 0;
        let hz = |i| if bass && i == 3 { 60 } else { 300 + 170 * i };
        for channel in 0..channels.into() {
            for tone in 0..channels.into() {
                let found = strength(&samples, format, channel, hz(tone));
                // The AAC encoder changed some tones by up to 12 %, FFmpeg says the same.
                let (wanted, limit) = if channel == tone {
                    (0.3, 0.04)
                } else {
                    (0.0, 0.02)
                };
                assert!(
                    (found - wanted).abs() < limit,
                    "{name}: {tone} in {channel} is {found}"
                );
            }
        }
    }
}

/// ADA-D05. HE-AAC plays at its full rate, also when the settings don't mention it, as always in MPEG-TS. The MP4
/// reader then counts the sound to cut at the lower rate (docs/known-issues.md).
#[test]
fn he_aac_in_every_place() {
    for (name, data, channels, layout, frames) in files! {
        "he-2.mkv" 2 0x3 19200,
        "he-2.mp4" 2 0x3 19518,
        "he-2-unsaid.mp4" 2 0x3 22047,
        "he-2.ts" 2 0x3 24576,
        "he-6.mkv" 6 0x3f 19200,
    } {
        let (track, packets) = read(data);
        let (format, samples) = decode(&track, &packets);
        let found = (format.sample_rate, format.channels, format.layout);
        assert_eq!(found, (48000, channels, layout), "{name}");
        assert_eq!(samples.len() / usize::from(channels), frames, "{name}");
        for channel in 0..channels.into() {
            for tone in 0..usize::from(channels) {
                let bass = channels == 6 && tone == 3;
                let hz = if bass { 60 } else { 300 + 170 * tone };
                let found = strength(&samples, format, channel, hz);
                let wanted = if channel == tone { 0.3 } else { 0.0 };
                assert!(
                    (found - wanted).abs() < 0.02,
                    "{name}: {tone} in {channel} is {found}"
                );
            }
        }
    }
}

/// ADA-D05. One channel in the packets, and what makes two of it: 0.4 on the left and 0.1 on the right.
#[test]
fn parametric_stereo() {
    for (name, data, ..) in files! { "he2-2.mkv" 2 0 0, "he2-2.ts" 2 0 0, } {
        let (mut track, packets) = read(data);
        let said = track.codec.extradata.clone();
        // As a file says it that knows nothing of the second channel, or of HE-AAC at all.
        for settings in [said.clone(), vec![0x2b, 0x09, 0x88, 0], vec![0x13, 0x08]] {
            if !said.is_empty() {
                track.codec.extradata = settings;
            }
            let (format, samples) = decode(&track, &packets);
            let found = (format.sample_rate, format.channels, format.layout);
            assert_eq!(found, (48000, 2, 3), "{name}");
            // The encoder's delay is not cut in MPEG-TS.
            let sides = [0, 1].map(|c| strength(&samples[2 * 9600..], format, c, 640));
            assert!((sides[0] - 0.4).abs() < 0.02, "{name}: {sides:?}");
            assert!((sides[1] - 0.1).abs() < 0.02, "{name}: {sides:?}");
        }
    }
}

/// The decoder that comes with the engine, from the same files.
#[test]
fn built_in_opus_agrees() {
    for (name, data, ..) in files! {
        "opus-1.mkv" 1 0 0, "opus-2.mp4" 2 0 0, "opus-3.mkv" 3 0 0, "opus-4.mp4" 4 0 0, "opus-5.mkv" 5 0 0,
        "opus-6.mkv" 6 0 0, "opus-6.mp4" 6 0 0, "opus-7.mkv" 7 0 0, "opus-8.mkv" 8 0 0,
    } {
        let (track, packets) = read(data);
        let (format, samples) = decode_with(&Codecs::builtin(), &track, &packets);
        let (expected_format, expected) = decode(&track, &packets);
        assert_eq!(format, expected_format, "{name}");
        assert_eq!(samples.len(), expected.len(), "{name}");
        let differences = samples.iter().zip(&expected).map(|(a, b)| (a - b).abs());
        assert!(differences.fold(0.0, f32::max) < 1e-5, "{name}");
    }
}

#[test]
fn a_reset_starts_afresh() {
    for (_, data, ..) in
        files! { "aac-6.mp4" 6 0 0, "aac-2.ts" 2 0 0, "opus-2.mp4" 2 0 0, "opus-6.mkv" 6 0 0, }
    {
        let (track, packets) = read(data);
        let mut decoder = codecs().open(&track).unwrap();
        let mut rounds = [vec![], vec![]];
        for round in &mut rounds {
            let mut out = vec![];
            for packet in &packets {
                decoder.decode(packet, &mut out).unwrap();
                round.extend_from_slice(&out);
            }
            decoder.reset();
        }
        assert!(rounds[0] == rounds[1]);
    }
}

#[test]
fn damaged_packets_do_no_harm() {
    for (_, data, ..) in files! { "aac-6.mp4" 6 0 0, "aac-2.ts" 2 0 0, "he-6.mkv" 6 0 0, "he2-2.ts" 2 0 0, "opus-1.mkv" 1 0 0, "opus-8.mkv" 8 0 0, }
    {
        let (track, packets) = read(data);
        let mut decoder = codecs().open(&track).unwrap();
        let mut out = vec![];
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
                }
            }
            let mut p = packets[0].clone();
            p.data = PacketBuf::from_vec(vec![]);
            assert!(decoder.decode(&p, &mut out).is_err());
        }
        // Good packets work again.
        decoder.reset();
        for packet in &packets {
            decoder.decode(packet, &mut out).unwrap();
        }
    }
}

#[test]
fn the_gain_of_opus() {
    for (_, data, ..) in files! { "opus-2.mp4" 2 0 0, "opus-6.mkv" 6 0 0, } {
        let (mut track, packets) = read(data);
        let (_, plain) = decode(&track, &packets);
        // 6 dB less, in 1/256 dB.
        let gain = -6 * 256i16;
        let settings = &mut track.codec.extradata;
        if settings.starts_with(b"OpusHead") {
            settings[16..18].copy_from_slice(&gain.to_le_bytes());
        } else {
            settings[8..10].copy_from_slice(&gain.to_be_bytes());
        }
        let (_, quiet) = decode(&track, &packets);
        let factor = 10f32.powf(-6.0 / 20.0);
        for (a, b) in plain.iter().zip(&quiet) {
            assert!((a * factor - b).abs() < 1e-5);
        }
    }
}

#[test]
fn what_is_refused() {
    let open = |track: &Track| codecs().open(track).err();
    let (mut aac, _) = read(include_bytes!("fixtures/aac-2.mp4"));
    let lc = aac.codec.extradata.clone();
    assert_eq!(lc[..2], [0x11, 0x90]);
    for settings in [
        &[0x11][..],               // too short
        &[0x11, 0x94],             // 960 samples in a frame
        &[0x11, 0x80],             // the channels are missing
        &[0x17, 0x80, 0, 0, 0x10], // a rate of 0
        &[0x09, 0x90],             // AAC Main
        &[0x16, 0x90],             // reserved rate
    ] {
        aac.codec.extradata = settings.to_vec();
        assert_eq!(open(&aac), Some(Error::Unsupported), "{settings:02x?}");
    }
    for settings in [
        &[0x2b, 0x11, 0x88, 0][..],      // HE-AAC, said first
        &[0xeb, 0x09, 0x88, 0],          // HE-AAC version 2
        &[0x13, 0x10, 0x56, 0xe5, 0x98], // HE-AAC, said behind
        &[0x11, 0x90, 0x56, 0xe5, 0],    // the same words, but the extension is absent
    ] {
        aac.codec.extradata = settings.to_vec();
        assert_eq!(open(&aac), None, "{settings:02x?}");
    }

    let (mut opus, _) = read(include_bytes!("fixtures/opus-6.mkv"));
    let head = opus.codec.extradata.clone();
    for (at, value) in [
        (8, 16),
        (9, 0),
        (9, 9),
        (18, 0),
        (18, 2),
        (18, 255),
        (19, 5),
        (20, 1),
        (21, 1),
    ] {
        opus.codec.extradata = head.clone();
        opus.codec.extradata[at] = value;
        assert_eq!(open(&opus), Some(Error::Unsupported), "{at}");
    }
    opus.codec.extradata = head[..18].to_vec();
    assert_eq!(open(&opus), Some(Error::Unsupported));
    opus.codec.extradata = head[..19].to_vec(); // as from MPEG-TS
    assert_eq!(open(&opus), None);
    opus.codec.codec = CodecId::Dts;
    assert_eq!(open(&opus), Some(Error::Unsupported));
}

#[test]
fn adts_headers() {
    let (track, packets) = read(include_bytes!("fixtures/aac-2.ts"));
    assert!(track.codec.extradata.is_empty());
    let mut decoder = codecs().open(&track).unwrap();
    let mut out = vec![];
    let mut change = |at: usize, value: u8| {
        let mut p = packets[0].clone();
        let mut bytes = p.data.to_vec();
        bytes[at] = value;
        p.data = PacketBuf::from_vec(bytes);
        decoder.decode(&p, &mut out)
    };
    let good = packets[0].data.to_vec();
    assert_eq!(change(0, 0xfe), Err(Error::Damaged));
    assert_eq!(change(2, good[2] & 0x3f), Err(Error::Unsupported)); // AAC Main
    assert_eq!(change(2, good[2] | 0x3c), Err(Error::Unsupported)); // reserved rate
    assert_eq!(change(6, good[6] | 1), Err(Error::Unsupported)); // two blocks
    assert_eq!(change(3, good[3] | 3), Err(Error::Damaged)); // longer than the packet
    // Another number of channels in the middle is followed.
    decoder.decode(&packets[0], &mut out).unwrap();
    assert_eq!(decoder.format().channels, 2);
    let (_, six) = read(include_bytes!("fixtures/aac-6.ts"));
    assert!(decoder.decode(&six[0], &mut out).unwrap().format_changed);
    assert_eq!((decoder.format().channels, out.len()), (6, 6 * 1024));
}
