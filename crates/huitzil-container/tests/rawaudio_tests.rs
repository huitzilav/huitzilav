// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
#![cfg(feature = "rawaudio")]
use huitzil_container::rawaudio::{RawAudioDemuxer, SeekOutcome, sniff};
use huitzil_core::{ByteSource, CodecId, HeapAllocator, IoError, Limits};

struct Memory(Vec<u8>);
impl ByteSource for Memory {
    fn read_at(&mut self, pos: u64, out: &mut [u8]) -> Result<usize, IoError> {
        let data = self.0.get(pos as usize..).unwrap_or_default();
        let n = data.len().min(out.len());
        out[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        true
    }
}
fn raw(data: Vec<u8>) -> RawAudioDemuxer<Memory, HeapAllocator> {
    RawAudioDemuxer::open(Memory(data), HeapAllocator, Limits::default()).unwrap()
}

#[test]
fn ac3_resync() {
    let mut frame = [0; 128];
    frame[..2].copy_from_slice(&[11, 119]);
    let mut data = frame.repeat(2);
    data.extend([0; 19]);
    data.extend(frame);
    data.push(1);
    data.extend(frame.repeat(2));
    let mut d = raw(data);
    for i in 0..4 {
        let p = d.read_packet().unwrap().unwrap();
        assert_eq!(p.pts, Some(i * 1536));
        assert!(p.keyframe)
    }
    assert!(d.read_packet().unwrap().is_none());
    assert_eq!(d.take_diagnostics()[0].rule, "RAW-D03");
}
#[test]
fn tags() {
    let mut frame = [0; 384];
    frame[..4].copy_from_slice(&[255, 251, 148, 0]);
    let mut data = b"ID3\x04\0\0\0\0\x01\0".to_vec();
    data.extend([0; 128]);
    data.extend(frame.repeat(5));
    data.extend(b"TAG");
    data.extend([0; 125]);
    assert!(sniff(&data));
    let mut d = raw(data);
    assert_eq!(d.tracks()[0].codec.codec, CodecId::Mp3);
    for i in 0..5 {
        assert_eq!(d.read_packet().unwrap().unwrap().pos, 138 + 384 * i)
    }
    assert!(d.read_packet().unwrap().is_none());
    assert!(d.take_diagnostics().is_empty());
    assert_eq!(
        d.seek(49000).unwrap(),
        SeekOutcome::Done { landed_us: 48000 }
    );
}

#[test]
fn uhd() {
    // 12-byte FTOC, full mix, 512 clocks at 48 kHz, one metadata byte,
    // chunk ID 1 and four audio bytes. Padding and CRC are opaque to framing.
    let bits = "001011 1 00 000 10 0 00 0000001 001 0000000100";
    let mut frame = vec![0x40, 0x41, 0x1b, 0xf2];
    frame.resize(17, 0);
    for (i, b) in bits.bytes().filter(|b| *b != b' ').enumerate() {
        frame[4 + i / 8] |= (b - b'0') << (7 - i % 8)
    }
    // Non-sync full mix inherits the audio ID and contains no metadata.
    let minor = [0x71, 0xc4, 0x42, 0xe8, 0x14, 4, 0, 0, 0, 0];
    let data = [frame.as_slice(), &minor].concat().repeat(160);
    assert!(sniff(&data));
    let mut d = raw(data);
    assert_eq!(
        d.tracks()[0].codec.audio.unwrap().profile,
        Some(huitzil_core::AudioProfile::DtsUhd)
    );
    assert_eq!(d.scan_duration().unwrap(), Some(320 * 512));
    for i in 0..320 {
        let p = d.read_packet().unwrap().unwrap();
        assert_eq!(p.keyframe, i % 2 == 0);
        assert_eq!(
            (p.duration, p.data.len()),
            (512, if p.keyframe { 17 } else { 10 })
        );
    }
}

#[cfg(all(feature = "matroska", feature = "mpegts"))]
fn compare(path: &str, codec: CodecId, samples: i64) {
    use huitzil_container::{matroska::MkvDemuxer, mpegts::TsDemuxer};
    let src = Memory(std::fs::read(path).unwrap());
    macro_rules! extract {
        ($ty:ident) => {{
            let mut d = $ty::open(src, HeapAllocator, Limits::default()).unwrap();
            let track = d
                .tracks()
                .iter()
                .find(|t| t.codec.codec == codec)
                .unwrap()
                .clone();
            let mut packets = vec![];
            while let Some(p) = d.read_packet().unwrap() {
                if p.track_id == track.id {
                    packets.push(p)
                }
            }
            (track, packets)
        }};
    }
    let (track, packets) = if path.ends_with(".ts") {
        extract!(TsDemuxer)
    } else {
        extract!(MkvDemuxer)
    };
    let data: Vec<u8> = packets
        .iter()
        .flat_map(|p| p.data.iter().copied())
        .collect();
    assert!(sniff(&data[..data.len().min(4096)]));
    let mut d = raw(data);
    let t = &d.tracks()[0];
    assert_eq!(t.codec.codec, codec);
    let rate = i64::from(t.time_base.den);
    assert_eq!(
        t.codec.audio.unwrap().profile,
        huitzil_container::audio_profile(codec, &packets[0].data)
    );
    if codec == CodecId::Aac {
        assert_eq!(t.codec.extradata.len(), 2)
    }
    let mut total = 0;
    let mut keys = vec![];
    for expected in &packets {
        let p = d.read_packet().unwrap().unwrap();
        assert_eq!(p.data.len(), expected.data.len());
        assert_eq!(p.data, expected.data);
        assert_eq!(p.pts, Some(total));
        assert_eq!(p.pts, p.dts);
        if p.keyframe {
            keys.push((total, p.pos))
        }
        total += p.duration;
    }
    assert!(d.read_packet().unwrap().is_none());
    assert_eq!(d.tracks()[0].duration, Some(total));
    assert_eq!(total, packets.len() as i64 * samples);
    let span = packets.last().unwrap().pts.unwrap() - packets[0].pts.unwrap();
    let source_us =
        span * i64::from(track.time_base.num) * 1000000 / i64::from(track.time_base.den);
    assert!(
        (source_us - (total - samples) * 1000000 / rate).abs() <= 1100,
        "{source_us} {total} {rate}"
    );
    let target = total * 500000 / rate;
    let SeekOutcome::Done { landed_us } = d.seek(target).unwrap() else {
        panic!()
    };
    let p = d.read_packet().unwrap().unwrap();
    assert!(p.keyframe);
    let &(pts, pos) = keys
        .iter()
        .rev()
        .find(|(pts, _)| pts * 1000000 / rate <= target)
        .unwrap();
    assert_eq!(
        (p.pos, p.pts, landed_us),
        (pos, Some(pts), pts * 1000000 / rate)
    );
    assert!(landed_us <= target);
    // TrueHD requires a major sync. Its closest earlier key is eight units before midpoint.
    if codec != CodecId::TrueHd {
        assert!(target - landed_us <= samples * 1000000 / rate + 1);
    }
}
#[cfg(all(feature = "matroska", feature = "mpegts"))]
macro_rules! clip {
    ($name:ident,$path:literal,$codec:ident,$n:literal) => {
        #[test]
        fn $name() {
            compare($path, CodecId::$codec, $n)
        }
    };
}
#[cfg(all(feature = "matroska", feature = "mpegts"))]
mod clips {
    use super::*;
    clip!(truehd, "../../test-media/open/truehd.mkv", TrueHd, 40);
    clip!(dts, "../../test-media/open/dts.mkv", Dts, 512);
    clip!(eac3, "../../test-media/open/hevc.mkv", Eac3, 1536);
    clip!(aac, "../../test-media/open/avc.ts", Aac, 1024);
    clip!(mp2, "tests/fixtures/ts/ts_eac3_mp2_mp3.ts", Mp2, 1152);
    clip!(mp3, "tests/fixtures/ts/ts_eac3_mp2_mp3.ts", Mp3, 1152);
}

#[test]
fn adts_blocks_and_limits() {
    let data = [0xff, 0xf1, 0x4c, 0x80, 1, 0x1f, 0xfd, 0].repeat(2);
    assert!(sniff(&data));
    let mut d = raw(data.clone());
    assert_eq!(d.tracks()[0].codec.extradata, [0x11, 0x90]);
    assert_eq!(d.read_packet().unwrap().unwrap().duration, 2048);
    for (bytes, limits) in [
        (
            data,
            Limits {
                max_packet_size: 7,
                ..Limits::default()
            },
        ),
        (
            vec![0; 64],
            Limits {
                max_resync_scan: 10,
                ..Limits::default()
            },
        ),
    ] {
        assert!(matches!(
            RawAudioDemuxer::open(Memory(bytes), HeapAllocator, limits),
            Err(huitzil_container::rawaudio::Error::LimitExceeded { .. })
        ));
    }
}

#[test]
fn extensions_without_core() {
    let mut frame = [0; 32];
    frame[..4].copy_from_slice(&[0x64, 0x58, 0x20, 0x25]);
    // Index zero, narrow lengths, 12 header bytes, 32 total, 48 kHz, 512 ticks.
    let bits = "00 0 00001011 0000000000011111 1 10 000";
    for (i, b) in bits.bytes().filter(|b| *b != b' ').enumerate() {
        frame[5 + i / 8] |= (b - b'0') << (7 - i % 8)
    }
    let mut second = frame;
    second[5] |= 64;
    let data = [frame, second].concat().repeat(300);
    assert!(sniff(&data));
    let mut d = raw(data);
    assert_eq!(d.scan_duration().unwrap(), Some(300 * 512));
    for _ in 0..300 {
        let p = d.read_packet().unwrap().unwrap();
        assert_eq!((p.data.len(), p.duration), (64, 512))
    }
    assert!(d.read_packet().unwrap().is_none());
}

#[test]
fn progressive_short_reads() {
    struct Forward(Memory, u64);
    impl ByteSource for Forward {
        fn read_at(&mut self, pos: u64, out: &mut [u8]) -> Result<usize, IoError> {
            assert_eq!(self.1, pos);
            let n = self.0.read_at(pos, &mut out[..3])?;
            self.1 += n as u64;
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            None
        }
        fn seekable(&self) -> bool {
            false
        }
    }
    let source = || {
        Forward(
            Memory([0xff, 0xf1, 0x4c, 0x80, 1, 0x1f, 0xfc, 0].repeat(3)),
            0,
        )
    };
    let mut d = RawAudioDemuxer::open(source(), HeapAllocator, Limits::default()).unwrap();
    assert_eq!(d.tracks()[0].duration, None);
    assert_eq!(
        d.seek(100).unwrap(),
        SeekOutcome::NeedsReopen { time_us: 100 }
    );
    assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(0));
    d.resume(source(), huitzil_container::Timeline::Continues)
        .unwrap();
    assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(1024));
}

// A short low-rate introduction followed by much larger access units.
fn variable() -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..3600 {
        let len = if i < 300 { 32 } else { 320 };
        let mut unit = vec![0; len];
        unit[1] = (len / 2) as u8;
        if i % 16 == 0 {
            unit[4..8].copy_from_slice(&[248, 114, 111, 186]);
            unit[12..14].copy_from_slice(&[183, 82]);
        }
        data.extend(unit);
    }
    data
}

#[test]
fn variable_seeks_match_drain() {
    let mut sequential = raw(variable());
    let mut keys = Vec::new();
    while let Some(p) = sequential.read_packet().unwrap() {
        if p.keyframe {
            keys.push((p.pts.unwrap(), p.pos));
        }
    }
    let mut d = raw(variable());
    assert_ne!(d.tracks()[0].duration, sequential.tracks()[0].duration);
    for us in [1_501_000, 2_800_000, 400_000, 2_999_999] {
        let &(ticks, pos) = keys
            .iter()
            .rev()
            .find(|(t, _)| t * 1000000 <= us * 48000)
            .unwrap();
        assert_eq!(
            d.seek(us).unwrap(),
            SeekOutcome::Done {
                landed_us: ticks * 1000000 / 48000
            }
        );
        let p = d.read_packet().unwrap().unwrap();
        assert_eq!((p.pts, p.pos, p.keyframe), (Some(ticks), pos, true));
    }
    assert_eq!(d.scan_duration().unwrap(), sequential.tracks()[0].duration);
}
#[test]
fn variable_budget() {
    let mut d = RawAudioDemuxer::open(
        Memory(variable()),
        HeapAllocator,
        Limits {
            max_raw_index_scan_bytes: 1,
            ..Limits::default()
        },
    )
    .unwrap();
    assert!(matches!(
        d.seek(1_500_000).unwrap(),
        SeekOutcome::Done { .. }
    ));
    assert!(d.read_packet().unwrap().unwrap().keyframe);
    assert_eq!(d.take_diagnostics()[0].rule, "RAW-D09");
    assert_eq!(d.scan_duration().unwrap(), None);
}
#[test]
fn variable_interrupt() {
    struct Interrupt(Memory, bool);
    impl ByteSource for Interrupt {
        fn size(&self) -> Option<u64> {
            self.0.size()
        }
        fn seekable(&self) -> bool {
            true
        }
        fn read_at(&mut self, pos: u64, out: &mut [u8]) -> Result<usize, IoError> {
            if out.len() < 100 && pos >= 100_000 && !self.1 {
                self.1 = true;
                return Err(IoError::Interrupted);
            }
            self.0.read_at(pos, out)
        }
    }
    let mut d = RawAudioDemuxer::open(
        Interrupt(Memory(variable()), false),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let us = 2_000_000;
    assert!(matches!(
        d.seek(us),
        Err(huitzil_container::rawaudio::Error::Io(IoError::Interrupted))
    ));
    assert_eq!(d.read_packet().unwrap().unwrap().pos, 0);
    assert_eq!(d.seek(us).unwrap(), raw(variable()).seek(us).unwrap());
    assert_eq!(d.read_packet().unwrap().unwrap().pts, Some(96000));
    assert!(d.take_diagnostics().is_empty());
}

#[test]
fn ac3_switches_to_index_on_size_change() {
    let mut small = [0; 128];
    small[..2].copy_from_slice(&[11, 119]);
    let mut large = [0; 256];
    large[..2].copy_from_slice(&[11, 119]);
    large[4] = 8;
    let mut data = small.repeat(256);
    data.extend(large.repeat(1200));
    let mut fresh = raw(data.clone());
    fresh.seek(40_000_000).unwrap();
    assert_eq!(
        fresh.read_packet().unwrap().unwrap().pos,
        256 * 128 + 994 * 256
    );
    let mut d = raw(data);
    // A packet after the probe establishes the rate change.
    for _ in 0..257 {
        d.read_packet().unwrap().unwrap();
    }
    d.seek(40_000_000).unwrap();
    let p = d.read_packet().unwrap().unwrap();
    assert_eq!((p.pts, p.pos), (Some(1250 * 1536), 256 * 128 + 994 * 256));
    assert_eq!(d.scan_duration().unwrap(), Some(1456 * 1536));
}
