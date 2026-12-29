// SPDX-License-Identifier: MPL-2.0
//! PKS-D05 and PKS-D13. The worker owns the handle exclusively, borrowing its callbacks.
use crate::{
    memory::{self, Payload},
    net::Bridge,
    types as p,
};
use huitzil::ffi::*;
use std::{ffi::CStr, ptr, slice};

fn status(live: bool, code: i32) -> Result<(), i32> {
    Err(match code {
        HUITZIL_OK => return Ok(()),
        HUITZIL_END => p::END,
        HUITZIL_E_NO_MEDIA => p::EMPTY,
        HUITZIL_E_DATA => p::DATA,
        HUITZIL_E_IO => p::NETWORK,
        HUITZIL_E_ABORTED => p::CANCELLED,
        HUITZIL_E_NOT_READY => p::NOT_LISTED,
        HUITZIL_E_BEHIND_WINDOW if live => p::BEHIND_WINDOW,
        HUITZIL_E_NOT_CONTINUATION if live => p::NOT_CONTINUATION,
        HUITZIL_E_BEHIND_WINDOW
        | HUITZIL_E_UNSUPPORTED
        | HUITZIL_E_NOT_CONTINUATION
        | HUITZIL_E_LIMIT => p::UNSUPPORTED,
        HUITZIL_E_NOMEM => p::NOMEM,
        _ => p::INTERNAL,
    })
}
pub struct Engine<'a> {
    handle: *mut Handle,
    live: bool,
    _bridge: &'a Bridge<'a>,
}
impl Drop for Engine<'_> {
    fn drop(&mut self) {
        // SAFETY: sole owner, callbacks still live.
        unsafe {
            huitzil_destroy(self.handle);
        }
    }
}
unsafe fn copy(data: *const u8, n: u64) -> Vec<u8> {
    if n == 0 {
        return vec![];
    }
    // SAFETY: nonempty engine span copied before the next call.
    unsafe { slice::from_raw_parts(data, n as usize).to_vec() }
}
unsafe fn side(data: *const Side, n: u32, kind: u32) -> Vec<u8> {
    if n > 0 {
        // SAFETY: engine owns n entries and their payloads through this lookup.
        unsafe {
            for s in slice::from_raw_parts(data, n as usize) {
                if s.kind == kind {
                    return copy(s.data, s.size);
                }
            }
        }
    }
    vec![]
}
impl<'a> Engine<'a> {
    pub fn open(b: &'a Bridge, uri: &CStr, c: p::Config) -> Result<Self, i32> {
        let config = Config {
            struct_size: size_of::<Config>() as _,
            padding: 64,
            align: 64,
            flags: if c.start_us > 0 {
                HUITZIL_START_HINT | HUITZIL_SEEK_TOLERANCE
            } else {
                0
            },
            start_time_us: c.start_us,
            seek_tolerance_us: c.tolerance_us,
            ..Default::default()
        };
        let live = c.flags & p::LIVE != 0;
        let mut handle = ptr::null_mut();
        // SAFETY: descriptors copied synchronously, bridge borrowed until destroy.
        status(live, unsafe {
            huitzil_open_hls(
                uri.as_ptr(),
                &b.io(c.flags & p::SEPARATE_AUDIO != 0),
                &memory::allocator(),
                &config,
                &mut handle,
            )
        })?;
        let mut engine = Self {
            handle,
            live,
            _bridge: b,
        };
        // PKS-D24. Without a hint such a list opens near its end.
        if !live && c.start_us == 0 {
            let w = engine.window()?;
            if w.dropped != 0 {
                return Err(p::UNSUPPORTED);
            }
            if w.flags & HUITZIL_HLS_ROLLING != 0 {
                engine.seek(engine.info()?.start_us, 0)?;
            }
        }
        Ok(engine)
    }
    pub fn window(&self) -> Result<HlsWindow, i32> {
        let mut w = HlsWindow {
            struct_size: size_of::<HlsWindow>() as _,
            ..Default::default()
        };
        // SAFETY: live handle and initialized descriptor.
        status(self.live, unsafe {
            huitzil_hls_get_window(self.handle, &mut w)
        })?;
        Ok(w)
    }
    pub fn info(&self) -> Result<HlsInfo, i32> {
        let mut i = HlsInfo {
            struct_size: size_of::<HlsInfo>() as _,
            ..Default::default()
        };
        // SAFETY: live handle and initialized descriptor.
        status(self.live, unsafe {
            huitzil_hls_get_info(self.handle, &mut i)
        })?;
        Ok(i)
    }
    pub fn count(&self) -> Result<u32, i32> {
        let mut f = Format {
            struct_size: size_of::<Format>() as _,
            ..Default::default()
        };
        // SAFETY: live handle and initialized descriptor.
        status(self.live, unsafe {
            huitzil_format_info(self.handle, &mut f)
        })?;
        Ok(f.track_count)
    }
    pub fn track(&self, index: u32) -> Result<(Track, Vec<u8>, Vec<u8>), i32> {
        let mut t = Track {
            struct_size: size_of::<Track>() as _,
            ..Default::default()
        };
        // SAFETY: live handle, copy track storage before destroy.
        unsafe {
            status(self.live, huitzil_track_info(self.handle, index, &mut t))?;
            if !matches!(t.kind, HUITZIL_VIDEO | HUITZIL_AUDIO) {
                status(self.live, huitzil_set_track_enabled(self.handle, index, 0))?;
            }
            Ok((
                t,
                copy(t.extradata, t.extradata_size),
                side(t.side_data, t.side_data_count, HUITZIL_DOLBY_VISION),
            ))
        }
    }
    pub fn refresh(&mut self) -> Result<(), i32> {
        // SAFETY: only the worker enters the live handle, with callbacks still borrowed.
        status(self.live, unsafe { huitzil_hls_refresh(self.handle) })
    }
    pub fn read(&mut self) -> Result<Payload, i32> {
        let mut packet = Packet {
            struct_size: size_of::<Packet>() as _,
            ..Default::default()
        };
        // SAFETY: successful read hands over one allocator token. Copy borrowed side data now.
        unsafe {
            status(self.live, huitzil_read_packet(self.handle, &mut packet))?;
            let mut p = Payload::adopt(packet);
            p.extra = side(
                packet.side_data,
                packet.side_data_count,
                HUITZIL_NEW_EXTRADATA,
            );
            Ok(p)
        }
    }
    pub fn seek(&mut self, target: i64, tolerance: u64) -> Result<i64, i32> {
        let mut landed = 0;
        // SAFETY: exclusive worker, writable landing.
        unsafe {
            status(
                self.live,
                huitzil_hls_set_seek_tolerance(self.handle, tolerance),
            )?;
            status(self.live, huitzil_seek(self.handle, target, 0, &mut landed))?;
        }
        Ok(landed)
    }
}
