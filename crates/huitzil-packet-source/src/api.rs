// SPDX-License-Identifier: MPL-2.0
//! PKS-D01. Validate prefixes before borrowing full descriptors.
use crate::{
    memory,
    net::Host,
    source::{Shared, Source},
    types::*,
};
use std::{
    ffi::{CStr, c_char},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::Arc,
};

fn guard(f: impl FnOnce() -> Result<(), i32>) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => OK,
        Ok(Err(code)) => code,
        Err(_) => INTERNAL,
    }
}
unsafe fn check<T>(p: *const T) -> Result<(), i32> {
    // SAFETY: callers supply at least the initialized size prefix.
    if p.is_null() || unsafe { p.cast::<u32>().read() } < size_of::<T>() as u32 {
        Err(ARG)
    } else {
        Ok(())
    }
}
unsafe extern "C" fn create(
    uri: *const c_char,
    n: *const Net,
    c: *const Config,
    out: *mut Ptr,
) -> i32 {
    guard(|| {
        if uri.is_null() || out.is_null() {
            return Err(ARG);
        }
        // SAFETY: terminated input and initialized descriptors after prefix checks.
        let (uri, host, config) = unsafe {
            check(n)?;
            check(c)?;
            (CStr::from_ptr(uri), Host::new(*n)?, *c)
        };
        if uri.is_empty() || uri.to_str().is_err() || config.start_us < 0 {
            return Err(ARG);
        }
        let source = Source::spawn(host, config, uri.to_owned())?;
        // SAFETY: exclusive output receives one strong reference.
        unsafe { out.write(Arc::into_raw(source).cast_mut().cast()) }
        Ok(())
    })
}
fn with(p: Ptr, f: impl FnOnce(&Shared) -> Result<(), i32>) -> i32 {
    guard(|| {
        // SAFETY: private helper called with a reference held across the call.
        let source = unsafe { p.cast::<Source>().as_ref() }.ok_or(ARG)?;
        f(&source.0)
    })
}
fn output<T>(p: Ptr, out: *mut T, f: impl FnOnce(&Shared) -> Result<T, i32>) -> i32 {
    with(p, |s| {
        // SAFETY: caller owns writable output with initialized prefix.
        unsafe {
            check(out)?;
            out.write(f(s)?)
        }
        Ok(())
    })
}
unsafe extern "C" fn wait_open(p: Ptr, out: *mut Info) -> i32 {
    output(p, out, Shared::wait_open)
}
unsafe extern "C" fn track(p: Ptr, i: u32, out: *mut Track) -> i32 {
    output(p, out, |s| s.track(i))
}
unsafe extern "C" fn read(p: Ptr, out: *mut Packet) -> i32 {
    output(p, out, Shared::read)
}
unsafe extern "C" fn state(p: Ptr, out: *mut State) {
    output(p, out, |s| Ok(s.state()));
}
unsafe extern "C" fn seek(p: Ptr, t: i64, tol: u64, out: *mut i64) -> i32 {
    with(p, |s| {
        if out.is_null() {
            return Err(ARG);
        }
        // SAFETY: caller provides one writable landing slot.
        unsafe { out.write(s.seek(t, tol)?) }
        Ok(())
    })
}
unsafe extern "C" fn cancel(p: Ptr) {
    with(p, |s| {
        s.cancel();
        Ok(())
    });
}
unsafe extern "C" fn interrupt_read(p: Ptr, on: i32) {
    with(p, |s| {
        s.interrupt_read(on != 0);
        Ok(())
    });
}
unsafe extern "C" fn retain(p: Ptr) {
    if !p.is_null() {
        // SAFETY: caller holds an existing reference from create or retain.
        unsafe { Arc::increment_strong_count(p.cast::<Source>()) }
    }
}
unsafe extern "C" fn release(p: Ptr) {
    guard(|| {
        if !p.is_null() {
            // SAFETY: consumes exactly one caller reference.
            unsafe { Arc::decrement_strong_count(p.cast::<Source>()) }
        }
        Ok(())
    });
}
static API: Api = Api {
    struct_size: size_of::<Api>() as _,
    version: 1,
    create,
    wait_open,
    track,
    read,
    seek,
    state,
    interrupt_read,
    cancel,
    retain,
    release,
    free_packet: memory::free_packet,
    reserved: [0; 2],
};
// SAFETY: unique exported table lookup, immutable for library lifetime.
#[unsafe(no_mangle)]
pub extern "C" fn huitzil_packet_source_get_api(version: u32) -> *const Api {
    if version == 1 { &API } else { ptr::null() }
}
