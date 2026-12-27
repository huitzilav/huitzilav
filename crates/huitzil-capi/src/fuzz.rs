// SPDX-License-Identifier: MPL-2.0
use super::*;

fn touch(entries: *const Side, count: u32) {
    for i in 0..count {
        // SAFETY: called with a live track or packet list before the next read.
        let e = unsafe { &*entries.add(i as usize) };
        if e.size != 0 {
            // SAFETY: a nonempty descriptor points to size initialized bytes.
            let bytes = unsafe { std::slice::from_raw_parts(e.data, e.size as usize) };
            for &byte in bytes {
                std::hint::black_box(byte);
            }
        }
    }
}

/// Exercise the C boundary using a fresh controlled source for each reopen, on request with sound decoders.
pub fn exercise<S: ByteSource>(
    source: impl Fn() -> S,
    opened: impl FnOnce(),
    targets: impl Iterator<Item = i64>,
    start_hint: Option<i64>,
    seek_first: bool,
    interrupt: bool,
    sound: bool,
) {
    extern "C" fn read<S: ByteSource>(opaque: Ptr, off: u64, p: *mut u8, n: u64) -> i64 {
        // SAFETY: exercise holds each source through destroy. The callback
        // runs synchronously with exclusive access to it and the output slice.
        let (s, b) = unsafe {
            (
                &mut *opaque.cast::<S>(),
                std::slice::from_raw_parts_mut(p, n as usize),
            )
        };
        s.read_at(off, b).map_or(-1, |n| n as i64)
    }
    let targets: Vec<_> = targets.collect();
    let mut sources: Vec<_> = (0..=targets.len()).map(|_| source()).collect();
    let mut slots = sources.iter_mut();
    let mut io = || {
        let s = slots.next().expect("one source per open and seek");
        Io {
            struct_size: size_of::<Io>() as _,
            size: s.size().unwrap_or(u64::MAX),
            flags: s.seekable().into(),
            opaque: ptr::from_mut(&mut *s).cast(),
            read_at: Some(read::<S>),
            ..Default::default()
        }
    };
    let mut h = ptr::null_mut();
    let config = Config {
        struct_size: size_of::<Config>() as _,
        flags: if start_hint.is_some() { 2 } else { 0 },
        start_time_us: start_hint.unwrap_or(0),
        ..Default::default()
    };
    if huitzil_open(&io(), ptr::null(), &config, &mut h) != 0 {
        return;
    }
    opened();
    play(
        h,
        targets,
        seek_first,
        (interrupt, sound),
        || {},
        |h, landed| {
            huitzil_resume(h, &io(), 1, landed);
        },
    );
    assert_eq!(huitzil_destroy(h), 0);
}

/// Exercise the HLS entry points. The host checks the callback rules on drop.
#[cfg(feature = "hls")]
pub fn exercise_hls<F: hls::host::HlsFetch>(
    uri: &str,
    fetch: F,
    opened: impl FnOnce(),
    targets: impl Iterator<Item = i64>,
    position: (Option<i64>, u64, [u64; 5]),
    seek_first: bool,
    interrupt: bool,
) {
    let (start_hint, seek_tolerance_us, tolerances) = position;
    let mut tolerances = tolerances.into_iter();
    let Ok(mut host) = hls::host::HlsHost::open(uri, fetch, start_hint, seek_tolerance_us) else {
        return;
    };
    opened();
    // HLS-D28: hints count from the listed start, seeks use the packet clock.
    let resume = start_hint
        .filter(|&t| t > 0)
        .map(|t| host.start_us().saturating_add(t));
    play(
        host.handle,
        resume.into_iter().chain(targets).collect(),
        seek_first,
        (interrupt, false),
        || {
            if let Some(tolerance) = tolerances.next() {
                host.set_seek_tolerance_us(tolerance);
            }
        },
        |_, _| panic!("HLS seeks never ask for a reopen (HLS-D13)"),
    );
    let mut info = HlsInfo {
        struct_size: size_of::<HlsInfo>() as _,
        ..Default::default()
    };
    assert_eq!(hls::huitzil_hls_get_info(host.handle, &mut info), 0);
    assert!(info.segment_count > 0);
}

fn decode(decoder: *mut audio::Audio, p: &Packet) {
    let mut s = Samples {
        struct_size: size_of::<Samples>() as _,
        ..Default::default()
    };
    if decoder.is_null() || audio::huitzil_audio_decode(decoder, p, &mut s) != 0 || s.frames == 0 {
        return;
    }
    let count = s.frames as usize * s.channels as usize;
    // SAFETY: the samples live until the next call on this decoder.
    let samples = unsafe { std::slice::from_raw_parts(s.data, count) };
    assert!(samples.iter().all(|s| s.is_finite()));
}

/// Every call a player makes on an open handle, short of destroying it.
fn play(
    h: *mut Handle,
    targets: Vec<i64>,
    seek_first: bool,
    (interrupt, sound): (bool, bool),
    mut before_seek: impl FnMut(),
    mut reopen: impl FnMut(*mut Handle, i64),
) {
    let mut format = Format {
        struct_size: size_of::<Format>() as _,
        ..Default::default()
    };
    assert_eq!(huitzil_format_info(h, &mut format), 0);
    let mut sounds = Vec::new();
    for i in 0..format.track_count {
        let mut track = Track {
            struct_size: size_of::<Track>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_track_info(h, i, &mut track), 0);
        touch(track.side_data, track.side_data_count);
        let mut decoder = ptr::null_mut();
        if sound {
            audio::huitzil_audio_open(&track, ptr::null(), &mut decoder);
        }
        sounds.push(decoder);
    }
    let mut chapter = Chapter {
        struct_size: size_of::<Chapter>() as _,
        ..Default::default()
    };
    extra::huitzil_chapter_info(h, 0, &mut chapter);
    let mut attachment = Attachment {
        struct_size: size_of::<Attachment>() as _,
        ..Default::default()
    };
    if extra::huitzil_attachment_info(h, 0, &mut attachment) == 0 {
        let mut p = Packet {
            struct_size: size_of::<Packet>() as _,
            ..Default::default()
        };
        if extra::huitzil_read_attachment(h, 0, &mut p) == 0 {
            touch(p.side_data, p.side_data_count);
            assert_eq!(huitzil_packet_free(h, &mut p), 0);
        }
    }
    if interrupt {
        huitzil_interrupt(h);
        let mut p = Packet {
            struct_size: size_of::<Packet>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_read_packet(h, &mut p), -7);
        huitzil_clear_interrupt(h);
    }
    for target in std::iter::once(None).chain(targets.into_iter().map(Some)) {
        if let Some(t) = target {
            before_seek();
            let mut landed = 0;
            if huitzil_seek(h, t, 0, &mut landed) == 2 {
                reopen(h, landed);
            }
            for &decoder in sounds.iter().filter(|d| !d.is_null()) {
                assert_eq!(audio::huitzil_audio_reset(decoder), 0);
            }
        } else if seek_first {
            continue;
        }
        for _ in 0..128 {
            let mut p = Packet {
                struct_size: size_of::<Packet>() as _,
                ..Default::default()
            };
            if huitzil_read_packet(h, &mut p) != 0 {
                break;
            }
            touch(p.side_data, p.side_data_count);
            decode(sounds[p.track as usize], &p);
            assert_eq!(huitzil_packet_free(h, &mut p), 0);
        }
    }
    for decoder in sounds {
        assert_eq!(audio::huitzil_audio_destroy(decoder), 0);
    }
    let mut stats = Counters {
        struct_size: size_of::<Counters>() as _,
        ..Default::default()
    };
    assert_eq!(extra::huitzil_counters(h, &mut stats), 0);
    let mut event = Event {
        struct_size: size_of::<Event>() as _,
        ..Default::default()
    };
    let mut n = 0;
    assert_eq!(extra::huitzil_take_diagnostics(h, &mut event, 1, &mut n), 0);
    assert_eq!(huitzil_state(h), 0);
}
