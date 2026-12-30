// SPDX-License-Identifier: MPL-2.0
pub const HUITZIL_OK: i32 = 0;
pub const HUITZIL_END: i32 = 1;
pub const HUITZIL_NEEDS_REOPEN: i32 = 2;
pub const HUITZIL_E_ARG: i32 = -1;
pub const HUITZIL_E_DATA: i32 = -2;
pub const HUITZIL_E_IO: i32 = -3;
pub const HUITZIL_E_UNSUPPORTED: i32 = -4;
pub const HUITZIL_E_NOMEM: i32 = -5;
pub const HUITZIL_E_LIMIT: i32 = -6;
pub const HUITZIL_E_ABORTED: i32 = -7;
pub const HUITZIL_E_NOT_CONTINUATION: i32 = -8;
pub const HUITZIL_E_INTERNAL: i32 = -9;
pub const HUITZIL_E_NOT_READY: i32 = -10;
pub const HUITZIL_E_BEHIND_WINDOW: i32 = -12;
pub const HUITZIL_E_NO_MEDIA: i32 = -11;

pub const HUITZIL_FORMAT_AUTO: u32 = 0;
pub const HUITZIL_FORMAT_MKV: u32 = 1;
pub const HUITZIL_FORMAT_MP4: u32 = 2;
pub const HUITZIL_FORMAT_TS: u32 = 3;
pub const HUITZIL_FORMAT_FLAC: u32 = 4;
pub const HUITZIL_FORMAT_OGG: u32 = 5;
pub const HUITZIL_FORMAT_WAV: u32 = 6;
pub const HUITZIL_FORMAT_AVI: u32 = 7;
pub const HUITZIL_FORMAT_RAWAUDIO: u32 = 8;
pub const HUITZIL_FORMAT_SRT: u32 = 9;
pub const HUITZIL_FORMAT_WEBVTT: u32 = 10;
pub const HUITZIL_FORMAT_ASS: u32 = 11;
pub const HUITZIL_FORMAT_SUP: u32 = 12;
pub const HUITZIL_FORMAT_HLS: u32 = 13;

pub const HUITZIL_IO_SEEKABLE: u32 = 1;
pub const HUITZIL_KEY: u32 = 1;
pub const HUITZIL_CORRUPT: u32 = 2;
pub const HUITZIL_DISCARD: u32 = 4;

pub const HUITZIL_VIDEO: u32 = 1;
pub const HUITZIL_AUDIO: u32 = 2;
pub const HUITZIL_SUBTITLE: u32 = 3;
pub const HUITZIL_OTHER: u32 = 4;

pub const HUITZIL_DEFAULT: u32 = 1;
pub const HUITZIL_FORCED: u32 = 2;
pub const HUITZIL_HEARING_IMPAIRED: u32 = 4;
pub const HUITZIL_VISUALLY_IMPAIRED: u32 = 8;
pub const HUITZIL_ORIGINAL: u32 = 16;
pub const HUITZIL_COMMENTARY: u32 = 32;

pub const HUITZIL_NONE: u32 = 0;
pub const HUITZIL_LENGTH_PREFIXED_1: u32 = 1;
pub const HUITZIL_LENGTH_PREFIXED_2: u32 = 2;
pub const HUITZIL_LENGTH_PREFIXED_4: u32 = 4;
pub const HUITZIL_ANNEX_B: u32 = 8;

pub const HUITZIL_WIDTH: u32 = 1;
pub const HUITZIL_HEIGHT: u32 = 2;
pub const HUITZIL_FRAME_RATE: u32 = 4;
pub const HUITZIL_SAR: u32 = 8;
pub const HUITZIL_FIELD_ORDER: u32 = 16;
pub const HUITZIL_ROTATION: u32 = 32;
pub const HUITZIL_COLOR: u32 = 64;
pub const HUITZIL_FULL_RANGE: u32 = 128;
pub const HUITZIL_MASTERING: u32 = 256;
pub const HUITZIL_LIGHT: u32 = 512;
pub const HUITZIL_SAMPLE_RATE: u32 = 1024;
pub const HUITZIL_CHANNELS: u32 = 2048;
pub const HUITZIL_BITS: u32 = 4096;
pub const HUITZIL_PROFILE: u32 = 8192;

pub const HUITZIL_PROGRESSIVE: u32 = 1;
pub const HUITZIL_TOP_FIRST: u32 = 2;
pub const HUITZIL_BOTTOM_FIRST: u32 = 3;
pub const HUITZIL_INTERLACED: u32 = 4;

pub const HUITZIL_WILL_READ: u32 = 1;
pub const HUITZIL_INDEX_AT: u32 = 2;
pub const HUITZIL_SEEK_TARGET: u32 = 3;
pub const HUITZIL_SEQUENTIAL: u32 = 4;
pub const HUITZIL_KEEP: u32 = 5;
pub const HUITZIL_LANDING: u32 = 6;

pub const HUITZIL_NOW: u32 = 1;
pub const HUITZIL_SOON: u32 = 2;

pub const HUITZIL_CODEC_UNKNOWN: u32 = 0;
pub const HUITZIL_CODEC_H264: u32 = 1;
pub const HUITZIL_CODEC_HEVC: u32 = 2;
pub const HUITZIL_CODEC_AV1: u32 = 3;
pub const HUITZIL_CODEC_VP9: u32 = 4;
pub const HUITZIL_CODEC_AAC: u32 = 5;
pub const HUITZIL_CODEC_AC3: u32 = 6;
pub const HUITZIL_CODEC_EAC3: u32 = 7;
pub const HUITZIL_CODEC_OPUS: u32 = 8;
pub const HUITZIL_CODEC_FLAC: u32 = 9;
pub const HUITZIL_CODEC_MPEG1VIDEO: u32 = 10;
pub const HUITZIL_CODEC_MPEG2VIDEO: u32 = 11;
pub const HUITZIL_CODEC_MPEG4VISUAL: u32 = 12;
pub const HUITZIL_CODEC_VC1: u32 = 13;
pub const HUITZIL_CODEC_MP1: u32 = 14;
pub const HUITZIL_CODEC_MP2: u32 = 15;
pub const HUITZIL_CODEC_MP3: u32 = 16;
pub const HUITZIL_CODEC_AACLATM: u32 = 17;
pub const HUITZIL_CODEC_DTS: u32 = 18;
pub const HUITZIL_CODEC_TRUEHD: u32 = 19;
pub const HUITZIL_CODEC_PCMBLURAY: u32 = 20;
pub const HUITZIL_CODEC_DVBSUBTITLE: u32 = 21;
pub const HUITZIL_CODEC_DVBTELETEXT: u32 = 22;
pub const HUITZIL_CODEC_HDMVPGS: u32 = 23;
pub const HUITZIL_CODEC_HDMVTEXT: u32 = 24;
pub const HUITZIL_CODEC_BINDATA: u32 = 25;
pub const HUITZIL_CODEC_VP8: u32 = 26;
pub const HUITZIL_CODEC_THEORA: u32 = 27;
pub const HUITZIL_CODEC_MJPEG: u32 = 28;
pub const HUITZIL_CODEC_MSMPEG4V3: u32 = 29;
pub const HUITZIL_CODEC_WMV3: u32 = 30;
pub const HUITZIL_CODEC_VORBIS: u32 = 31;
pub const HUITZIL_CODEC_MLP: u32 = 32;
pub const HUITZIL_CODEC_ALAC: u32 = 33;
pub const HUITZIL_CODEC_PCM: u32 = 34;
pub const HUITZIL_CODEC_SUBRIP: u32 = 35;
pub const HUITZIL_CODEC_ASS: u32 = 36;
pub const HUITZIL_CODEC_WEBVTT: u32 = 37;
pub const HUITZIL_CODEC_DVDSUBTITLE: u32 = 38;
pub const HUITZIL_CODEC_PNG: u32 = 39;
pub const HUITZIL_CODEC_GIF: u32 = 40;
pub const HUITZIL_CODEC_TIFF: u32 = 41;
pub const HUITZIL_CODEC_TTF: u32 = 42;
pub const HUITZIL_CODEC_OTF: u32 = 43;
pub const HUITZIL_CODEC_CEA608: u32 = 44;

pub const HUITZIL_PROFILE_UNKNOWN: u32 = 0;
pub const HUITZIL_PROFILE_DTSCORE: u32 = 1;
pub const HUITZIL_PROFILE_DTSES: u32 = 2;
pub const HUITZIL_PROFILE_DTS9624: u32 = 3;
pub const HUITZIL_PROFILE_DTSHDHRA: u32 = 4;
pub const HUITZIL_PROFILE_DTSHDMA: u32 = 5;
pub const HUITZIL_PROFILE_DTSEXPRESS: u32 = 6;
pub const HUITZIL_PROFILE_DTSX: u32 = 7;
pub const HUITZIL_PROFILE_DTSUHD: u32 = 8;
pub const HUITZIL_PROFILE_TRUEHD: u32 = 9;
pub const HUITZIL_PROFILE_TRUEHDATMOS: u32 = 10;
pub const HUITZIL_PROFILE_EAC3: u32 = 11;
pub const HUITZIL_PROFILE_EAC3ATMOS: u32 = 12;

pub const HUITZIL_CONTINUES: u32 = 0;
pub const HUITZIL_STARTS_AT: u32 = 1;
pub const HUITZIL_NO_PADDING: u64 = 1;
pub const HUITZIL_START_HINT: u64 = 2;
pub const HUITZIL_SEEK_TOLERANCE: u64 = 4;

pub const HUITZIL_DOLBY_VISION: u32 = 1;
pub const HUITZIL_BLOCK_MAPPING: u32 = 2;
pub const HUITZIL_BLOCK_ADDITIONAL: u32 = 3;
pub const HUITZIL_HDR10_PLUS: u32 = 4;
pub const HUITZIL_NEW_EXTRADATA: u32 = 5;
pub const HUITZIL_HDR_VIVID: u32 = 6;
pub const HUITZIL_DOLBY_VISION_RPU: u32 = 7;

pub const HUITZIL_DV_BL: u32 = 1;
pub const HUITZIL_DV_EL: u32 = 2;
pub const HUITZIL_DV_RPU: u32 = 4;

pub const HUITZIL_HLS_PLAYLIST: u32 = 1;
pub const HUITZIL_HLS_INIT: u32 = 2;
pub const HUITZIL_HLS_MEDIA: u32 = 3;

pub const HUITZIL_HLS_SEPARATE_AUDIO: u32 = 1;
pub const HUITZIL_HLS_UNCHANGED: u32 = 1;

pub const HUITZIL_HLS_ROLLING: u32 = 2;
pub const HUITZIL_HLS_ENDED: u32 = 1;

pub const HUITZIL_BUILTIN_FIRST: u32 = 1;
pub const HUITZIL_U8: u32 = 1;
pub const HUITZIL_S16: u32 = 2;
pub const HUITZIL_S32: u32 = 3;
pub const HUITZIL_F32: u32 = 4;
pub const HUITZIL_F64: u32 = 5;
pub const HUITZIL_MAY_EXCEED: u32 = 1;

pub const HUITZIL_RGBA: u32 = 1;
pub const HUITZIL_MASK: u32 = 2;
pub const HUITZIL_IMAGE_FORCED: u32 = 1;
pub const HUITZIL_TEXT_BOLD: u32 = 1;
pub const HUITZIL_TEXT_BOX: u32 = 2;
pub const HUITZIL_CC1: u32 = 1;
pub const HUITZIL_CC2: u32 = 2;
pub const HUITZIL_CC3: u32 = 4;
pub const HUITZIL_CC4: u32 = 8;

pub const HUITZIL_NO_HTTP2: u32 = 1;
pub const HUITZIL_NO_HTTP3: u32 = 2;
pub const HUITZIL_HTTP_RESUMES: u32 = 1;
pub const HUITZIL_HTTP_CONNECTING: u32 = 0;
pub const HUITZIL_HTTP_READY: u32 = 1;
pub const HUITZIL_HTTP_FAILED: u32 = 2;
pub const HUITZIL_HTTP_CLOSED: u32 = 3;
pub const HUITZIL_HTTP_NO_ERROR: u32 = 0;
pub const HUITZIL_HTTP_STATUS: u32 = 1;
pub const HUITZIL_HTTP_TLS: u32 = 2;
pub const HUITZIL_HTTP_UNREACHABLE: u32 = 3;
pub const HUITZIL_HTTP_CHANGED: u32 = 4;
pub const HUITZIL_HTTP_NO_LENGTH: u32 = 5;
pub const HUITZIL_HTTP_BAD_ANSWER: u32 = 6;
pub const HUITZIL_HTTP_BAD_REQUEST: u32 = 7;
