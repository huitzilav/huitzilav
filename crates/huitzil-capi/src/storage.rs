// SPDX-License-Identifier: MPL-2.0
//! CAPI-D03. Keep the release obligation attached to storage until delivery.
use super::*;
use std::alloc::{Layout, alloc, dealloc};

#[derive(Clone, Copy)]
pub(super) struct Pool {
    pub host: Option<Allocator>,
    pub padding: usize,
    pub align: usize,
}
pub(super) struct Buffer {
    pub data: *mut u8,
    pub token: Ptr,
    len: usize,
    layout: Layout,
    host: Option<Allocator>,
    pub delivered: bool,
}
// SAFETY: The caller promises exclusive storage and transferable callbacks.
unsafe impl Send for Buffer {}
impl Drop for Buffer {
    fn drop(&mut self) {
        if self.delivered {
            return;
        }
        if let Some(a) = self.host {
            if let Some(f) = a.release {
                f(a.opaque, self.token)
            }
        } else {
            // SAFETY: Only heap buffers use this branch, with their original layout.
            unsafe { dealloc(self.data, self.layout) }
        }
    }
}
impl HostBuffer for Buffer {
    fn bytes(&self) -> &[u8] {
        // SAFETY: Both paths initialize len bytes, owned until drop or transfer.
        unsafe { std::slice::from_raw_parts(self.data, self.len) }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: The host grants exclusive access for this buffer's lifetime.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.len) }
    }
}
impl huitzil_core::Allocator for Pool {
    fn alloc(&mut self, len: usize) -> Result<PacketBuf, AllocError> {
        self.allocate(len, None)
    }
    fn alloc_copy(&mut self, bytes: &[u8]) -> Result<PacketBuf, AllocError> {
        self.allocate(bytes.len(), Some(bytes))
    }
}
impl Pool {
    fn allocate(&self, len: usize, source: Option<&[u8]>) -> Result<PacketBuf, AllocError> {
        let fail = AllocError::OutOfMemory { requested: len };
        let layout = len
            .checked_add(self.padding)
            .and_then(|n| Layout::from_size_align(n.max(1), self.align).ok())
            .ok_or(fail.clone())?;
        let mut token = std::ptr::null_mut();
        let data = if let Some(a) = self.host {
            a.alloc.ok_or(fail.clone())?(a.opaque, len as u64, self.align as u64, &mut token).cast()
        } else {
            // SAFETY: The validated layout has at least one byte.
            unsafe { alloc(layout) }
        };
        if data.is_null() {
            return Err(fail);
        }
        let b = Box::new(Buffer {
            data,
            token,
            len,
            layout,
            host: self.host,
            delivered: false,
        });
        if data.addr() % self.align != 0 {
            return Err(fail);
        }
        // SAFETY: Both backends grant exclusive writable storage for the checked
        // layout, disjoint from the live source. Initialize before exposing slices.
        unsafe {
            if let Some(bytes) = source {
                data.copy_from_nonoverlapping(bytes.as_ptr(), len);
                data.add(len).write_bytes(0, self.padding);
            } else {
                data.write_bytes(0, len + self.padding);
            }
        }
        Ok(PacketBuf::Host(b))
    }
}
impl Pool {
    pub fn recover(&mut self, data: PacketBuf) -> Result<Box<Buffer>, Status> {
        let b = match data {
            PacketBuf::Host(b) => b,
            PacketBuf::Vec(v) => {
                let PacketBuf::Host(b) =
                    huitzil_core::Allocator::alloc_copy(self, &v).map_err(|_| Status::Memory)?
                else {
                    unreachable!()
                };

                b
            }
        };
        let erased: Box<dyn std::any::Any> = b;
        Ok(erased
            .downcast()
            .expect("only this pool supplies host buffers"))
    }
}

#[test]
fn pool_copy_initializes_payload_and_padding() {
    use huitzil_core::Allocator as _;
    extern "C" fn provide(ptr: Ptr, _: u64, _: u64, _: *mut Ptr) -> Ptr {
        ptr
    }
    let mut storage = [0xaa_u8; 8];
    let mut pool = Pool {
        host: Some(Allocator {
            opaque: storage.as_mut_ptr().cast(),
            alloc: Some(provide),
            ..Default::default()
        }),
        padding: 4,
        align: 1,
    };
    let packet = pool.alloc_copy(&[1, 2, 3]).unwrap();
    assert_eq!(packet.as_slice(), [1, 2, 3]);
    drop(packet);
    assert_eq!(storage, [1, 2, 3, 0, 0, 0, 0, 0xaa]);
    pool.host.as_mut().unwrap().opaque = std::ptr::null_mut();
    assert!(pool.alloc_copy(&[1]).is_err());
    pool.host = None;
    assert_eq!(pool.alloc_copy(&[42]).unwrap().as_slice(), [42]);
}
