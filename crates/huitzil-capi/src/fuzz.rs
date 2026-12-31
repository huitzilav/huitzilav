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

fn decode((decoder, converter): (*mut audio::Audio, *mut convert::Converter), p: &Packet) {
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
    let sound = RawSamples {
        struct_size: size_of::<RawSamples>() as _,
        sample_rate: s.sample_rate,
        channels: s.channels,
        layout: s.layout,
        form: ffi::HUITZIL_F32,
        data: s.data.cast(),
        frames: s.frames,
        ..Default::default()
    };
    let mut out = Converted {
        struct_size: size_of::<Converted>() as _,
        ..Default::default()
    };
    // Refused with too many channels, or a rate that only damage can bring.
    let status = convert::huitzil_converter_run(converter, &sound, &mut out);
    assert!(matches!(status, 0 | -4));
    // SAFETY: the samples live until the next call on this converter.
    let samples = (out.frames != 0)
        .then(|| unsafe { std::slice::from_raw_parts(out.data, out.frames as usize * 2) });
    assert!(samples.is_none_or(|s| s.iter().all(|s| s.is_finite())));
}

extern "C" fn render(
    opaque: Ptr,
    script: *const c_char,
    len: u64,
    _: u32,
    _: u32,
    out: *mut *const Image,
    count: *mut u64,
) -> i32 {
    // SAFETY: the script is NUL-terminated, the outputs are exclusive and play keeps
    // the image and its static coverage alive through every callback.
    unsafe {
        assert_eq!(CStr::from_ptr(script).to_bytes().len() as u64, len);
        *out = opaque.cast();
        *count = 1;
    }
    0
}

fn draw(h: *mut subtitles::Subtitles) {
    let mut pic = Picture {
        struct_size: size_of::<Picture>() as _,
        ..Default::default()
    };
    let mut time = i64::MIN;
    for _ in 0..4 {
        let status = subtitles::huitzil_subtitles_draw(h, time, 640, 360, &mut pic);
        assert_eq!(pic.images.is_null(), pic.image_count == 0);
        if status != 0 {
            assert!(pic.images.is_null());
            break;
        }
        for i in 0..pic.image_count as usize {
            // SAFETY: draw returned this array and its pixels until the next call.
            let image = unsafe { &*pic.images.add(i) };
            for &byte in bytes(image.pixels, image.size).unwrap() {
                std::hint::black_box(byte);
            }
        }
        if pic.next_change_us == i64::MIN {
            break;
        }
        time = pic.next_change_us;
    }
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
    let mut subtitles = Vec::new();
    let mut indices = Vec::new();
    let image = Image {
        struct_size: size_of::<Image>() as _,
        kind: ffi::HUITZIL_MASK,
        width: 1,
        height: 1,
        pixels: b"x".as_ptr(),
        size: 1,
        ..Default::default()
    };
    let renderer = TextRenderer {
        struct_size: size_of::<TextRenderer>() as _,
        opaque: ptr::from_ref(&image).cast_mut().cast(),
        draw: Some(render),
        ..Default::default()
    };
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
        let mut converter = ptr::null_mut();
        if !decoder.is_null() {
            let stereo = ConvertConfig {
                struct_size: size_of::<ConvertConfig>() as _,
                sample_rate: 48000,
                channels: 2,
                ..Default::default()
            };
            assert_eq!(convert::huitzil_converter_open(&stereo, &mut converter), 0);
        }
        sounds.push((decoder, converter));
        let mut sub = ptr::null_mut();
        if track.kind == ffi::HUITZIL_SUBTITLE {
            indices.push(i);
            subtitles::huitzil_subtitles_open(&track, &renderer, ptr::null(), &mut sub);
        }
        if track.kind == ffi::HUITZIL_VIDEO || track.codec == ffi::HUITZIL_CODEC_CEA608 {
            let channel = 1 << (format.track_count % 4);
            subtitles::huitzil_captions_open(&track, channel, &renderer, ptr::null(), &mut sub);
        }
        subtitles.push((sub, track));
    }
    assert_eq!(
        extra::huitzil_deliver_earlier_subtitles(h, indices.as_ptr(), indices.len() as _),
        0
    );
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
        // After some of the skips one track is off.
        let off = target
            .filter(|t| t & 1 != 0 && format.track_count > 0)
            .map(|t| (t >> 2).unsigned_abs() as u32 % format.track_count);
        let choose = || {
            for i in 0..format.track_count {
                let on = i32::from(Some(i) != off);
                assert_eq!(huitzil_set_track_enabled(h, i, on), 0);
            }
        };
        if let Some(t) = target {
            if t & 2 != 0 {
                choose();
            }
            before_seek();
            let mut landed = 0;
            if huitzil_seek(h, t, 0, &mut landed) == 2 {
                reopen(h, landed);
            }
            choose();
            for &(decoder, converter) in sounds.iter().filter(|(d, _)| !d.is_null()) {
                assert_eq!(audio::huitzil_audio_reset(decoder), 0);
                assert_eq!(convert::huitzil_converter_reset(converter), 0);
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
            assert_ne!(Some(p.track), off);
            touch(p.side_data, p.side_data_count);
            decode(sounds[p.track as usize], &p);
            let (sub, track) = subtitles[p.track as usize];
            if !sub.is_null() {
                subtitles::huitzil_subtitles_push(sub, &p);
                subtitles::huitzil_caption_channels(&track, &p, &mut 0);
            }
            assert_eq!(huitzil_packet_free(h, &mut p), 0);
        }
        for &(sub, _) in subtitles.iter().filter(|(p, _)| !p.is_null()) {
            draw(sub);
            assert_eq!(subtitles::huitzil_subtitles_end(sub), 0);
            draw(sub);
            assert_eq!(subtitles::huitzil_subtitles_reset(sub), 0);
        }
    }
    for (sub, _) in subtitles {
        assert_eq!(subtitles::huitzil_subtitles_destroy(sub), 0);
    }
    for (decoder, converter) in sounds {
        assert_eq!(audio::huitzil_audio_destroy(decoder), 0);
        assert_eq!(convert::huitzil_converter_destroy(converter), 0);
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
