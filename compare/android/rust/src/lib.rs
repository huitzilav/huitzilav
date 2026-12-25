// SPDX-License-Identifier: MPL-2.0
//! Local measurement only: the engine's two HTTP readers as C functions, next to its C interface.
pub use huitzil::*;
use huitzil_core::{ByteSource, HintPriority, TransportHint};
use huitzil_transport_http::{HttpClient, HttpClientConfig, HttpConfig, HttpSource, Mode, SharedReader};
use std::{ffi::{CStr, c_char}, sync::OnceLock};

/// One client per process, as in an app: connections can be reused.
fn client() -> &'static HttpClient {
    static C: OnceLock<HttpClient> = OnceLock::new();
    C.get_or_init(|| HttpClient::new(&HttpClientConfig::default()).unwrap())
}
pub enum Reader { Hinted(HttpSource), Shared(SharedReader) }

/// own != 0: `SharedReader` with its own connections, else `HttpSource`, which takes the demuxer's hints.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mb_http_open(url: *const c_char, own: i32, buffer_mib: u32, size: *mut u64) -> *mut Reader {
    let url = unsafe { CStr::from_ptr(url) }.to_str().unwrap();
    let mut c = HttpConfig::new(url);
    c.stream_buffer = buffer_mib << 20;
    let r = if own != 0 {
        c.own_connections = true;
        c.cache_blocks = 16;
        let r = SharedReader::new(client(), c);
        match r.open() { Ok(n) => unsafe { *size = n }, Err(_) => return std::ptr::null_mut() }
        Reader::Shared(r)
    } else {
        let Ok(r) = HttpSource::open_with_client(client(), c, Mode::Auto) else { return std::ptr::null_mut() };
        unsafe { *size = r.size().unwrap_or(u64::MAX) }
        Reader::Hinted(r)
    };
    Box::into_raw(Box::new(r))
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mb_http_read(r: *mut Reader, at: u64, buf: *mut u8, n: u64) -> i64 {
    let b = unsafe { std::slice::from_raw_parts_mut(buf, n as usize) };
    match unsafe { &mut *r } {
        Reader::Hinted(r) => r.read_at(at, b).map_or(-1, |n| n as i64),
        Reader::Shared(r) => r.read_at(at, b).map_or(-1, |n| n as i64),
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mb_http_hint(r: *mut Reader, kind: u32, offset: u64, len: u64, priority: u32) {
    let Reader::Hinted(r) = (unsafe { &mut *r }) else { return };
    r.hint(match kind {
        1 => TransportHint::WillRead { offset, len, priority: if priority == 1 { HintPriority::Now } else { HintPriority::Soon } },
        2 => TransportHint::IndexAt { offset, len },
        3 => TransportHint::SeekTarget { offset, len },
        _ => TransportHint::Sequential,
    });
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mb_http_close(r: *mut Reader) {
    let r = unsafe { Box::from_raw(r) };
    if let Reader::Shared(s) = &*r { s.close(); }
}
