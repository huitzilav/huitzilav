// SPDX-License-Identifier: MPL-2.0
//! PKS-D04. Only interrupt can race the worker.
use crate::types::*;
use huitzil::ffi::*;
use std::{
    cell::Cell,
    ffi::{CStr, CString},
    ptr,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    time::Instant,
};

pub struct Host {
    net: Net,
    pub abort: AtomicBool,
}
// SAFETY: create requires transferable callbacks and context through released.
unsafe impl Send for Host {}
// SAFETY: only the host's thread-safe interrupt races worker callbacks.
unsafe impl Sync for Host {}
impl Host {
    pub unsafe fn new(net: Net) -> Result<Self, i32> {
        if net.open.is_none()
            || net.close.is_none()
            || net.final_uri.is_none()
            || net.read.is_none()
            || net.interrupt.is_none()
            || net.released.is_none()
        {
            return Err(ARG);
        }
        Ok(Self {
            net,
            abort: false.into(),
        })
    }
    pub fn interrupt(&self, on: bool) {
        self.abort.store(on, SeqCst);
        // SAFETY: serialized under source lock until shutdown.
        unsafe { self.net.interrupt.unwrap()(self.net.ctx, on.into()) }
    }
    pub fn released(&self) {
        // SAFETY: worker has destroyed all streams and excluded further interrupts.
        unsafe { self.net.released.unwrap()(self.net.ctx) }
    }
}
struct Prepared {
    uri: CString,
    offset: u64,
    len: u64,
    result: Result<Ptr, i32>,
}
pub struct Bridge<'a> {
    host: &'a Host,
    init: Cell<Option<Ptr>>,
    prepared: Cell<Option<Prepared>>,
    pub last_list: Cell<Instant>,
    pub error: Cell<i64>,
    pub panic: Cell<bool>,
}
impl<'a> Bridge<'a> {
    pub fn new(host: &'a Host) -> Self {
        Self {
            host,
            init: Cell::default(),
            prepared: Cell::default(),
            last_list: Cell::new(Instant::now()),
            error: Cell::default(),
            panic: Cell::default(),
        }
    }
    pub fn io(&self) -> HlsIo {
        HlsIo {
            struct_size: size_of::<HlsIo>() as _,
            opaque: ptr::from_ref(self).cast_mut().cast(),
            open: Some(open),
            read_at: Some(read),
            close: Some(close),
            upcoming: Some(upcoming),
            abort: Some(abort),
            ..Default::default()
        }
    }
    fn start(&self, r: &HlsRequest) -> Result<Ptr, i32> {
        let request = Request {
            kind: r.kind,
            uri: r.uri,
            offset: r.offset,
            len: r.len,
            sequence: r.sequence,
            ..Request::new()
        };
        let mut stream = ptr::null_mut();
        let n = self.host.net;
        // SAFETY: synchronous request, URI lives through callback, output is exclusive.
        let code = unsafe { n.open.unwrap()(n.ctx, &request, &mut stream) };
        if code == 0 { Ok(stream) } else { Err(code) }
    }
    fn finish(&self, stream: Ptr) {
        let n = self.host.net;
        // SAFETY: each successful open is either adopted or discarded exactly once.
        unsafe { n.close.unwrap()(n.ctx, stream) }
    }
    pub fn discard(&self) {
        if let Some(Prepared {
            result: Ok(stream), ..
        }) = self.prepared.take()
        {
            self.finish(stream)
        }
    }
    fn acquire(&self, r: &HlsRequest) -> Result<Ptr, i32> {
        if r.kind == HUITZIL_HLS_PLAYLIST {
            self.last_list.set(Instant::now())
        }
        if r.kind == HUITZIL_HLS_MEDIA
            && let Some(p) = self.prepared.take()
        {
            // SAFETY: engine request contains a terminated string until return.
            if p.offset == r.offset
                && p.len == r.len
                && p.uri.as_c_str() == unsafe { CStr::from_ptr(r.uri) }
            {
                return p.result;
            }
            if let Ok(s) = p.result {
                self.finish(s)
            }
        }
        self.start(r)
    }
}
impl Drop for Bridge<'_> {
    fn drop(&mut self) {
        self.discard()
    }
}

fn callback<T>(ctx: Ptr, fallback: T, f: impl FnOnce(&Bridge) -> T) -> T {
    // SAFETY: engine wrapper borrows the stationary bridge through destroy.
    let b = unsafe { &*ctx.cast::<Bridge>() };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(b))).unwrap_or_else(|_| {
        b.panic.set(true);
        fallback
    })
}
extern "C" fn abort(ctx: Ptr) -> i32 {
    callback(ctx, 1, |b| {
        (b.panic.get() || b.host.abort.load(SeqCst)).into()
    })
}
extern "C" fn open(ctx: Ptr, r: *const HlsRequest, out: *mut HlsStream) -> i32 {
    callback(ctx, -1, |b| {
        // SAFETY: engine provides valid input and exclusive output.
        let (r, out) = unsafe { (&*r, &mut *out) };
        match b.acquire(r) {
            Err(e) => {
                b.error.set(e.into());
                -1
            }
            Ok(s) => {
                out.opaque = s;
                out.size = u64::MAX;
                if r.kind == HUITZIL_HLS_INIT {
                    b.init.set(Some(s))
                }
                if r.kind == HUITZIL_HLS_PLAYLIST {
                    let n = b.host.net;
                    // SAFETY: successful list stream, address valid through close.
                    out.uri = unsafe { n.final_uri.unwrap()(n.ctx, s) };
                }
                0
            }
        }
    })
}
extern "C" fn read(ctx: Ptr, s: Ptr, _: u64, dst: *mut u8, len: u64) -> i64 {
    callback(ctx, -1, |b| {
        if b.init.get() == Some(s) {
            b.init.set(None)
        }
        let n = b.host.net;
        // SAFETY: engine supplies a live forward stream and len writable bytes.
        let count = unsafe { n.read.unwrap()(n.ctx, s, dst, len) };
        if count < 0 {
            b.error.set(count)
        }
        count
    })
}
extern "C" fn close(ctx: Ptr, s: Ptr) {
    callback(ctx, (), |b| {
        if b.init.get() == Some(s) {
            b.init.set(None)
        }
        b.finish(s)
    })
}
extern "C" fn upcoming(ctx: Ptr, r: *const HlsRequest) {
    callback(ctx, (), |b| {
        if b.init.get().is_none() {
            return;
        }
        b.discard();
        // SAFETY: request and terminated URI valid throughout hint.
        let (r, uri) = unsafe { (&*r, CStr::from_ptr((*r).uri).to_owned()) };
        let result = b.start(r);
        if result == Err(-1) {
            return;
        }
        b.prepared.set(Some(Prepared {
            uri,
            offset: r.offset,
            len: r.len,
            result,
        }))
    })
}
