// SPDX-License-Identifier: MPL-2.0
//! Conversion of sound for an output. It needs no decoder and no demuxer of the library.
use super::*;
use huitzil_audio_convert as convert;
use huitzil_audio_convert::{AudioFormat, Block};

/// Opaque C handle. Only pass pointers returned by `huitzil_converter_open`.
pub struct Converter {
    inner: convert::Converter,
    channels: u32,
    /// Used again for every call.
    samples: Vec<f32>,
    poisoned: bool,
}

impl From<convert::Error> for Status {
    fn from(e: convert::Error) -> Self {
        match e {
            convert::Error::Unsupported => Self::Unsupported,
            convert::Error::Mismatch => Self::Arg,
            convert::Error::Allocation => Self::Memory,
        }
    }
}

fn format(sample_rate: u32, channels: u32, layout: u32) -> Result<AudioFormat, Status> {
    Ok(AudioFormat {
        sample_rate,
        channels: channels.try_into().map_err(|_| Status::Unsupported)?,
        layout,
    })
}

/// CAPI-D52. So many samples of the host, in place.
fn slice<'a, T>(p: *const c_void, count: u64) -> Result<&'a [T], Status> {
    if count == 0 {
        return Ok(&[]);
    }
    let p = p.cast::<T>();
    check(p)?;
    let size = count.checked_mul(size_of::<T>() as u64);
    if !size.is_some_and(|n| fits_slice(p.addr(), n)) {
        return Err(Status::Arg);
    }
    // SAFETY: the host supplies count readable samples for this call, their size fits a Rust slice, and `block` only
    // asks for numbers, which can have any bits.
    Ok(unsafe { std::slice::from_raw_parts(p, count as usize) })
}
fn block<'a>(form: u32, p: *const c_void, count: u64) -> Result<Block<'a>, Status> {
    Ok(match form {
        1 => Block::U8(slice(p, count)?),
        2 => Block::S16(slice(p, count)?),
        3 => Block::S32(slice(p, count)?),
        4 => Block::F32(slice(p, count)?),
        5 => Block::F64(slice(p, count)?),
        _ => return Err(Status::Unsupported),
    })
}

// CAPI-D05, for this kind of handle.
fn call(h: *mut Converter, f: impl FnOnce(&mut Converter) -> Call) -> i32 {
    guard(|| {
        check(h)?;
        // SAFETY: the host passes a live handle and serializes its calls.
        let h = unsafe { &mut *h };
        if h.poisoned {
            return Err(Status::Internal);
        }
        h.poisoned = true;
        let result = f(h);
        h.poisoned = false;
        result
    })
}
/// CAPI-D52. The samples of the call before are gone, whatever happens.
fn clear(out: *mut Converted) -> Result<(), Status> {
    descriptor(out)?;
    // SAFETY: the descriptor is checked and the host grants exclusive access.
    unsafe {
        ptr::addr_of_mut!((*out).data).write(ptr::null());
        ptr::addr_of_mut!((*out).frames).write(0);
    }
    Ok(())
}
fn give(h: &Converter, done: convert::Converted, out: *mut Converted) -> Call {
    write(
        out,
        Converted {
            struct_size: size_of::<Converted>() as _,
            channels: h.channels,
            data: if h.samples.is_empty() {
                ptr::null()
            } else {
                h.samples.as_ptr()
            },
            frames: done.frames as _,
            early_ns: done.early.as_nanos().try_into().unwrap_or(u64::MAX),
            ..Default::default()
        },
    );
    Ok(Status::Ok)
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_converter_open(
    config: *const ConvertConfig,
    out: *mut *mut Converter,
) -> i32 {
    guard(|| {
        check(out)?;
        let c = input(config)?;
        if c.flags > 1 {
            return Err(Status::Arg);
        }
        let settings = convert::Settings {
            bass: c.bass,
            may_exceed: c.flags & 1 != 0,
        };
        let to = format(c.sample_rate, c.channels, c.layout)?;
        let inner = convert::Converter::with_settings(to, settings)?;
        write(
            out,
            Box::into_raw(Box::new(Converter {
                inner,
                channels: c.channels,
                samples: Vec::new(),
                poisoned: false,
            })),
        );
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_converter_run(
    h: *mut Converter,
    sound: *const RawSamples,
    out: *mut Converted,
) -> i32 {
    call(h, |h| {
        clear(out)?;
        let s = input(sound)?;
        let from = format(s.sample_rate, s.channels, s.layout)?;
        let done = if s.planes.is_null() {
            let count = s.frames.checked_mul(s.channels.into()).ok_or(Status::Arg)?;
            let sound = convert::Input::Interleaved(block(s.form, s.data, count)?);
            h.inner.convert(from, sound, &mut h.samples)?
        } else {
            let mut planes = [Block::U8(&[]); 8];
            let planes = planes
                .get_mut(..s.channels as usize)
                .ok_or(Status::Unsupported)?;
            check(s.planes)?;
            for (i, plane) in planes.iter_mut().enumerate() {
                // SAFETY: the host supplies one pointer per channel.
                *plane = block(s.form, unsafe { s.planes.add(i).read() }, s.frames)?;
            }
            let sound = convert::Input::Planar(planes);
            h.inner.convert(from, sound, &mut h.samples)?
        };
        give(h, done, out)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_converter_finish(h: *mut Converter, out: *mut Converted) -> i32 {
    call(h, |h| {
        clear(out)?;
        let done = h.inner.finish(&mut h.samples)?;
        give(h, done, out)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_converter_set_matrix(
    h: *mut Converter,
    from: *const RawSamples,
    factors: *const f32,
    count: u64,
) -> i32 {
    call(h, |h| {
        let s = input(from)?;
        let from = format(s.sample_rate, s.channels, s.layout)?;
        h.inner.set_matrix(from, slice(factors.cast(), count)?)?;
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_converter_reset(h: *mut Converter) -> i32 {
    call(h, |h| {
        h.inner.reset();
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_converter_destroy(h: *mut Converter) -> i32 {
    guard(|| {
        if !h.is_null() {
            check(h)?;
            // SAFETY: the host gives up the unique live pointer returned by huitzil_converter_open exactly once.
            drop(unsafe { Box::from_raw(h) })
        }
        Ok(Status::Ok)
    })
}
