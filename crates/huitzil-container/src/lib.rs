// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! Container format demuxers.

pub mod aac;
pub mod audio_profile;
pub use audio_profile::{audio_profile, dts_profile, eac3_profile, truehd_profile};
#[cfg(any(feature = "matroska", feature = "isobmff", feature = "mpegts"))]
pub use video_stream::dynamic_hdr::{
    DolbyVisionAudit, audit_dolby_vision, extract_dynamic_hdr, is_valid_hdr_vivid_t35,
    is_valid_hdr10_plus_t35, packet_has_hevc_rpu,
};
#[cfg(any(feature = "matroska", feature = "isobmff", feature = "mpegts"))]
pub use video_stream::nal::sanitize_length_prefixed;
#[cfg(any(feature = "matroska", feature = "isobmff", feature = "mpegts"))]
pub use video_stream::pts_repair::{
    PocConfig, PtsRepairer, PtsSample, SamplePoc, repair_coding_order_pts,
};

/// Counts of automatic bitstream/timestamp repairs performed while reading a container.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepairStats {
    /// Video packets whose length-prefixed NAL chain was trimmed or sanitized.
    pub packets_sanitized: u64,
    /// Video packets whose presentation timestamp was rebuilt from slice-header POC.
    pub pts_repaired: u64,
}
/// Result of a demuxer `seek` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekOutcome {
    Done { landed_us: i64 },
    NeedsReopen { time_us: i64 },
}

/// How a resumed stream's timestamps relate to the original timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeline {
    /// The new stream's timestamps are already on the original timeline.
    Continues,
    /// The new stream's time zero is this point (µs) on the original timeline.
    StartsAt(i64),
}

#[cfg(feature = "isobmff")]
pub mod isobmff;

#[cfg(feature = "mpegts")]
pub mod mpegts;

#[cfg(feature = "matroska")]
pub mod matroska;

#[cfg(any(
    feature = "matroska",
    feature = "isobmff",
    feature = "mpegts",
    feature = "avi"
))]
fn sat_i64(value: i128) -> i64 {
    value.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

#[cfg(any(feature = "matroska", feature = "isobmff"))]
/// Score candidates by maximum error in ticks, supplied scaled by the
/// numerator. Callers reject out-of-range errors before comparison.
fn best_rate(deviation: impl Fn(u128, u128) -> Option<u128>) -> Option<huitzil_core::Rational> {
    const RATES: &[(u32, u32)] = &[
        (23, 1),
        (24, 1),
        (25, 1),
        (30, 1),
        (48, 1),
        (50, 1),
        (60, 1),
        (100, 1),
        (120, 1),
        (24000, 1001),
        (30000, 1001),
        (48000, 1001),
        (60000, 1001),
        (120000, 1001),
    ];
    RATES
        .iter()
        .filter_map(|&(num, den)| Some((deviation(num.into(), den.into())?, num, den)))
        .min_by(|&(a, an, ad), &(b, bn, bd)| {
            // Errors are bounded by a u32 clock unit times a u32 numerator,
            // so cross-multiplying by another u32 fits in u128.
            (a * u128::from(bn))
                .cmp(&(b * u128::from(an)))
                .then_with(|| (ad, an).cmp(&(bd, bn)))
        })
        .map(|(_, num, den)| huitzil_core::Rational::new(num, den))
}

#[cfg(any(
    feature = "matroska",
    feature = "mpegts",
    feature = "isobmff",
    feature = "avi"
))]
fn reduced_rate(num: u32, den: u64) -> Option<huitzil_core::Rational> {
    if num == 0 || den == 0 {
        return None;
    }
    let g = gcd_u64(num.into(), den);
    Some(huitzil_core::Rational::new(
        num / g as u32,
        (den / g).try_into().ok()?,
    ))
}

#[cfg(any(
    feature = "matroska",
    feature = "mpegts",
    feature = "isobmff",
    feature = "avi"
))]
pub(crate) fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[cfg(any(feature = "mpegts", feature = "rawaudio"))]
mod audio_frames;
#[cfg(any(feature = "rawaudio", feature = "flac"))]
mod audio_io;
#[cfg(any(
    feature = "mpegts",
    feature = "rawaudio",
    feature = "matroska",
    feature = "isobmff"
))]
mod bits;
#[cfg(feature = "flac")]
pub mod flac;
#[cfg(feature = "ogg")]
pub mod ogg;
#[cfg(feature = "rawaudio")]
pub mod rawaudio;
#[cfg(feature = "wav")]
pub mod wav;
#[cfg(any(feature = "matroska", feature = "ogg"))]
mod xiph;

#[cfg(feature = "avi")]
pub mod avi;
#[cfg(any(feature = "wav", feature = "avi"))]
mod wave_format;

#[cfg(any(
    feature = "rawaudio",
    feature = "ass",
    feature = "sup",
    feature = "srt",
    feature = "webvtt"
))]
mod detect;
#[cfg(any(feature = "ass", feature = "srt", feature = "webvtt"))]
mod subtitles;
#[cfg(feature = "srt")]
pub mod srt {
    pub use crate::subtitles::SrtDemuxer;
}
#[cfg(feature = "webvtt")]
pub mod webvtt {
    pub use crate::subtitles::WebVttDemuxer;
}
#[cfg(any(
    feature = "rawaudio",
    feature = "ass",
    feature = "sup",
    feature = "srt",
    feature = "webvtt"
))]
pub use detect::{detect_format, id3_end};

#[cfg(any(
    feature = "ass",
    feature = "sup",
    feature = "srt",
    feature = "webvtt",
    feature = "rawaudio",
    feature = "flac",
    feature = "matroska",
    feature = "mpegts",
    feature = "isobmff"
))]
pub mod any;
mod first_times;
pub use first_times::FirstTimes;
#[cfg(feature = "ass")]
pub mod ass {
    pub use crate::subtitles::{
        AssDemuxer,
        ass::{event_font_names, header_font_names},
    };
}

#[cfg(feature = "sup")]
#[path = "subtitles/sup.rs"]
pub mod sup;

#[cfg(any(feature = "mpegts", feature = "matroska", feature = "isobmff"))]
mod video_stream;
#[cfg(feature = "isobmff")]
pub use video_stream::fill_keyframe_hdr;
