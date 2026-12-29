// SPDX-License-Identifier: MPL-2.0
//! PKS-D02. One allocation, including its own deallocation layout.
use crate::types::{Packet, Ptr};
#[cfg(feature = "hls")]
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
#[cfg(feature = "hls")]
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

#[cfg(feature = "hls")]
pub struct Payload {
    pub packet: Packet,
    pub extra: Vec<u8>,
    pub bytes: u64,
}
// SAFETY: exclusive allocation travels with the queue entry until transfer.
#[cfg(feature = "hls")]
unsafe impl Send for Payload {}
#[cfg(feature = "hls")]
impl Payload {
    pub unsafe fn adopt(p: ffi::Packet) -> Self {
        let mut packet = Packet {
            track: p.track,
            flags: p.flags & 3,
            trim_start: p.trim_start,
            trim_end: p.trim_end,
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
#[cfg(feature = "hls")]
impl Drop for Payload {
    fn drop(&mut self) {
        release(ptr::null_mut(), self.packet.token)
    }
}

use huitzil_core::{AllocError, Allocator, HostBuffer, PacketBuf};

pub struct Aligned;
struct Storage(Packet);
// SAFETY: owns the allocation exclusively and has no borrowed side data.
unsafe impl Send for Storage {}
impl Drop for Storage {
    fn drop(&mut self) {
        release(ptr::null_mut(), self.0.token)
    }
}
impl HostBuffer for Storage {
    fn bytes(&self) -> &[u8] {
        // SAFETY: allocate returned initialized, live storage owned by self.
        unsafe { std::slice::from_raw_parts(self.0.data, self.0.size as usize) }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the exclusive borrow covers the whole writable payload.
        unsafe { std::slice::from_raw_parts_mut(self.0.data, self.0.size as usize) }
    }
}
impl Aligned {
    fn filled(size: usize, source: Option<&[u8]>) -> Result<PacketBuf, AllocError> {
        let mut p = Packet::new();
        p.size = size as _;
        p.data = allocate(ptr::null_mut(), p.size, 64, &mut p.token).cast();
        if p.data.is_null() {
            return Err(AllocError::OutOfMemory { requested: size });
        }
        // SAFETY: allocate reserves size + 64 bytes beyond the header, apart from the live source.
        unsafe {
            if let Some(bytes) = source {
                p.data.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                p.data.add(size).write_bytes(0, 64);
            } else {
                p.data.write_bytes(0, size + 64);
            }
        }
        Ok(PacketBuf::Host(Box::new(Storage(p))))
    }
}
impl Allocator for Aligned {
    fn alloc(&mut self, size: usize) -> Result<PacketBuf, AllocError> {
        Self::filled(size, None)
    }
    fn alloc_copy(&mut self, bytes: &[u8]) -> Result<PacketBuf, AllocError> {
        Self::filled(bytes.len(), Some(bytes))
    }
}
pub fn transfer(data: PacketBuf) -> Result<Packet, i32> {
    if data.is_empty() {
        return Ok(Packet::new());
    }
    let PacketBuf::Host(b) = data else {
        return Err(crate::types::INTERNAL);
    };
    let b: Box<dyn std::any::Any> = b;
    let mut storage = b
        .downcast::<Storage>()
        .map_err(|_| crate::types::INTERNAL)?;
    Ok(std::mem::take(&mut storage.0))
}
