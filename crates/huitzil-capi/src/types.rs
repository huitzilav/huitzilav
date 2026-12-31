// SPDX-License-Identifier: MPL-2.0
use super::*;
pub(super) fn codec(id: CodecId) -> u32 {
    match id {
        CodecId::H264 => 1,
        CodecId::Hevc => 2,
        CodecId::Av1 => 3,
        CodecId::Vp9 => 4,
        CodecId::Aac => 5,
        CodecId::Ac3 => 6,
        CodecId::Eac3 => 7,
        CodecId::Opus => 8,
        CodecId::Flac => 9,
        CodecId::Unknown(_) => 0,
        CodecId::Mpeg1Video => 10,
        CodecId::Mpeg2Video => 11,
        CodecId::Mpeg4Visual => 12,
        CodecId::Vc1 => 13,
        CodecId::Mp1 => 14,
        CodecId::Mp2 => 15,
        CodecId::Mp3 => 16,
        CodecId::AacLatm => 17,
        CodecId::Dts => 18,
        CodecId::TrueHd => 19,
        CodecId::PcmBluray => 20,
        CodecId::DvbSubtitle => 21,
        CodecId::DvbTeletext => 22,
        CodecId::HdmvPgs => 23,
        CodecId::HdmvText => 24,
        CodecId::BinData => 25,
        CodecId::Vp8 => 26,
        CodecId::Theora => 27,
        CodecId::Mjpeg => 28,
        CodecId::MsMpeg4V3 => 29,
        CodecId::Wmv3 => 30,
        CodecId::Vorbis => 31,
        CodecId::Mlp => 32,
        CodecId::Alac => 33,
        CodecId::Pcm { .. } => 34,
        CodecId::SubRip => 35,
        CodecId::Ass => 36,
        CodecId::WebVtt => 37,
        CodecId::DvdSubtitle => 38,
        CodecId::Png => 39,
        CodecId::Gif => 40,
        CodecId::Tiff => 41,
        CodecId::Ttf => 42,
        CodecId::Otf => 43,
        CodecId::Cea608 => 44,
        CodecId::PcmS8 => 45,
    }
}
/// The other way round, as far as sound goes. `None` for a number that is no sound codec.
#[cfg(feature = "audio")]
pub(super) fn audio_codec(track: &Track) -> Option<CodecId> {
    Some(match track.codec {
        0 => CodecId::Unknown(track.fourcc),
        5 => CodecId::Aac,
        6 => CodecId::Ac3,
        7 => CodecId::Eac3,
        8 => CodecId::Opus,
        9 => CodecId::Flac,
        14 => CodecId::Mp1,
        15 => CodecId::Mp2,
        16 => CodecId::Mp3,
        17 => CodecId::AacLatm,
        18 => CodecId::Dts,
        19 => CodecId::TrueHd,
        20 => CodecId::PcmBluray,
        31 => CodecId::Vorbis,
        32 => CodecId::Mlp,
        33 => CodecId::Alac,
        34 => CodecId::Pcm {
            bits: track.bits_per_sample.try_into().ok()?,
            float: track.pcm_float != 0,
            big_endian: track.pcm_big_endian != 0,
        },
        45 => CodecId::PcmS8,
        _ => return None,
    })
}
pub(super) fn profile(id: AudioProfile) -> u32 {
    match id {
        AudioProfile::DtsCore => 1,
        AudioProfile::DtsEs => 2,
        AudioProfile::Dts9624 => 3,
        AudioProfile::DtsHdHra => 4,
        AudioProfile::DtsHdMa => 5,
        AudioProfile::DtsExpress => 6,
        AudioProfile::DtsX => 7,
        AudioProfile::DtsUhd => 8,
        AudioProfile::TrueHd => 9,
        AudioProfile::TrueHdAtmos => 10,
        AudioProfile::Eac3 => 11,
        AudioProfile::Eac3Atmos => 12,
    }
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Hint {
    pub struct_size: u32,
    pub kind: u32,
    pub offset: u64,
    pub len: u64,
    pub priority: u32,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Io {
    pub struct_size: u32,
    pub flags: u32,
    pub size: u64,
    pub opaque: Ptr,
    pub read_at: Option<extern "C" fn(Ptr, u64, *mut u8, u64) -> i64>,
    pub abort: Option<extern "C" fn(Ptr) -> i32>,
    pub hint: Option<extern "C" fn(Ptr, *const Hint)>,
    pub resident: Option<extern "C" fn(Ptr, u64, u64) -> i32>,
    pub reserved: [u64; 3],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Allocator {
    pub struct_size: u32,
    pub opaque: Ptr,
    pub alloc: Option<extern "C" fn(Ptr, u64, u64, *mut Ptr) -> Ptr>,
    pub release: Option<extern "C" fn(Ptr, Ptr)>,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Config {
    pub struct_size: u32,
    pub format: u32,
    pub padding: u64,
    pub align: u64,
    pub flags: u64,
    pub text_code_page: u64,
    pub start_time_us: i64,
    pub seek_tolerance_us: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Format {
    pub struct_size: u32,
    pub format: u32,
    pub duration_us: i64,
    pub track_count: u32,
    pub chapter_count: u32,
    pub attachment_count: u32,
    pub seekable: u32,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Track {
    pub struct_size: u32,
    pub kind: u32,
    pub codec: u32,
    pub fourcc: [u8; 4],
    pub tb_num: u32,
    pub tb_den: u32,
    pub duration: i64,
    pub language: *const c_char,
    pub name: *const c_char,
    pub flags: u32,
    pub bitstream: u32,
    pub codec_delay_ns: i64,
    pub seek_preroll_ns: i64,
    pub extradata: *const u8,
    pub extradata_size: u64,
    pub valid: u32,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub sar_num: u32,
    pub sar_den: u32,
    pub field_order: u32,
    pub rotation: u32,
    pub primaries: u32,
    pub transfer: u32,
    pub matrix: u32,
    pub full_range: u32,
    pub mastering_xy: [u16; 8],
    pub max_luminance: u32,
    pub min_luminance: u32,
    pub max_cll: u32,
    pub max_fall: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub profile: u32,
    pub pcm_float: u32,
    pub pcm_big_endian: u32,
    pub side_data_count: u32,
    pub side_data: *const Side,
    pub reserved: [u64; 3],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Packet {
    pub struct_size: u32,
    pub track: u32,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub pos: u64,
    pub flags: u32,
    pub trim_start: u32,
    pub trim_end: u32,
    pub side_data_count: u32,
    pub data: Ptr,
    pub size: u64,
    pub token: Ptr,
    pub side_data: *const Side,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AudioFormat {
    pub struct_size: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub layout: u32,
    pub codec: *const c_char,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Samples {
    pub struct_size: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub layout: u32,
    pub data: *const f32,
    pub frames: u64,
    pub cut_start: u64,
    pub format_changed: u32,
    pub reserved: [u64; 3],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AudioCodec {
    pub struct_size: u32,
    pub flags: u32,
    pub name: *const c_char,
    pub opaque: Ptr,
    pub open: Option<extern "C" fn(Ptr, *const Track, *mut Ptr) -> i32>,
    pub decode: Option<extern "C" fn(Ptr, *const Packet, *mut Samples) -> i32>,
    pub reset: Option<extern "C" fn(Ptr)>,
    pub close: Option<extern "C" fn(Ptr)>,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ConvertConfig {
    pub struct_size: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub layout: u32,
    pub bass: f32,
    pub flags: u32,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RawSamples {
    pub struct_size: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub layout: u32,
    pub form: u32,
    pub data: *const c_void,
    pub planes: *const *const c_void,
    pub frames: u64,
    pub reserved: [u64; 3],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Converted {
    pub struct_size: u32,
    pub channels: u32,
    pub data: *const f32,
    pub frames: u64,
    pub early_ns: u64,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Image {
    pub struct_size: u32,
    pub kind: u32,
    pub id: u64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixels: *const u8,
    pub size: u64,
    pub color: [u8; 4],
    pub flags: u32,
    pub reserved: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Picture {
    pub struct_size: u32,
    pub changed: u32,
    pub canvas_width: u32,
    pub canvas_height: u32,
    pub place: [f64; 4],
    pub images: *const Image,
    pub image_count: u64,
    pub next_change_us: i64,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TextStyle {
    pub struct_size: u32,
    pub flags: u32,
    pub font: *const c_char,
    pub size: f32,
    pub outline: f32,
    pub shadow: f32,
    pub margin: f32,
    pub color: [u8; 4],
    pub outline_color: [u8; 4],
    pub background: [u8; 4],
    pub reserved0: u32,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TextRenderer {
    pub struct_size: u32,
    pub flags: u32,
    pub opaque: Ptr,
    pub draw: Option<
        extern "C" fn(Ptr, *const c_char, u64, u32, u32, *mut *const Image, *mut u64) -> i32,
    >,
    pub close: Option<extern "C" fn(Ptr)>,
    pub reserved: [u64; 3],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::offset_of;
    macro_rules! layout {
        ($t:ty,$size:literal,$field:ident,$offset:literal,$reserved:literal) => {
            assert!(size_of::<$t>() == $size);
            assert!(offset_of!($t, struct_size) == 0);
            assert!(offset_of!($t, $field) == $offset);
            assert!(offset_of!($t, reserved) == $reserved);
        };
    }
    layout!(Chapter, 72, title, 32, 40);
    layout!(Attachment, 64, size, 24, 32);
    layout!(Side, 64, data, 8, 48);
    assert!(offset_of!(Side, mapping_type) == 40);
    layout!(Counters, 88, bytes_direct, 24, 56);
    layout!(Event, 56, offset, 16, 24);
    layout!(Hint, 64, len, 16, 32);
    layout!(HlsRequest, 72, sequence, 32, 48);
    assert!(offset_of!(HlsRequest, list) == 40);
    layout!(HlsStream, 64, uri, 24, 32);
    layout!(HlsIo, 88, open, 16, 56);
    assert!(size_of::<HlsInfo>() == 64);
    assert!(offset_of!(HlsInfo, target_duration_us) == 32);
    assert!(offset_of!(HlsInfo, open_playlist_ms) == 40);
    assert!(offset_of!(HlsInfo, packets_sanitized) == 56);
    layout!(Io, 80, read_at, 24, 56);
    assert!(offset_of!(Io, resident) == 48);
    layout!(Allocator, 64, alloc, 16, 32);
    assert!(size_of::<Config>() == 56);
    assert!(offset_of!(Config, struct_size) == 0);
    assert!(offset_of!(Config, padding) == 8);
    assert!(offset_of!(Config, seek_tolerance_us) == 48);
    assert!(offset_of!(Config, start_time_us) == 40);
    assert!(offset_of!(Config, text_code_page) == 32);
    layout!(Format, 64, track_count, 16, 32);
    layout!(Track, 232, extradata, 72, 208);
    layout!(Packet, 112, data, 56, 88);
    layout!(Image, 72, pixels, 32, 56);
    layout!(Picture, 96, images, 48, 72);
    layout!(TextStyle, 72, font, 8, 48);
    layout!(TextRenderer, 56, draw, 16, 32);
    layout!(AudioFormat, 56, codec, 16, 24);
    layout!(Samples, 72, data, 16, 48);
    layout!(AudioCodec, 80, open, 24, 56);
};
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Counters {
    pub struct_size: u32,
    pub reads: u64,
    pub bytes_read: u64,
    pub bytes_direct: u64,
    pub bytes_copied: u64,
    pub resyncs: u64,
    pub dropped_packets: u64,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Side {
    pub struct_size: u32,
    pub kind: u32,
    pub data: *const u8,
    pub size: u64,
    pub id: u64,
    pub profile: u8,
    pub level: u8,
    pub flags: u8,
    pub compatibility: u8,
    pub mapping_type: u64,
    pub reserved: [u64; 2],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Chapter {
    pub struct_size: u32,
    pub uid: u64,
    pub start_us: i64,
    pub end_us: i64,
    pub title: *const c_char,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Attachment {
    pub struct_size: u32,
    pub name: *const c_char,
    pub media_type: *const c_char,
    pub size: u64,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Event {
    pub struct_size: u32,
    pub track: u32,
    pub rule: *const c_char,
    pub offset: u64,
    pub reserved: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HlsRequest {
    pub struct_size: u32,
    pub kind: u32,
    pub uri: *const c_char,
    pub offset: u64,
    pub len: u64,
    pub sequence: u64,
    pub list: u32,
    pub padding: u32,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HlsStream {
    pub struct_size: u32,
    pub flags: u32,
    pub size: u64,
    pub opaque: Ptr,
    pub uri: *const c_char,
    pub reserved: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HlsIo {
    pub struct_size: u32,
    pub flags: u32,
    pub opaque: Ptr,
    pub open: Option<extern "C" fn(Ptr, *const HlsRequest, *mut HlsStream) -> i32>,
    pub read_at: Option<extern "C" fn(Ptr, Ptr, u64, *mut u8, u64) -> i64>,
    pub close: Option<extern "C" fn(Ptr, Ptr)>,
    pub upcoming: Option<extern "C" fn(Ptr, *const HlsRequest)>,
    pub abort: Option<extern "C" fn(Ptr) -> i32>,
    pub reserved: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HlsWindow {
    pub struct_size: u32,
    pub flags: u32,
    pub oldest_us: i64,
    pub newest_us: i64,
    pub live_us: i64,
    pub dropped: u64,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HlsInfo {
    pub struct_size: u32,
    pub flags: u32,
    pub start_us: i64,
    pub listed_us: i64,
    pub segment_count: u64,
    pub target_duration_us: u64,
    pub open_playlist_ms: u32,
    pub open_init_ms: u32,
    pub open_first_byte_ms: u32,
    pub open_first_packet_ms: u32,
    pub packets_sanitized: u32,
    pub pts_repaired: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Header {
    pub name: *const c_char,
    pub value: *const c_char,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Bytes {
    pub data: *const u8,
    pub size: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ClientConfig {
    pub struct_size: u32,
    pub flags: u32,
    pub roots: *const Bytes,
    pub root_count: u64,
    pub opaque: Ptr,
    pub accept_certificate: Option<extern "C" fn(Ptr, *const c_char, *const Bytes, u64) -> i32>,
    pub connect_timeout_ms: u32,
    pub stall_timeout_ms: u32,
    pub reserved: [u64; 4],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HttpRequest {
    pub struct_size: u32,
    pub flags: u32,
    pub url: *const c_char,
    pub headers: *const Header,
    pub header_count: u64,
    pub proxy: *const c_char,
    pub format: u32,
    pub login_timeout_ms: u32,
    pub open_retry_ms: u32,
    pub retry_ms: u32,
    pub buffer_bytes: u64,
    pub opaque: Ptr,
    pub login: Option<extern "C" fn(Ptr, *mut http::Http)>,
    pub history_bytes: u64,
    pub reserved: [u64; 3],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HttpInfo {
    pub struct_size: u32,
    pub state: u32,
    pub error: u32,
    pub http_status: u32,
    pub size: u64,
    pub bytes_received: u64,
    pub buffered_bytes: u64,
    pub requests: u64,
    pub reconnects: u64,
    pub retries: u64,
    pub waits: u64,
    pub wait_us: u64,
    pub longest_wait_us: u64,
    pub download_us: u64,
    pub reserved: [u64; 6],
}
