// SPDX-License-Identifier: MPL-2.0
//! Raw C interface for Rust hosts. All calls require the pointer, lifetime,
//! ownership and threading guarantees in include/huitzil.h.
#[cfg(feature = "audio")]
pub use crate::audio::Audio;
#[cfg(feature = "subtitles")]
use crate::subtitles;
#[cfg(feature = "subtitles")]
pub use crate::subtitles::Subtitles;
pub use crate::{Handle, types::*};
use std::ffi::c_char;
mod constants;
pub use constants::*;

// CAPI-D25. One signature defines both the unsafe import and a compile-time
// check against the private implementation, including its calling convention.
macro_rules! declarations {
    ($( $(#[$attr:meta])* $module:ident :: $name:ident ($($arg:ident : $ty:ty),*) -> $ret:ty; )*) => {
        // Handle is opaque and crosses the boundary only by pointer.
        #[allow(improper_ctypes)]
        // SAFETY: these symbols are provided by this crate and checked below.
        unsafe extern "C" {
            $($(#[$attr])* pub fn $name($($arg:$ty),*) -> $ret;)*
        }
        $(
            $(#[$attr])*
            const _: unsafe extern "C" fn($($ty),*) -> $ret = $module::$name;
        )*
    };
}
#[cfg(feature = "audio")]
use crate::audio;
#[cfg(feature = "hls")]
use crate::hls;
use crate::{self as root, extra};
declarations! {
    root::huitzil_abi_version() -> u32;
    root::huitzil_has_capability(p: *const c_char) -> i32;
    root::huitzil_probe(p: *const u8, len: u64, size: u64, out: *mut u32) -> i32;
    root::huitzil_open(io: *const Io, a: *const Allocator, c: *const Config, out: *mut *mut Handle) -> i32;
    root::huitzil_format_info(h: *mut Handle, out: *mut Format) -> i32;
    root::huitzil_track_info(h: *mut Handle, index: u32, out: *mut Track) -> i32;
    root::huitzil_set_track_enabled(h: *mut Handle, index: u32, on: i32) -> i32;
    root::huitzil_read_packet(h: *mut Handle, out: *mut Packet) -> i32;
    root::huitzil_packet_free(h: *mut Handle, p: *mut Packet) -> i32;
    root::huitzil_seek(h: *mut Handle, time: i64, flags: u32, out: *mut i64) -> i32;
    root::huitzil_state(h: *mut Handle) -> i32;
    root::huitzil_destroy(h: *mut Handle) -> i32;
    root::huitzil_interrupt(h: *mut Handle) -> i32;
    root::huitzil_clear_interrupt(h: *mut Handle) -> i32;
    root::huitzil_resume(h: *mut Handle, io: *const Io, timeline: u32, start: i64) -> i32;
    extra::huitzil_deliver_earlier_subtitles(h: *mut Handle, tracks: *const u32, count: u32) -> i32;
    extra::huitzil_chapter_info(h: *mut Handle, index: u32, out: *mut Chapter) -> i32;
    extra::huitzil_attachment_info(h: *mut Handle, index: u32, out: *mut Attachment) -> i32;
    extra::huitzil_read_attachment(h: *mut Handle, index: u32, out: *mut Packet) -> i32;
    extra::huitzil_counters(h: *mut Handle, out: *mut Counters) -> i32;
    extra::huitzil_take_diagnostics(h: *mut Handle, buf: *mut Event, cap: u64, count: *mut u64) -> i32;
    extra::huitzil_ass_font_names(data: *const u8, len: u64, kind: u32, out: *mut c_char, cap: u64, needed: *mut u64) -> i32;
    #[cfg(feature="hls")]
    hls::huitzil_open_hls(uri: *const c_char, io: *const HlsIo, a: *const Allocator, c: *const Config, out: *mut *mut Handle) -> i32;
    #[cfg(feature="hls")]
    hls::huitzil_hls_get_info(h: *mut Handle, out: *mut HlsInfo) -> i32;
    #[cfg(feature="hls")]
    hls::huitzil_hls_set_seek_tolerance(h: *mut Handle, tolerance_us: u64) -> i32;
    #[cfg(feature="audio")]
    audio::huitzil_audio_open(track: *const Track, codec: *const AudioCodec, out: *mut *mut Audio) -> i32;
    #[cfg(feature="audio")]
    audio::huitzil_audio_info(h: *mut Audio, out: *mut AudioFormat) -> i32;
    #[cfg(feature="audio")]
    audio::huitzil_audio_decode(h: *mut Audio, p: *const Packet, out: *mut Samples) -> i32;
    #[cfg(feature="audio")]
    audio::huitzil_audio_reset(h: *mut Audio) -> i32;
    #[cfg(feature="audio")]
    audio::huitzil_audio_destroy(h: *mut Audio) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_text_style_default(out: *mut TextStyle) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_subtitles_open(t: *const Track, r: *const TextRenderer, s: *const TextStyle, out: *mut *mut Subtitles) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_captions_open(t: *const Track, channel: u32, r: *const TextRenderer, s: *const TextStyle, out: *mut *mut Subtitles) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_caption_channels(t: *const Track, p: *const Packet, out: *mut u32) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_subtitles_push(h: *mut Subtitles, p: *const Packet) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_subtitles_end(h: *mut Subtitles) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_subtitles_draw(h: *mut Subtitles, time: i64, width: u32, height: u32, out: *mut Picture) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_subtitles_reset(h: *mut Subtitles) -> i32;
    #[cfg(feature="subtitles")]
    subtitles::huitzil_subtitles_destroy(h: *mut Subtitles) -> i32;
}
