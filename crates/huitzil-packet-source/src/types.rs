// SPDX-License-Identifier: MPL-2.0
//! PKS-D01. Layout mirrors huitzil_packet_source.h.
use std::ffi::{c_char, c_void};
pub type Ptr = *mut c_void;
pub const OK: i32 = 0;
pub const END: i32 = 1;
pub const EMPTY: i32 = 2;
pub const ARG: i32 = -1;
pub const UNSUPPORTED: i32 = -2;
pub const DATA: i32 = -3;
pub const NETWORK: i32 = -4;
pub const STALLED: i32 = -5;
pub const NOT_LISTED: i32 = -6;
pub const CANCELLED: i32 = -7;
pub const NOMEM: i32 = -8;
pub const INTERNAL: i32 = -9;
pub const INTERRUPTED: i32 = -10;
pub const BEHIND_WINDOW: i32 = -11;
pub const NOT_CONTINUATION: i32 = -12;
pub const LIVE: u64 = 1;
pub const SEPARATE_AUDIO: u64 = 2;
pub const ENDED: u32 = 1;
pub const ROLLING: u32 = 2;
pub const ADTS: u32 = 16;
pub const WORKING: u32 = 1;
pub const WAITING: u32 = 2;
pub const FULL: u32 = 3;
pub const FINISHED: u32 = 4;

macro_rules! descriptor {
    ($name:ident, $size:literal, $reserved:literal, $($field:ident: $ty:ty),+ $(,)?) => {
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        pub struct $name {
            pub struct_size: u32,
            $(pub $field: $ty,)+
            pub reserved: [u64; $reserved],
        }
        impl $name {
            pub fn new() -> Self {
                Self { struct_size: size_of::<Self>() as _, ..Self::default() }
            }
        }
        #[cfg(target_pointer_width = "64")]
        const _: () = assert!(size_of::<$name>() == $size);
    };
}

descriptor!(Request, 56, 1,
    kind: u32,
    uri: *const c_char,
    offset: u64,
    len: u64,
    sequence: u64, list:u32, reserved32:u32,
);
descriptor!(Net, 80, 2,
    ctx: Ptr,
    open: Option<unsafe extern "C" fn(Ptr, *const Request, *mut Ptr) -> i32>,
    read: Option<unsafe extern "C" fn(Ptr, Ptr, *mut u8, u64) -> i64>,
    final_uri: Option<unsafe extern "C" fn(Ptr, Ptr) -> *const c_char>,
    close: Option<unsafe extern "C" fn(Ptr, Ptr)>,
    interrupt: Option<unsafe extern "C" fn(Ptr, i32)>,
    released: Option<unsafe extern "C" fn(Ptr)>,
);
descriptor!(Config, 48, 1,
    list_wait_ms: u32,
    start_us: i64,
    tolerance_us: u64,
    queue_bytes: u64, flags:u64,
);
descriptor!(Window,48, 2, flags:u32, oldest_us:i64,newest_us:i64,live_us:i64,);
descriptor!(Info, 64, 0,
    track_count: u32, container:u32, reserved32:u32,
    landed_us: i64,
    list_position_us: i64,
    duration_us: i64,zero_us:i64,
    open_playlist_ms: u32,
    open_init_ms: u32,
    open_first_byte_ms: u32,
    open_first_packet_ms: u32,
);
descriptor!(State, 56, 0,
    phase: u32,
    status: i32,
    net_error: i64,
    queued_bytes: u64,
    queued_us: u64,
    packets_sanitized: u64,
    pts_repaired: u64,
);
descriptor!(Track, 192, 0,
    kind: u32,
    codec: u32,
    packaging: u32,
    tb_num: u32,
    tb_den: u32,
    start: i64,
    extradata: *const u8,
    extradata_size: u64,
    valid: u32,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    sar_num: u32,
    sar_den: u32,
    field_order: u32,
    rotation: u32,
    primaries: u32,
    transfer: u32,
    matrix: u32,
    full_range: u32,
    mastering_xy: [u16; 8],
    max_luminance: u32,
    min_luminance: u32,
    max_cll: u32,
    max_fall: u32,
    dolby_vision: *const u8,
    dolby_vision_size: u64,
    sample_rate: u32,
    channels: u32,bits_per_sample:u32,pcm:u32,flags:u32,fourcc:u32,
    first_keyframe: *const u8,
    first_keyframe_size: u64,
);
descriptor!(Packet, 104, 2,
    track: u32,
    flags: u32,
    pts: i64,
    dts: i64,
    duration: i64,
    data: *mut u8,
    size: u64,
    token: Ptr,
    new_extradata: *const u8,
    new_extradata_size: u64,trim_start:u32,trim_end:u32,
);
#[repr(C)]
pub struct Api {
    pub struct_size: u32,
    pub version: u32,
    pub create: unsafe extern "C" fn(*const c_char, *const Net, *const Config, *mut Ptr) -> i32,
    pub wait_open: unsafe extern "C" fn(Ptr, *mut Info) -> i32,
    pub track: unsafe extern "C" fn(Ptr, u32, *mut Track) -> i32,
    pub read: unsafe extern "C" fn(Ptr, *mut Packet) -> i32,
    pub seek: unsafe extern "C" fn(Ptr, i64, u64, *mut i64) -> i32,
    pub state: unsafe extern "C" fn(Ptr, *mut State),
    pub interrupt_read: unsafe extern "C" fn(Ptr, i32),
    pub cancel: unsafe extern "C" fn(Ptr),
    pub retain: unsafe extern "C" fn(Ptr),
    pub release: unsafe extern "C" fn(Ptr),
    pub free_packet: unsafe extern "C" fn(Ptr),
    pub reserved: [u64; 2],
    pub window: unsafe extern "C" fn(Ptr, *mut Window) -> i32,
}
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Api>() == 120);
// SAFETY: track pointer fields are null in storage. Only returned copies
// borrow immutable byte arrays owned by the source.
unsafe impl Send for Track {}
// SAFETY: as above, and nothing changes through a shared reference.
unsafe impl Sync for Track {}
