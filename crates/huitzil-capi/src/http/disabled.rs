// SPDX-License-Identifier: MPL-2.0
use super::*;
pub enum Client {}
pub enum Http {}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_open(_: *const ClientConfig, _: *mut *mut Client) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_network_changed(_: *mut Client) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_destroy(_: *mut Client) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_start(
    _: *mut Client,
    _: *const HttpRequest,
    _: *mut *mut Http,
) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_wait(_: *mut Http, _: u32) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_set_headers(_: *mut Http, _: *const Header, _: u64) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_set_buffer(_: *mut Http, _: u64) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_get_info(_: *mut Http, _: *mut HttpInfo) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_close(_: *mut Http) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_destroy(_: *mut Http) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_open_http(
    _: *mut Http,
    _: *const Allocator,
    _: *const Config,
    _: *mut *mut Handle,
) -> i32 {
    Status::Unsupported as i32
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_read_at(_: Ptr, _: u64, _: *mut u8, _: u64) -> i64 {
    Status::Unsupported as i64
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_resident(_: Ptr, _: u64, _: u64) -> i32 {
    0
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_hint(_: Ptr, _: *const Hint) {}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_save(
    _: *mut Client,
    _: *mut u8,
    _: u64,
    needed: *mut u64,
) -> i32 {
    guard(|| {
        if check(needed).is_ok() {
            write(needed, 0)
        }
        Err(Status::Unsupported)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_restore(_: *mut Client, _: *const u8, _: u64) -> i32 {
    Status::Unsupported as i32
}
