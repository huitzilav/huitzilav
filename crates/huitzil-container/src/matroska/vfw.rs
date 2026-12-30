// SPDX-License-Identifier: MPL-2.0
//! MKV-D55. A track with a Windows header (`V_MS/VFW/FOURCC`) comes from a format without display times: its blocks
//! say when a picture is decoded.
use crate::video_stream::vc1;
use huitzil_core::CodecId;

/// How to tell which pictures are shown at the time they are decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeTimes {
    /// All of them, the codec has no B pictures.
    Shown,
    /// The B pictures.
    Mpeg4,
    /// The B pictures, if the setup data has a sequence header.
    Vc1(Option<vc1::Sequence>),
    Unknown,
}

impl DecodeTimes {
    pub(crate) fn new(codec: CodecId, extradata: &[u8]) -> Self {
        match codec {
            CodecId::MsMpeg4V3 => Self::Shown,
            CodecId::Mpeg4Visual => Self::Mpeg4,
            CodecId::Vc1 => Self::Vc1(vc1::sequence(extradata).map(|(sequence, _)| sequence)),
            _ => Self::Unknown,
        }
    }

    pub(crate) fn shown_when_decoded(self, picture: &[u8]) -> bool {
        match self {
            Self::Shown => true,
            Self::Mpeg4 => is_mpeg4_b_vop(picture),
            Self::Vc1(Some(sequence)) => vc1::kind(picture, sequence) == Some(vc1::Kind::B),
            Self::Vc1(None) | Self::Unknown => false,
        }
    }
}

/// The start code of a picture is `00 00 01 B6`. The two bits behind it: 0 I, 1 P, 2 B, 3 S.
fn is_mpeg4_b_vop(picture: &[u8]) -> bool {
    picture
        .windows(5)
        .find(|w| w[..4] == [0, 0, 1, 0xb6])
        .is_some_and(|w| w[4] >> 6 == 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b_pictures_are_shown_when_decoded() {
        let xvid = DecodeTimes::new(CodecId::Mpeg4Visual, &[]);
        assert!(xvid.shown_when_decoded(&[0, 0, 1, 0xb6, 0x90, 1]));
        assert!(!xvid.shown_when_decoded(&[0, 0, 1, 0xb6, 0x50, 1]));
        // Packed: a P picture and the B picture in front of it in one packet. The first one counts.
        assert!(!xvid.shown_when_decoded(&[0, 0, 1, 0xb6, 0x50, 1, 0, 0, 1, 0xb6, 0x90]));
        assert!(!xvid.shown_when_decoded(&[0, 0, 1]));
        assert!(DecodeTimes::new(CodecId::MsMpeg4V3, &[]).shown_when_decoded(&[]));
        assert!(!DecodeTimes::new(CodecId::Vc1, &[]).shown_when_decoded(&[0, 0, 1, 0x0d, 0x80]));
        assert!(!DecodeTimes::new(CodecId::H264, &[]).shown_when_decoded(&[]));
    }
}
