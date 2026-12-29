// SPDX-License-Identifier: MPL-2.0
use super::support::*;
use crate::types as p;
use huitzil::ffi::*;
use std::{
    ffi::{CStr, c_void},
    ptr, slice,
};

type Raw = *mut c_void;
extern "C" fn open(ctx: Raw, r: *const HlsRequest, out: *mut HlsStream) -> i32 {
    // SAFETY: fixture map and its values stay fixed through destroy.
    unsafe {
        let files = &(*ctx.cast::<Script>()).files;
        let key = CStr::from_ptr((*r).uri)
            .to_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        let bytes = &files[key];
        let start = (*r).offset as usize;
        let end = if (*r).len == u64::MAX {
            bytes.len()
        } else {
            start + (*r).len as usize
        };
        (*out).opaque = Box::into_raw(Box::new(&bytes[start..end])).cast()
    }
    0
}
extern "C" fn read(_: Raw, s: Raw, off: u64, dst: *mut u8, len: u64) -> i64 {
    // SAFETY: fixture outlives handle, destination has len bytes.
    unsafe {
        let bytes = *s.cast::<&[u8]>();
        let bytes = bytes.get(off as usize..).unwrap_or_default();
        let n = bytes.len().min(len as usize);
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n);
        n as _
    }
}
extern "C" fn close(_: Raw, s: Raw) {
    // SAFETY: each open boxes one borrowed fixture range until close.
    unsafe { drop(Box::from_raw(s.cast::<&[u8]>())) }
}
fn compare(script: Script, config: p::Config) {
    compare_seeks(script, config, &[]);
}
pub(super) fn compare_seeks(script: Script, config: p::Config, seeks: &[i64]) {
    let session = Session::new(
        Script {
            files: script.files.clone(),
            short: 317,
            ..Script::default()
        },
        config,
    );
    let info = session.info().unwrap();
    let io = HlsIo {
        struct_size: size_of::<HlsIo>() as _,
        flags: if config.flags & p::SEPARATE_AUDIO != 0 {
            HUITZIL_HLS_SEPARATE_AUDIO
        } else {
            0
        },
        opaque: ptr::from_ref(&script).cast_mut().cast(),
        open: Some(open),
        read_at: Some(read),
        close: Some(close),
        ..Default::default()
    };
    let cfg = Config {
        struct_size: size_of::<Config>() as _,
        flags: if config.start_us > 0 {
            HUITZIL_START_HINT | HUITZIL_SEEK_TOLERANCE
        } else {
            0
        },
        start_time_us: config.start_us,
        seek_tolerance_us: config.tolerance_us,
        ..Default::default()
    };
    let mut h = ptr::null_mut();
    // SAFETY: single owner, descriptors initialized, immutable fixtures outlive handle.
    unsafe {
        assert_eq!(
            huitzil_open_hls(c"index.m3u8".as_ptr(), &io, ptr::null(), &cfg, &mut h),
            0
        );
        let mut i = HlsInfo {
            struct_size: size_of::<HlsInfo>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_hls_get_info(h, &mut i), 0);
        assert_eq!(info.list_position_us, info.landed_us - i.start_us);
        let rolling = config.flags & p::LIVE != 0;
        assert_eq!(
            info.duration_us,
            if rolling { i64::MIN } else { i.listed_us }
        );
        if config.start_us > 0 {
            let mut l = 0;
            assert_eq!(huitzil_seek(h, i.start_us + config.start_us, 0, &mut l), 0);
            assert_eq!(l, info.landed_us)
        }
        let mut tracks = vec![];
        for n in 0..info.track_count {
            let mut t = Track {
                struct_size: size_of::<Track>() as _,
                ..Default::default()
            };
            assert_eq!(huitzil_track_info(h, n, &mut t), 0);
            let a = session.track(n);
            assert_eq!(
                a.codec,
                if t.codec == HUITZIL_CODEC_AAC {
                    16
                } else {
                    t.codec
                }
            );
            macro_rules! same{($($f:ident),*)=>{$(assert_eq!(a.$f,t.$f);)*}}
            same!(
                kind,
                tb_num,
                tb_den,
                width,
                height,
                fps_num,
                fps_den,
                sar_num,
                sar_den,
                field_order,
                rotation,
                primaries,
                transfer,
                matrix,
                full_range,
                mastering_xy,
                max_luminance,
                min_luminance,
                max_cll,
                max_fall,
                sample_rate,
                channels,
                extradata_size
            );
            assert_eq!(a.valid, t.valid & 4095);
            if t.extradata_size == 0 {
                assert_eq!(t.codec, HUITZIL_CODEC_AAC);
                assert_eq!(a.packaging, 16);
                assert!(a.extradata.is_null());
            } else {
                assert_eq!(a.packaging, t.bitstream);
                assert_eq!(
                    slice::from_raw_parts(a.extradata, a.extradata_size as _),
                    slice::from_raw_parts(t.extradata, t.extradata_size as _)
                );
            }
            tracks.push(a)
        }
        let mut landing = info.landed_us;
        for seek in std::iter::once(None).chain(seeks.iter().copied().map(Some)) {
            if let Some(offset) = seek {
                let target = i.start_us + offset;
                assert_eq!(huitzil_seek(h, target, 0, &mut landing), 0);
                assert_eq!(session.seek(target, 0), Ok(landing));
            }
            compare_packets(h, &session, &tracks, landing, seek.is_none(), rolling);
        }
        assert_eq!(huitzil_destroy(h), 0)
    }
}
unsafe fn compare_packets(
    h: *mut Handle,
    session: &Session,
    tracks: &[p::Track],
    landing: i64,
    opening: bool,
    rolling: bool,
) {
    let end = if rolling {
        HUITZIL_E_NOT_READY
    } else {
        HUITZIL_END
    };
    // SAFETY: caller owns the handle, each successful packet lives until its matching free.
    unsafe {
        let mut starts = [None; 2];
        loop {
            let mut packet = Packet {
                struct_size: size_of::<Packet>() as _,
                ..Default::default()
            };
            let code = huitzil_read_packet(h, &mut packet);
            if code == end {
                break;
            }
            assert_eq!(code, 0);
            let n = packet.track as usize;
            let t = tracks[n];
            let us = |x: i64| x * t.tb_num as i64 * 1_000_000 / t.tb_den as i64;
            if !(t.kind == 2 && us(packet.pts + packet.duration) <= landing) {
                if starts[n].is_none() {
                    if opening && t.start != i64::MIN {
                        assert_eq!(t.start, packet.pts);
                    }
                    if t.kind == 1 {
                        assert_eq!(us(packet.pts), landing)
                    }
                    starts[n] = Some(packet.pts);
                }
                let a = sample(session.read().unwrap());
                assert_eq!(
                    (a.0, a.1, a.2, a.3, a.4),
                    (
                        packet.track,
                        packet.flags,
                        packet.pts,
                        packet.dts,
                        packet.duration
                    )
                );
                assert_eq!(
                    a.5,
                    slice::from_raw_parts(packet.data.cast::<u8>(), packet.size as _)
                );
            }
            assert_eq!(huitzil_packet_free(h, &mut packet), 0)
        }
        assert_eq!(
            session.read().err(),
            Some(if rolling { p::STALLED } else { p::END })
        );
    }
}
#[test]
fn packets_and_resume() {
    for start_us in [0, 500_000, 2_500_000, 4_500_000] {
        for tolerance_us in [0, 1_000_000] {
            let c = p::Config {
                start_us,
                tolerance_us,
                ..p::Config::new()
            };
            compare(Script::vod("fmp4"), c);
            compare(Script::vod("ts"), c)
        }
    }
}
#[test]
fn ts_aac_configuration() {
    let s = Session::new(Script::vod("ts"), p::Config::new());
    s.info().unwrap();
    let t = s.track(1);
    assert_eq!((t.codec, t.packaging, t.extradata_size), (16, 16, 0));
    assert!(t.extradata.is_null());
    let (packets, end) = s.drain();
    assert_eq!(end, p::END);
    let mut count = 0;
    for packet in packets.iter().filter(|p| p.0 == 1) {
        count += 1;
        assert_eq!(packet.5[0], 0xff);
        assert_eq!(packet.5[1] & 0xf6, 0xf0);
    }
    assert!(count > 0)
}

use std::cell::Cell;
thread_local! {static ABORT:Cell<bool>=const{Cell::new(false)};static ARM:Cell<bool>=const{Cell::new(false)};}
extern "C" fn abort(_: Raw) -> i32 {
    ABORT.get().into()
}
extern "C" fn cut(ctx: Raw, s: Raw, off: u64, dst: *mut u8, len: u64) -> i64 {
    // SAFETY: context is the immutable fixture map passed to open.
    let segment = unsafe { &(&*ctx.cast::<Script>()).files["seg1.m4s"] };
    // SAFETY: open stores the borrowed range until close.
    if std::ptr::eq(segment.as_slice(), unsafe { *s.cast::<&[u8]>() })
        && off >= segment.len() as u64 / 2
        && ARM.replace(false)
    {
        ABORT.set(true);
        return -1;
    }
    read(ctx, s, off, dst, len.min(1024))
}
fn timestamps(interrupt: bool) -> Vec<(u32, i64)> {
    let mut script = Script::vod("fmp4");
    let list = script.growing(3);
    script.files.insert("index.m3u8".into(), list);
    let io = HlsIo {
        struct_size: size_of::<HlsIo>() as _,
        opaque: ptr::from_ref(&script).cast_mut().cast(),
        open: Some(open),
        read_at: Some(cut),
        close: Some(close),
        abort: Some(abort),
        ..Default::default()
    };
    let mut h = ptr::null_mut();
    let mut times = vec![];
    ARM.set(interrupt);
    // SAFETY: fixture and callbacks live through destroy. Each successful packet is freed once.
    unsafe {
        assert_eq!(
            huitzil_open_hls(
                c"index.m3u8".as_ptr(),
                &io,
                ptr::null(),
                ptr::null(),
                &mut h
            ),
            0
        );
        loop {
            let mut p = Packet {
                struct_size: size_of::<Packet>() as _,
                ..Default::default()
            };
            match huitzil_read_packet(h, &mut p) {
                HUITZIL_OK => {
                    times.push((p.track, p.pts));
                    assert_eq!(huitzil_packet_free(h, &mut p), 0)
                }
                HUITZIL_E_ABORTED => {
                    assert!(ABORT.replace(false));
                    let mut l = 0;
                    assert_eq!(huitzil_seek(h, 20_000_000, 0, &mut l), HUITZIL_E_NOT_READY)
                }
                HUITZIL_E_NOT_READY => break,
                code => panic!("unexpected status {code}"),
            }
        }
        assert_eq!(huitzil_destroy(h), 0);
    }
    times
}
#[test]
fn engine_interruption() {
    let expected = timestamps(false);
    let actual = timestamps(true);
    assert_eq!(actual.len(), expected.len());
    assert_eq!(actual, expected)
}
