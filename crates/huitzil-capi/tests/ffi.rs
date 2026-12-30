// SPDX-License-Identifier: MPL-2.0
#![cfg(feature = "hls")]
use huitzil::ffi::*;
use std::{ffi::c_void, ptr};

type Ptr = *mut c_void;
static LIST: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n";
static SEG: &[u8] = include_bytes!("../../huitzil-hls/tests/fixtures/ts_vod/seg0.ts");

extern "C" fn open(_: Ptr, request: *const HlsRequest, out: *mut HlsStream) -> i32 {
    // SAFETY: the library supplies a live request and exclusive stream descriptor.
    unsafe {
        let bytes = if (*request).kind == HUITZIL_HLS_PLAYLIST {
            LIST
        } else {
            SEG
        };
        (*out).size = bytes.len() as _;
        (*out).opaque = bytes.as_ptr().cast_mut().cast();
    }
    HUITZIL_OK
}

extern "C" fn read(_: Ptr, stream: Ptr, off: u64, dst: *mut u8, len: u64) -> i64 {
    let bytes = if stream == LIST.as_ptr().cast_mut().cast() {
        LIST
    } else {
        SEG
    };
    let rest = bytes.get(off as usize..).unwrap_or_default();
    let n = rest.len().min(len as usize);
    // SAFETY: the callback destination holds len bytes and cannot alias static input.
    unsafe { ptr::copy_nonoverlapping(rest.as_ptr(), dst, n) }
    n as i64
}
extern "C" fn close(_: Ptr, _: Ptr) {}

#[test]
fn rust_host_hls() {
    let io = HlsIo {
        struct_size: size_of::<HlsIo>() as _,
        open: Some(open),
        read_at: Some(read),
        close: Some(close),
        ..Default::default()
    };
    let mut h = ptr::null_mut();
    let mut p = Packet {
        struct_size: size_of::<Packet>() as _,
        ..Default::default()
    };
    // SAFETY: descriptors live through destroy, callbacks use static storage,
    // and the single owner frees the heap packet before destroying the handle.
    unsafe {
        assert_eq!(huitzil_abi_version(), 65556);
        assert_eq!(
            huitzil_open_hls(c"list".as_ptr(), &io, ptr::null(), ptr::null(), &mut h),
            HUITZIL_OK
        );
        assert_eq!(huitzil_deliver_earlier_subtitles(h, &0, 1), HUITZIL_OK);
        assert_eq!(huitzil_read_packet(h, &mut p), HUITZIL_OK);
        assert!(p.size > 0);
        assert_eq!(huitzil_packet_free(h, &mut p), HUITZIL_OK);
        assert_eq!(huitzil_destroy(h), HUITZIL_OK);
    }
}
