// SPDX-License-Identifier: MPL-2.0
//! TS-D49: Blu-ray sends the core and the HD part of a DTS frame in two PES packets. They are one frame.
#![forbid(unsafe_code)]
#![cfg(feature = "mpegts")]
use huitzil_container::mpegts::TsDemuxer;
use huitzil_core::{AudioProfile, ByteSource, CodecId, HeapAllocator, IoError, Limits, Track};

struct Film(Vec<u8>);
impl ByteSource for Film {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let rest = self.0.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        true
    }
}

const PID: u16 = 0x1100;

/// 188-byte packets for one section or PES, the last one filled up in the adaptation field.
fn packets(out: &mut Vec<u8>, pid: u16, counter: &mut u8, mut data: &[u8], section: bool) {
    let mut first = true;
    while !data.is_empty() {
        let n = data.len().min(184);
        out.extend([0x47, u8::from(first) << 6 | (pid >> 8) as u8, pid as u8]);
        let fill = 184 - n;
        if fill == 0 || section {
            out.push(0x10 | *counter);
            out.extend(&data[..n]);
            out.resize(out.len() + fill, 0xff);
        } else {
            out.extend([0x30 | *counter, fill as u8 - 1]);
            if fill > 1 {
                out.push(0);
                out.resize(out.len() + fill - 2, 0xff);
            }
            out.extend(&data[..n]);
        }
        *counter = (*counter + 1) & 15;
        first = false;
        data = &data[n..];
    }
}

fn section(mut body: Vec<u8>) -> Vec<u8> {
    let length = body.len() - 3 + 4;
    body[1] = 0xb0 | (length >> 8) as u8;
    body[2] = length as u8;
    let mut crc = u32::MAX;
    for &b in &body {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = crc << 1 ^ if crc >> 31 == 1 { 0x04c1_1db7 } else { 0 };
        }
    }
    body.extend(crc.to_be_bytes());
    body.insert(0, 0);
    body
}

fn pes(pts: u64, extension: u8, payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0, 0, 1, 0xfd];
    data.extend((payload.len() as u16 + 11).to_be_bytes());
    // A time and the PES extension with stream_id_extension, as on a disc.
    data.extend([0x84, 0x81, 8]);
    data.extend([
        0x21 | (pts >> 29) as u8 & 0x0e,
        (pts >> 22) as u8,
        (pts >> 14) as u8 | 1,
        (pts >> 7) as u8,
        (pts << 1) as u8 | 1,
        0x01,
        0x81,
        extension,
    ]);
    data.extend(payload);
    data
}

/// 512 samples at 48 kHz in 96 bytes.
fn core(mark: u8) -> Vec<u8> {
    let mut frame = vec![0x7f, 0xfe, 0x80, 1, 0xfc, 0x3c, 0x05, 0xf2, 0x77, 0, 0, 0];
    frame.resize(96, mark);
    frame
}

/// A substream of `len` bytes. Only its length is read here.
fn extension(len: usize, mark: u8) -> Vec<u8> {
    let mut data = vec![0x64, 0x58, 0x20, 0x25, 0];
    data.extend(extension_length(len));
    data.resize(len, mark);
    data
}

/// Index 0, short header of 16 bytes, then 16 bits of length.
fn extension_length(len: usize) -> [u8; 4] {
    let bits = (len as u64 - 1) << 5;
    [
        (15 >> 3) & 0x1f,
        (15 & 7) << 5 | (bits >> 16) as u8,
        (bits >> 8) as u8,
        bits as u8,
    ]
}

fn film(units: &[(u64, u8, Vec<u8>)]) -> Vec<u8> {
    let (mut out, mut counter) = (Vec::new(), 0);
    let pat = section(vec![0, 0, 0, 0, 1, 0xc1, 0, 0, 0, 1, 0xe1, 0]);
    packets(&mut out, 0, &mut 0, &pat, true);
    let mut pmt = vec![2, 0, 0, 0, 1, 0xc1, 0, 0, 0xff, 0xff, 0xf0, 6];
    pmt.extend(b"\x05\x04HDMV");
    pmt.extend([0x86, 0xe0 | (PID >> 8) as u8, PID as u8, 0xf0, 0]);
    packets(&mut out, 0x100, &mut 0, &section(pmt), true);
    for (pts, extension, payload) in units {
        packets(
            &mut out,
            PID,
            &mut counter,
            &pes(*pts, *extension, payload),
            false,
        );
    }
    out
}

/// Time and bytes.
type Frame = (Option<i64>, Vec<u8>);

fn read(film: Vec<u8>) -> (Vec<Track>, Vec<Frame>) {
    let mut d = TsDemuxer::open(Film(film), HeapAllocator, Limits::default()).unwrap();
    let tracks = d.tracks().to_vec();
    let mut frames = Vec::new();
    while let Some(p) = d.read_packet().unwrap() {
        frames.push((p.pts, p.data.to_vec()));
    }
    (tracks, frames)
}

#[test]
fn the_hd_part_belongs_to_its_core() {
    let mut units = Vec::new();
    let mut expected = Vec::new();
    for i in 0..12u8 {
        let pts = 90_000 + u64::from(i) * 960;
        let hd = extension(300 + usize::from(i), 0x80 | i);
        expected.push((Some(pts as i64), [core(i), hd.clone()].concat()));
        units.push((pts, 0x71, core(i)));
        // One in two PES packets.
        let cut = if i == 5 { 7 } else { hd.len() };
        units.push((pts, 0x72, hd[..cut].to_vec()));
        if cut < hd.len() {
            units.push((pts, 0x72, hd[cut..].to_vec()));
        }
    }
    let (tracks, frames) = read(film(&units));
    assert_eq!(tracks[0].codec.codec, CodecId::Dts);
    assert_eq!(frames, expected);
}

#[test]
fn a_lost_hd_part_costs_nothing_else() {
    let units = vec![
        (90_000, 0x71, core(0)),
        (90_000, 0x72, extension(300, 1)),
        // The core came alone, then an extension without its end.
        (90_960, 0x71, core(2)),
        (91_920, 0x71, core(3)),
        (91_920, 0x72, extension(300, 4)[..200].to_vec()),
        (92_880, 0x71, core(5)),
        (92_880, 0x72, extension(300, 6)),
    ];
    let (_, frames) = read(film(&units));
    let sizes: Vec<_> = frames.iter().map(|f| f.1.len()).collect();
    assert_eq!(sizes, [396, 96, 96, 396]);
    assert_eq!(frames[3].1, [core(5), extension(300, 6)].concat());
}

/// The profile of a core whose HD part may still come isn't known yet, the stream type is.
#[test]
fn the_profile_is_that_of_the_whole_frame() {
    let units: Vec<_> = (0..12u8)
        .map(|i| (90_000 + u64::from(i) * 960, 0x71, core(i)))
        .collect();
    let (tracks, frames) = read(film(&units));
    assert_eq!(frames.len(), 12);
    let profile = tracks[0].codec.audio.unwrap().profile;
    assert_eq!(profile, Some(AudioProfile::DtsCore));
}

/// The declared length can be shorter than its own header or than what came before. Such an extension
/// is left out, and the cores play without it.
#[test]
fn a_wrong_length_costs_only_the_extension() {
    let units = vec![
        (90_000, 0x71, core(0)),
        (90_000, 0x72, vec![0x64, 0x58, 0x20, 0x25, 0]),
        (90_000, 0x72, vec![0; 20]),
        (90_960, 0x71, core(1)),
        (90_960, 0x72, extension(300, 2)),
    ];
    let (_, frames) = read(film(&units));
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].1, core(0));
    assert_eq!(frames[1].1, [core(1), extension(300, 2)].concat());
}

/// Whatever length is declared and wherever the PES packets end.
#[test]
fn extensions_cut_at_every_byte() {
    for declared in [1, 4, 9, 10, 11, 30, 40, 41, 100] {
        let mut hd = extension(declared.max(9), 7);
        hd[5..9].copy_from_slice(&extension_length(declared));
        hd.resize(40, 7);
        for first in 1..40 {
            for second in [first, first + 1, first + 9, 39] {
                let second = second.clamp(first, 40);
                let mut units = vec![(90_000, 0x71, core(0))];
                for part in [&hd[..first], &hd[first..second], &hd[second..]] {
                    if !part.is_empty() {
                        units.push((90_000, 0x72, part.to_vec()));
                    }
                }
                units.push((90_960, 0x71, core(1)));
                units.push((91_920, 0x71, core(2)));
                let (_, frames) = read(film(&units));
                let at = format!("{declared} bytes in {first}, {second}");
                assert_eq!(frames.len(), 3, "{at}");
                let joined = first >= 4 && (10..=40).contains(&declared);
                let kept = if joined { declared } else { 0 };
                assert_eq!(frames[0].1, [&core(0), &hd[..kept]].concat(), "{at}");
            }
        }
    }
}
