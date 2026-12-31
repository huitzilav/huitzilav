// SPDX-License-Identifier: MPL-2.0
//! CAPI-D53. A film with some of its tracks off gives the same packets as before.
use huitzil::ffi::*;
use std::{ffi::c_void, ptr};

const FILMS: [&[u8]; 5] = [
    include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_h264_aac.mkv"),
    include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_hevc_ac3_flac_vorbis.mkv"),
    include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_av1_opus.mkv"),
    include_bytes!("../../huitzil-container/tests/fixtures/tiny_h264_aac.mp4"),
    include_bytes!("../../huitzil-container/tests/fixtures/separate_moofs.mp4"),
];

extern "C" fn read(film: *mut c_void, at: u64, out: *mut u8, len: u64) -> i64 {
    // SAFETY: the context is one of the films, and out holds len bytes.
    unsafe {
        let film = *film.cast::<&[u8]>();
        let rest = film.get(at as usize..).unwrap_or_default();
        let n = rest.len().min(len as usize);
        ptr::copy_nonoverlapping(rest.as_ptr(), out, n);
        n as i64
    }
}

/// The track and the time come first.
type Sample = (u32, i64, [i64; 3], Vec<u8>);
struct Film(*mut Handle, u32);
impl Drop for Film {
    fn drop(&mut self) {
        // SAFETY: the only owner.
        assert_eq!(unsafe { huitzil_destroy(self.0) }, HUITZIL_OK);
    }
}
impl Film {
    fn open(film: &&'static [u8]) -> Self {
        let io = Io {
            struct_size: size_of::<Io>() as _,
            opaque: ptr::from_ref(film).cast_mut().cast(),
            size: film.len() as _,
            flags: HUITZIL_IO_SEEKABLE,
            read_at: Some(read),
            ..Default::default()
        };
        let mut h = ptr::null_mut();
        let mut f = Format {
            struct_size: size_of::<Format>() as _,
            ..Default::default()
        };
        // SAFETY: all descriptors live through the calls, and the films are static.
        unsafe {
            assert_eq!(
                huitzil_open(&io, ptr::null(), ptr::null(), &mut h),
                HUITZIL_OK
            );
            assert_eq!(huitzil_format_info(h, &mut f), HUITZIL_OK);
        }
        Self(h, f.track_count)
    }
    /// One bit for each track.
    fn enable(&self, tracks: u32) {
        for i in 0..self.1 {
            // SAFETY: a live handle.
            let code = unsafe { huitzil_set_track_enabled(self.0, i, (tracks >> i & 1) as _) };
            assert_eq!(code, HUITZIL_OK);
        }
    }
    fn next(&self) -> Option<Sample> {
        let mut p = Packet {
            struct_size: size_of::<Packet>() as _,
            ..Default::default()
        };
        // SAFETY: a live handle, and the packet is freed once.
        unsafe {
            match huitzil_read_packet(self.0, &mut p) {
                HUITZIL_END => None,
                code => {
                    assert_eq!(code, HUITZIL_OK);
                    let data =
                        std::slice::from_raw_parts(p.data.cast::<u8>(), p.size as _).to_vec();
                    let lengths = [p.duration, p.trim_start.into(), p.trim_end.into()];
                    let sample = (p.track, p.pts, lengths, data);
                    assert_eq!(huitzil_packet_free(self.0, &mut p), HUITZIL_OK);
                    Some(sample)
                }
            }
        }
    }
    fn rest(&self) -> Vec<Sample> {
        std::iter::from_fn(|| self.next()).collect()
    }
    fn seek(&self, to: i64) -> i64 {
        let mut landed = 0;
        // SAFETY: a live handle and output.
        assert_eq!(
            unsafe { huitzil_seek(self.0, to, 0, &mut landed) },
            HUITZIL_OK
        );
        landed
    }
}

/// Whichever tracks are off, and when.
#[test]
fn the_others_stay_the_same() {
    for film in &FILMS {
        let all = Film::open(film).rest();
        let tracks = Film::open(film).1;
        assert!(tracks > 1);
        for on in 0..1 << tracks {
            for (off, back) in [(0, usize::MAX), (0, 9), (7, 30)] {
                let f = Film::open(film);
                let mut got = Vec::new();
                let mut expected = Vec::new();
                let mut i = 0;
                // The place in the film, not the number of packets, decides when a track goes on or off.
                while i < all.len() {
                    let mask = if (off..back).contains(&i) {
                        on
                    } else {
                        u32::MAX
                    };
                    f.enable(mask);
                    let Some(n) = (i..all.len()).find(|&n| mask >> all[n].0 & 1 == 1) else {
                        break;
                    };
                    expected.push(all[n].clone());
                    got.extend(f.next());
                    i = n + 1;
                }
                f.enable(on);
                assert!(got == expected, "{tracks} {on:b} {off} {back}");
            }
        }
    }
}

/// A track that comes on right after a skip to the start is there from its first packet.
#[test]
fn a_track_can_come_on_after_a_skip_to_the_start() {
    for film in &FILMS {
        let full = Film::open(film);
        full.seek(0);
        let all = full.rest();
        for on in 0..1 << full.1 {
            let f = Film::open(film);
            f.enable(on);
            f.seek(0);
            f.enable(u32::MAX);
            assert!(f.rest() == all, "{on:b}");
        }
    }
}

/// A skip lands at the same keyframe, also if the picture is off, and doesn't read on for it.
#[test]
fn skips_land_at_the_same_place() {
    for film in &FILMS {
        let full = Film::open(film);
        for to in [1_300_000, 0, 700_000, 5_000_000] {
            let landed = full.seek(to);
            let all = full.rest();
            for on in 0..1 << full.1 {
                let f = Film::open(film);
                f.enable(on);
                assert_eq!(f.seek(to), landed, "{on:b} {to}");
                let expected: Vec<_> = all.iter().filter(|p| on >> p.0 & 1 == 1).cloned().collect();
                assert!(f.rest() == expected, "{on:b} {to}");
            }
        }
    }
}
