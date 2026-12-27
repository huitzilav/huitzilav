// SPDX-License-Identifier: MPL-2.0
//! Streams from the encoder of libopus 1.6.1 with what its decoder makes of them.
use super::packet::Mode;
use super::*;

/// The samples may differ by this much from those of libopus, full scale is 1.
const ROUNDING: f32 = 2e-6;

struct Recorded {
    /// `None` for a reset.
    data: Option<&'static [u8]>,
    /// Samples per channel, and four of them from all over the packet.
    count: usize,
    samples: [f32; 4],
}

/// Sound made for this test, in packets of 2.5 to 120 ms that go back and forth between SILK, hybrid and CELT. Some frames
/// are left out as silence, and some packets are lost. The first stream has two channels and a gain, the second eight
/// channels, and the third four in an unusual order of which one is silent. The short ones after them go through a change of
/// mode each: with and without the extra 5 ms for it, after a loss, and with frames left out right behind it.
fn streams() -> Vec<(&'static [u8], Vec<Recorded>)> {
    fn take<const N: usize>(from: &mut &'static [u8]) -> [u8; N] {
        let (first, rest) = from.split_first_chunk().unwrap();
        *from = rest;
        *first
    }
    let mut file: &[u8] = include_bytes!("../../tests/fixtures/opus/streams.bin");
    let mut streams = Vec::new();
    while !file.is_empty() {
        let [length] = take(&mut file);
        let (settings, rest) = file.split_at(length.into());
        file = rest;
        let [count] = take(&mut file);
        let packets = (0..count).map(|_| {
            let length = u16::from_le_bytes(take(&mut file));
            if length == u16::MAX {
                return Recorded {
                    data: None,
                    count: 0,
                    samples: [0.; 4],
                };
            }
            let (data, rest) = file.split_at(length.into());
            file = rest;
            Recorded {
                data: Some(data),
                count: u16::from_le_bytes(take(&mut file)).into(),
                samples: [(); 4].map(|_| f32::from_le_bytes(take(&mut file))),
            }
        });
        streams.push((settings, packets.collect()));
    }
    streams
}

fn decoder(settings: &[u8]) -> OpusDecoder {
    OpusDecoder::new(Settings::read(settings).unwrap())
}

#[test]
fn whole_streams_sound_like_libopus() {
    let streams = streams();
    assert_eq!(streams.len(), 11);
    for (settings, packets) in streams {
        let mut opus = decoder(settings);
        let mut out = Vec::new();
        for (i, packet) in packets.iter().chain(&packets).enumerate() {
            let i = i % packets.len();
            if i == 0 {
                opus.reset();
            }
            let Some(data) = packet.data else {
                opus.reset();
                continue;
            };
            let format = opus.decode(data, &mut out).unwrap();
            assert_eq!(format, AudioFormat::new(48000, settings[9].into()));
            assert_eq!(out.len(), packet.count * usize::from(format.channels));
            for (k, expected) in packet.samples.iter().enumerate() {
                let at = (k * out.len() / 4 + 37 * i) % out.len();
                let difference = (out[at] - expected).abs();
                assert!(difference <= ROUNDING, "packet {i}, sample {at}");
            }
        }
    }
}

#[test]
fn survives_damaged_streams() {
    let mut state = 1u32;
    let mut random = |n: usize| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (state >> 16) as usize % n
    };
    for (settings, packets) in streams() {
        let mut opus = decoder(settings);
        let mut out = Vec::new();
        for packet in packets.iter().cycle().take(500) {
            let mut data = packet.data.unwrap_or_default().to_vec();
            for _ in 0..random(4).min(data.len()) {
                let part = if random(2) == 0 { 4 } else { data.len() };
                let at = random(part.min(data.len()));
                data[at] = random(256) as u8;
            }
            if random(4) == 0 {
                data.truncate(random(data.len() + 1));
            }
            if opus.decode(&data, &mut out).is_ok() {
                let samples = out.len() / opus.settings.map.len();
                assert!(samples > 0 && samples <= LONGEST);
                assert!(out.iter().all(|x| x.is_finite()));
            }
        }
    }
}

/// RFC 6716 §3.1 and §3.2.
#[test]
fn packets() {
    let read = |data: &'static [u8]| {
        let (packet, rest) = Packet::read(data, false)?;
        assert!(rest.is_empty());
        Some((packet.kind.size, packet.frames().collect::<Vec<_>>()))
    };
    // One frame, two of the same size, two of different sizes.
    assert_eq!(read(&[0x80, 7, 8]), Some((120, vec![&[7, 8][..]])));
    assert_eq!(read(&[0x81, 7, 8]), Some((120, vec![&[7][..], &[8]])));
    assert_eq!(read(&[0x81, 7, 8, 9]), None);
    assert_eq!(
        read(&[0x82, 1, 7, 8, 9]),
        Some((120, vec![&[7][..], &[8, 9]]))
    );
    assert_eq!(read(&[0x82, 4, 7, 8, 9]), None);
    assert_eq!(read(&[0x82]), None);
    // Any number of frames: three equal ones, the same with two bytes of padding, and three different ones.
    let three = vec![&[7][..], &[8], &[9]];
    assert_eq!(read(&[0x83, 3, 7, 8, 9]), Some((120, three.clone())));
    assert_eq!(read(&[0x83, 0x43, 2, 7, 8, 9, 0, 0]), Some((120, three)));
    assert_eq!(read(&[0x83, 0x43, 6, 7, 8, 9, 0, 0]), None);
    assert_eq!(read(&[0x83, 0x43, 255, 7, 8, 9, 0, 0]), None);
    let different = vec![&[7][..], &[], &[8, 9]];
    assert_eq!(read(&[0x83, 0x83, 1, 0, 7, 8, 9]), Some((120, different)));
    assert_eq!(read(&[0x83, 0]), None);
    assert_eq!(read(&[]), None);
    // 120 ms are allowed, but not more.
    assert!(read(&[0x1b, 2]).is_some());
    assert_eq!(read(&[0x1b, 3]), None);
    // A frame has at most 1275 bytes.
    static LONG: [u8; 1277] = [0x80; 1277];
    assert!(read(&LONG[..1276]).is_some());
    assert_eq!(read(&LONG), None);
    // With several streams all but the last packet say where they end.
    let (first, rest) = Packet::read(&[0x81, 1, 7, 8, 0x80, 9], true).unwrap();
    assert_eq!(first.frames().collect::<Vec<_>>(), [[7], [8]]);
    assert_eq!(rest, [0x80, 9]);
    assert!(Packet::read(&[0x81, 2, 7, 8, 9], true).is_none());
}

#[test]
fn first_bytes() {
    for (byte, mode, bands, size, channels) in [
        (0x00, Mode::Silk(8000), 13, 480, 1),
        (0x2c, Mode::Silk(12000), 17, 960, 2),
        (0x50, Mode::Silk(16000), 17, 1920, 1),
        (0x58, Mode::Silk(16000), 17, 2880, 1),
        (0x60, Mode::Hybrid, 19, 480, 1),
        (0x7c, Mode::Hybrid, 21, 960, 2),
        (0x80, Mode::Celt, 13, 120, 1),
        (0xa8, Mode::Celt, 17, 240, 1),
        (0xd0, Mode::Celt, 19, 480, 1),
        (0xfc, Mode::Celt, 21, 960, 2),
    ] {
        let kind = Packet::read(&[byte, 0], false).unwrap().0.kind;
        let found = (kind.mode, kind.bands, kind.size, kind.channels);
        assert_eq!(found, (mode, bands, size, channels), "{byte:#x}");
    }
}

/// All streams have to be equally long. Both packets hold frames without data, which are silent at the start.
#[test]
fn streams_of_different_length() {
    let mut opus = decoder(b"OpusHead\x01\x03\0\0\0\0\0\0\0\0\x01");
    let mut out = Vec::new();
    assert!(opus.decode(&[0xfc, 0, 0xf8], &mut out).is_ok());
    assert_eq!(out, [0.; 3 * 960]);
    assert_eq!(opus.decode(&[0xfc, 0, 0xf0], &mut out), Err(Error::Damaged));
    assert_eq!(opus.decode(&[0xfc, 0], &mut out), Err(Error::Damaged));
}

#[test]
fn without_settings() {
    let supports = |channels| {
        let mut track = crate::tests::track(CodecId::Opus);
        track.codec.audio.as_mut().unwrap().channels = channels;
        Opus.supports(&track) && Opus.decoder(&track).is_ok()
    };
    assert_eq!([0, 1, 2, 3].map(supports), [false, true, true, false]);
}

#[test]
fn settings_in_files() {
    let head = |channels: u8, family: u8, table: &[u8]| {
        let mut data = b"OpusHead\x01\0\x38\x01\x80\xbb\0\0\x00\xff\0".to_vec();
        (data[9], data[18]) = (channels, family);
        data.extend_from_slice(table);
        Settings::read(&data)
    };
    let stereo = head(2, 0, &[]).unwrap();
    assert_eq!((stereo.streams, stereo.pairs), (1, 1));
    assert_eq!(stereo.map, [0, 1]);
    // -256 stands for -1 dB.
    assert!((stereo.gain - 0.891_250_9).abs() < 1e-6);
    // MP4 files have the same without the first eight bytes, version 0 and the other byte order.
    let mp4 = Settings::read(b"\0\x02\x01\x38\0\0\xbb\x80\xff\x00\0");
    assert_eq!(mp4.as_ref(), Some(&stereo));

    let six = head(6, 1, &[]).unwrap();
    assert_eq!((six.streams, six.pairs), (4, 2));
    assert_eq!(six.map, [0, 1, 4, 5, 2, 3]);
    assert_eq!(head(6, 1, &[4, 2, 0, 4, 1, 2, 3, 5]), Some(six));
    assert_eq!(head(3, 1, &[1, 1, 1, 255, 0]).unwrap().map, [1, 0, 255]);

    assert_eq!(head(0, 0, &[]), None);
    assert_eq!(head(3, 0, &[]), None);
    assert_eq!(head(9, 1, &[]), None);
    assert_eq!(head(4, 2, &[4, 0, 0, 1, 2, 3]), None);
    assert_eq!(head(2, 255, &[2, 0, 0, 1]), None);
    assert_eq!(head(2, 1, &[2, 0, 0]), None, "short table");
    assert_eq!(head(2, 1, &[0, 0, 255, 255]), None, "no streams");
    assert_eq!(head(2, 1, &[1, 2, 0, 1]), None, "more pairs than streams");
    assert_eq!(head(2, 1, &[1, 1, 0, 2]), None, "no such channel");
    assert_eq!(head(2, 1, &[200, 100, 0, 1]), None, "too many channels");
    assert_eq!(Settings::read(b"OpusHead\x10\x02\0\0\0\0\0\0\0\0\0"), None);
    assert_eq!(Settings::read(b"OpusHead\x01\x02\0\0"), None);
}
