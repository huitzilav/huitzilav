// SPDX-License-Identifier: MPL-2.0
//! VC-1 advanced profile, as far as a reader needs it (SMPTE ST 421): the sequence header, and whether a picture is
//! an I or a B picture (TS-D48, MKV-D55).
use crate::bits::BitReader;
use huitzil_core::{ColorInfo, FieldOrder, Rational, VideoParams};

/// Start code suffixes, annex E.5. A picture's units come in this order.
const SEQUENCE: u8 = 0x0f;
const ENTRY_POINT: u8 = 0x0e;
const FRAME: u8 = 0x0d;

/// What the sequence header says about the fields of each picture header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Sequence {
    interlaced: bool,
    counter: bool,
    pulldown: bool,
    segmented: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Its first field at least needs no other picture.
    I,
    /// Shown after the B pictures that follow it. Skipped pictures count too.
    P,
    /// Shown at once, no other picture needs it (BI included).
    B,
}

/// Where the start code with this suffix begins, at the latest that of the first frame.
fn find(data: &[u8], suffix: u8) -> Option<usize> {
    let mut at = 2;
    loop {
        let one = at + super::find_one(data.get(at..)?)?;
        let &found = data.get(one + 1)?;
        if data[one - 2..one] == [0, 0] {
            if found == suffix {
                return Some(one - 2);
            }
            if found == FRAME {
                return None;
            }
        }
        at = one + 1;
    }
}

/// The headers in front of the first frame: what a decoder needs before it.
#[cfg(feature = "mpegts")]
pub(crate) fn setup(data: &[u8]) -> Option<&[u8]> {
    data.get(find(data, SEQUENCE)?..find(data, FRAME)?)
}

/// Table 3. The field order comes from the first picture, if it is there.
pub(crate) fn sequence(data: &[u8]) -> Option<(Sequence, VideoParams)> {
    let mut raw = [0u8; 40];
    let len = super::unescape_into(data.get(find(data, SEQUENCE)? + 4..)?, &mut raw);
    let mut b = BitReader::new(&raw[..len]);
    if b.read_bits(2)? != 3 {
        return None;
    }
    b.skip(3 + 2 + 3 + 5 + 1)?; // level, colour format, post-processing
    let width = b.read_bits(12)? as u16 * 2 + 2;
    let height = b.read_bits(12)? as u16 * 2 + 2;
    let pulldown = b.flag()?;
    let interlaced = b.flag()?;
    let counter = b.flag()?;
    b.skip(2)?; // interpolation, reserved
    let segmented = b.flag()?;
    let sequence = Sequence {
        interlaced,
        counter,
        pulldown,
        segmented,
    };
    let mut video = VideoParams {
        width,
        height,
        color: None,
        mastering_display: None,
        content_light: None,
        dolby_vision_config: None,
        frame_rate: None,
        field_order: Some(if interlaced {
            top_first(data, sequence).map_or(FieldOrder::Interlaced, |top| {
                if top {
                    FieldOrder::TopFirst
                } else {
                    FieldOrder::BottomFirst
                }
            })
        } else {
            FieldOrder::Progressive
        }),
        sample_aspect_ratio: None,
        rotation_degrees: None,
        fourcc: None,
    };
    if b.flag()? {
        let _ = display(&mut b, &mut video);
    }
    Some((sequence, video))
}

/// The display extension, 6.1.14.
fn display(b: &mut BitReader<'_>, video: &mut VideoParams) -> Option<()> {
    b.skip(28)?; // display size
    if b.flag()? {
        video.sample_aspect_ratio = match b.read_bits(4)? {
            15 => crate::reduced_rate(b.read_bits(8)? + 1, u64::from(b.read_bits(8)?) + 1),
            // Table 7 has the first 13 ratios of H.264's table.
            id @ 1..=13 => {
                let (n, d) = super::SAR[id as usize - 1];
                Some(Rational::new(n, d))
            }
            _ => None,
        };
    }
    if b.flag()? {
        video.frame_rate = if b.flag()? {
            crate::reduced_rate(b.read_bits(16)? + 1, 32)
        } else {
            let rate = [24, 25, 30, 50, 60, 48, 72].get((b.read_bits(8)? as usize).wrapping_sub(1));
            let per = [1000, 1001].get((b.read_bits(4)? as usize).wrapping_sub(1));
            rate.zip(per)
                .and_then(|(&n, &d)| crate::reduced_rate(n * 1000, d))
        };
    }
    if b.flag()? {
        video.color = Some(ColorInfo {
            primaries: b.read_bits(8)? as u16,
            transfer: b.read_bits(8)? as u16,
            matrix: b.read_bits(8)? as u16,
            full_range: None,
        });
    }
    Some(())
}

/// The first fields of the picture header, tables 18 and 85.
struct Picture<'a> {
    kind: Kind,
    rest: BitReader<'a>,
}

fn picture(head: &[u8], sequence: Sequence) -> Option<Picture<'_>> {
    let mut b = BitReader::new(head);
    // FCM: 0 is progressive, 10 an interlaced frame, 11 two fields.
    let fields = sequence.interlaced && b.flag()? && b.flag()?;
    let kind = if fields {
        match b.read_bits(3)? {
            0 | 1 => Kind::I,
            2 | 3 => Kind::P,
            _ => Kind::B,
        }
    } else {
        // Table 35: 0 P, 10 B, 110 I, 1110 BI, 1111 skipped.
        let mut ones = 0;
        while ones < 4 && b.flag()? {
            ones += 1;
        }
        match ones {
            1 | 3 => Kind::B,
            2 => Kind::I,
            _ => Kind::P,
        }
    };
    Some(Picture { kind, rest: b })
}

fn head(data: &[u8]) -> Option<([u8; 4], usize)> {
    let mut head = [0u8; 4];
    let len = super::unescape_into(data.get(find(data, FRAME)? + 4..)?, &mut head);
    Some((head, len))
}

/// `None` for packets without start codes, as they come from Windows Media files.
pub(crate) fn kind(data: &[u8], sequence: Sequence) -> Option<Kind> {
    if !data.starts_with(&[0, 0]) {
        return None;
    }
    let (head, len) = head(data)?;
    Some(picture(&head[..len], sequence)?.kind)
}

/// Whether playback can begin here: an I picture, or one behind an entry point (annex G.3).
#[cfg(feature = "mpegts")]
pub(crate) fn is_keyframe(data: &[u8], sequence: Sequence) -> bool {
    kind(data, sequence) == Some(Kind::I) || find(data, ENTRY_POINT).is_some()
}

/// 7.1.1.17. Without the flag the top field comes first.
fn top_first(data: &[u8], sequence: Sequence) -> Option<bool> {
    let (head, len) = head(data)?;
    let mut b = picture(&head[..len], sequence)?.rest;
    if !sequence.pulldown || sequence.segmented {
        return Some(true);
    }
    if sequence.counter {
        b.skip(8)?;
    }
    b.flag()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Headers and the start of the pictures of two public Blu-ray clips.
    const INTERLACED: &str = "0000010fdbbe3bf21bca3bf886f180850a2cb56f27040000010e5adff840";
    const FILM: &str = "0000010fdb7e3bf21b8a3bf886f180490a2c0d9727040000010e5adff840";

    fn bytes(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .chunks(2)
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn sequence_headers() {
        let first = bytes(&format!("{INTERLACED}0000010db4094000"));
        let (sequence, video) = sequence(&first).unwrap();
        assert!(sequence.interlaced);
        assert_eq!((video.width, video.height), (1920, 1080));
        assert_eq!(video.frame_rate, Some(Rational::new(25, 1)));
        assert_eq!(video.sample_aspect_ratio, Some(Rational::new(1, 1)));
        assert_eq!(video.field_order, Some(FieldOrder::TopFirst));
        let (sequence, video) = super::sequence(&bytes(FILM)).unwrap();
        assert!(!sequence.interlaced);
        assert_eq!((video.width, video.height), (1920, 1080));
        assert_eq!(video.frame_rate, Some(Rational::new(24000, 1001)));
        assert_eq!(video.field_order, Some(FieldOrder::Progressive));
        assert!(super::sequence(&bytes("0000010f4b7e3bf21b8a3bf886")).is_none());
        for cut in 0..first.len() {
            let _ = super::sequence(&first[..cut]);
        }
    }

    #[test]
    fn picture_kinds() {
        let film = sequence(&bytes(FILM)).unwrap().0;
        let interlaced = sequence(&bytes(INTERLACED)).unwrap().0;
        for (head, sequence, wanted) in [
            ("c0420080", film, Kind::I),
            ("12014000", film, Kind::P),
            ("80280900", film, Kind::B),
            ("e0000000", film, Kind::B),
            ("f0000000", film, Kind::P),
            ("aa188400", interlaced, Kind::B),
            ("b4094000", interlaced, Kind::I),
            ("be800000", interlaced, Kind::P),
            ("60000000", interlaced, Kind::I),
            ("c0000000", interlaced, Kind::I),
            ("c8000000", interlaced, Kind::I),
            ("d0000000", interlaced, Kind::P),
            ("e0000000", interlaced, Kind::B),
        ] {
            let data = bytes(&format!("0000010d{head}"));
            assert_eq!(kind(&data, sequence), Some(wanted), "{head}");
        }
        assert_eq!(kind(&bytes("c022000003000003"), film), None);
        assert_eq!(kind(&bytes("0000010d"), film), None);
    }
}
