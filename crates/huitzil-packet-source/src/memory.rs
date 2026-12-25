// SPDX-License-Identifier: MPL-2.0
//! PKS-D02. One allocation, including its own deallocation layout.
use crate::types::{Packet, Ptr};
use huitzil::ffi;
use std::{
    alloc::{Layout, alloc, dealloc},
    ptr,
};

extern "C" fn allocate(_: Ptr, len: u64, align: u64, out: *mut Ptr) -> Ptr {
    let Some(layout) = usize::try_from(len)
        .ok()
        .and_then(|n| n.checked_add(128))
        .and_then(|n| Layout::from_size_align(n, 64).ok())
    else {
        return ptr::null_mut();
    };
    if align != 64 {
        return ptr::null_mut();
    }
    // SAFETY: nonempty layout with aligned private header. The engine initializes
    // the payload and 64 trailing bytes before publication and supplies out.
    unsafe {
        let base = alloc(layout);
        if base.is_null() {
            return ptr::null_mut();
        }
        base.cast::<Layout>().write(layout);
        out.write(base.cast());
        base.add(64).cast()
    }
}
extern "C" fn release(_: Ptr, token: Ptr) {
    if !token.is_null() {
        // SAFETY: unique token from allocate, with header outside the payload.
        unsafe { dealloc(token.cast(), token.cast::<Layout>().read()) }
    }
}
pub fn allocator() -> ffi::Allocator {
    ffi::Allocator {
        struct_size: size_of::<ffi::Allocator>() as _,
        alloc: Some(allocate),
        release: Some(release),
        ..Default::default()
    }
}
pub unsafe extern "C" fn free_packet(token: Ptr) {
    release(ptr::null_mut(), token)
}

pub struct Payload {
    pub packet: Packet,
    pub extra: Vec<u8>,
    pub bytes: u64,
}
// SAFETY: exclusive allocation travels with the queue entry until transfer.
unsafe impl Send for Payload {}
impl Payload {
    pub unsafe fn adopt(p: ffi::Packet) -> Self {
        let mut packet = Packet {
            track: p.track,
            flags: p.flags & 3,
            pts: p.pts,
            dts: p.dts,
            duration: p.duration,
            ..Packet::new()
        };
        let mut bytes = 0;
        if p.size == 0 {
            release(ptr::null_mut(), p.token)
        } else {
            packet.data = p.data.cast();
            packet.size = p.size;
            packet.token = p.token;
            // SAFETY: caller transfers a fresh successful packet from our allocator.
            bytes = unsafe { (*p.token.cast::<Layout>()).size() as u64 };
        }
        Self {
            packet,
            extra: Vec::new(),
            bytes,
        }
    }
    pub fn deliver(mut self, side: &mut Vec<u8>) -> Packet {
        *side = std::mem::take(&mut self.extra);
        if !side.is_empty() {
            self.packet.new_extradata = side.as_ptr();
            self.packet.new_extradata_size = side.len() as _;
        }
        std::mem::take(&mut self.packet)
    }
}
impl Drop for Payload {
    fn drop(&mut self) {
        release(ptr::null_mut(), self.packet.token)
    }
}
