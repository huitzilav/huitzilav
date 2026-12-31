// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{ByteSource, IoError, TransportHint};
use huitzil_packet_source::{FileConfig, FileFormat, api, file_source, types::*};
use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering::SeqCst},
    },
};

const MKV: &[u8] = include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_h264_aac.mkv");
const MP4: &[u8] = include_bytes!("../../huitzil-container/tests/fixtures/tiny_h264_aac.mp4");
const FRAGMENTS: &[u8] =
    include_bytes!("../../huitzil-container/tests/fixtures/separate_moofs.mp4");
const REORDERED_FRAGMENTS: &[u8] =
    include_bytes!("../../huitzil-container/tests/fixtures/fragments_23976.mp4");
const MULTI: &[u8] =
    include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_hevc_ac3_flac_vorbis.mkv");
const TABLE: &[u8] = include_bytes!("../../../test-media/open/avc.mp4");
const CUES_FRONT: &[u8] =
    include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_cues_front.mkv");
const HDR_IN_PICTURE: &[u8] =
    include_bytes!("../../huitzil-container/tests/fixtures/mkv/hdr_in_picture.mkv");
const SUB: &[u8] = include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_subs_attach.mkv");
const LINES: &[u8] = include_bytes!("../../../test-media/open/lines.mkv");
const MPEG2: &[u8] = include_bytes!("../../../test-media/open/mpeg2-tff.mkv");
const TS_AVC: &[u8] = include_bytes!("../../../test-media/open/avc.ts");
const TS_MPEG2: &[u8] = include_bytes!("../../../test-media/open/mpeg2-tff.ts");
const M2TS: &[u8] = include_bytes!("../../huitzil-container/tests/fixtures/ts/m2ts_h264_ac3.m2ts");
const AVI_H264: &[u8] = include_bytes!("../../../test-media/open/bframes.avi");

#[derive(Default)]
struct Control {
    calls: AtomicUsize,
    fail: AtomicUsize,
    stop: AtomicBool,
    source: AtomicPtr<std::ffi::c_void>,
    /// The part of the film that hasn't arrived. Reading there fails.
    missing: Mutex<Range<usize>>,
    /// One read ends here.
    cut: AtomicUsize,
    /// Where the demuxer said that it will play.
    landings: Mutex<Vec<(u64, u64)>>,
}
struct Input(Vec<u8>, Arc<Control>, i32, Option<u64>);
impl ByteSource for Input {
    fn read_at(&mut self, at: u64, out: &mut [u8]) -> Result<usize, IoError> {
        let c = &self.1;
        if c.calls.fetch_add(1, SeqCst) + 1 == c.fail.load(SeqCst) {
            let p = c.source.load(SeqCst);
            // SAFETY: the fixture holds its reference until all calls return.
            unsafe {
                match self.2 {
                    CANCELLED => ((*api()).cancel)(p),
                    INTERRUPTED => {
                        ((*api()).interrupt_read)(p, 1);
                        ((*api()).interrupt_read)(p, 0);
                    }
                    NETWORK => return Err(IoError::Other("lost".into())),
                    INTERNAL => panic!("source"),
                    _ => unreachable!(),
                }
            }
        }
        if c.stop.load(SeqCst) {
            return Err(IoError::Interrupted);
        }
        if let Some(next) = self.3 {
            assert_eq!(at, next);
        }
        let missing = c.missing.lock().unwrap().clone();
        if missing.contains(&(at as usize)) {
            return Err(IoError::Other("has yet to arrive".into()));
        }
        let end = if (at as usize) < missing.start {
            missing.start
        } else {
            self.0.len()
        };
        let cut = c.cut.load(SeqCst);
        let end = if (at as usize) < cut {
            end.min(cut)
        } else {
            end
        };
        let bytes = self.0.get(at as usize..end).unwrap_or_default();
        let n = bytes.len().min(out.len()).min(2048);
        out[..n].copy_from_slice(&bytes[..n]);
        if let Some(next) = &mut self.3 {
            *next += n as u64;
        }
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as _)
    }
    fn seekable(&self) -> bool {
        self.3.is_none()
    }
    fn hint(&mut self, hint: TransportHint) {
        if let TransportHint::Landing { offset, len } = hint {
            self.1.landings.lock().unwrap().push((offset, len));
        }
    }
}
struct Session(Ptr, Arc<Control>);
impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: owns one live reference.
        unsafe { ((*api()).release)(self.0) }
    }
}
impl Session {
    fn new(data: &[u8], start_us: i64, fail: usize, code: i32) -> Self {
        Self::input(data, start_us, fail, code, false)
    }
    fn input(data: &[u8], start_us: i64, fail: usize, code: i32, forward: bool) -> Self {
        let c = Arc::new(Control::default());
        c.fail.store(fail, SeqCst);
        let signal = c.clone();
        let format = if data.starts_with(&[0x1a]) {
            FileFormat::Mkv
        } else if data.starts_with(b"RIFF") {
            FileFormat::Avi
        } else if data.starts_with(&[0x47]) || data.get(4) == Some(&0x47) {
            FileFormat::Ts
        } else {
            FileFormat::Mp4
        };
        let p = file_source(
            Input(data.to_vec(), c.clone(), code, forward.then_some(0)),
            move |b| signal.stop.store(b, SeqCst),
            FileConfig {
                format,
                start_us,
                subtitle_track: Some(if data == LINES { 1 } else { 2 }),
            },
        )
        .unwrap();
        c.source.store(p, SeqCst);
        assert_eq!(c.calls.load(SeqCst), 0);
        Self(p, c)
    }
    fn open(&self) -> Result<Info, i32> {
        let mut i = Info::new();
        // SAFETY: one reference, initialized writable output.
        let code = unsafe { ((*api()).wait_open)(self.0, &mut i) };
        if code == OK { Ok(i) } else { Err(code) }
    }
    fn read(&self) -> Result<(u32, i64, u64), i32> {
        let mut p = Packet::new();
        // SAFETY: one reference, initialized output, each successful token returned once.
        unsafe {
            let code = ((*api()).read)(self.0, &mut p);
            if code != OK {
                return Err(code);
            }
            ((*api()).free_packet)(p.token);
        }
        Ok((p.track, p.pts, p.size))
    }
    fn drain(&self) -> Vec<(u32, i64, u64)> {
        let mut out = Vec::new();
        loop {
            match self.read() {
                Ok(t) => out.push(t),
                Err(END) => return out,
                Err(INTERRUPTED) => {}
                e => panic!("{e:?}"),
            }
        }
    }
}
#[test]
fn interrupt_each_read() {
    for (data, forward) in [
        (MKV, false),
        (MULTI, false),
        (MP4, false),
        (FRAGMENTS, false),
        (MKV, true),
        (MULTI, true),
        (MP4, true),
        (FRAGMENTS, true),
    ] {
        let s = Session::input(data, 0, 0, 0, forward);
        s.open().unwrap();
        let first = s.1.calls.load(SeqCst) + 1;
        let packets = s.drain();
        for call in first..=s.1.calls.load(SeqCst) {
            let s = Session::input(data, 0, call, INTERRUPTED, forward);
            s.open().unwrap();
            let actual = s.drain();
            assert_eq!(actual.len(), packets.len(), "call {call}");
            assert_eq!(actual, packets);
        }
    }
}
#[test]
fn interrupt_each_read_after_opening_in_the_middle() {
    for (data, start) in [
        (MKV, 900_000),
        (MULTI, 900_000),
        (TABLE, 900_000),
        (LINES, 1_800_000),
    ] {
        let s = Session::new(data, start, 0, 0);
        s.open().unwrap();
        let first = s.1.calls.load(SeqCst) + 1;
        let packets = s.drain();
        for call in first..=s.1.calls.load(SeqCst) {
            let s = Session::new(data, start, call, INTERRUPTED);
            s.open().unwrap();
            assert_eq!(s.drain(), packets, "call {call}");
        }
    }
}
/// The second line is on the screen from 1 s to 2.1 s, the keyframe before 1.8 s comes after 1 s.
#[test]
fn a_subtitle_that_began_before_the_landing() {
    let packets = |s: &Session| [s.read().unwrap(), s.read().unwrap()].map(|p| (p.0, p.1));
    let s = Session::new(LINES, 1_800_000, 0, 0);
    s.open().unwrap();
    assert_eq!(packets(&s), [(0, 1001), (1, 1000)]);
    assert_eq!(s.drain().iter().filter(|p| p.0 == 1).count(), 0);

    let s = Session::new(LINES, 0, 0, 0);
    s.open().unwrap();
    let mut landed = 0;
    // SAFETY: one reference, writable output.
    let code = unsafe { ((*api()).seek)(s.0, 1_800_000, 0, &mut landed) };
    assert_eq!((code, landed), (OK, 1_001_000));
    assert_eq!(packets(&s), [(0, 1001), (1, 1000)]);
}
/// PKS-D34. The film opens and plays although nothing of its 2 MiB of fonts can be read.
#[test]
fn no_request_for_fonts() {
    const FONTS: u64 = 2 << 20;
    let place = |id: [u8; 4], last: bool| {
        let mut places = SUB.windows(4).enumerate().filter(|(_, w)| *w == id);
        let found = if last {
            places.next_back()
        } else {
            places.next()
        };
        found.unwrap().0
    };
    let segment = place([0x18, 0x53, 0x80, 0x67], false) + 4;
    let (fonts, tags) = (
        place([0x19, 0x41, 0xa4, 0x69], true),
        place([0x12, 0x54, 0xc3, 0x67], true),
    );
    let size = |n: u64| ((1 << 56) | n).to_be_bytes();
    let mut film = [&SUB[..fonts + 4], &size(FONTS)].concat();
    film.resize(film.len() + FONTS as usize, 0);
    film.extend(&SUB[tags..]);
    let length = (film.len() - segment - 8) as u64;
    film[segment..segment + 8].copy_from_slice(&size(length));
    let s = Session::new(&film, 0, 0, 0);
    *s.1.missing.lock().unwrap() = fonts + 12..fonts + 12 + FONTS as usize;
    s.open().unwrap();
    assert_eq!(s.drain(), {
        let s = Session::new(SUB, 0, 0, 0);
        s.open().unwrap();
        s.drain()
    });
}
#[test]
fn cancel_each_read() {
    for data in [MKV, MP4, FRAGMENTS] {
        let s = Session::new(data, 0, 0, 0);
        s.open().unwrap();
        s.drain();
        for call in 1..=s.1.calls.load(SeqCst) {
            let s = Session::new(data, 0, call, CANCELLED);
            if s.open().is_ok() {
                while s.read().is_ok() {}
            }
            assert_eq!(s.open().err(), Some(CANCELLED));
            assert_eq!(s.read(), Err(CANCELLED));
        }
    }
}
#[test]
fn file_tracks_and_lifetime() {
    for (data, codecs) in [(MULTI, &[2, 17, 21, 23][..]), (SUB, &[1, 51, 52][..])] {
        let s = Session::new(data, 0, 0, 0);
        let info = s.open().unwrap();
        assert_eq!(info.track_count as usize, codecs.len());
        // SAFETY: descriptors live through calls, token owned until free.
        unsafe {
            let api = &*api();
            for (i, &codec) in codecs.iter().enumerate() {
                let mut t = Track::new();
                assert_eq!((api.track)(s.0, i as _, &mut t), OK);
                assert_eq!((t.codec, t.flags), (codec, u32::from(codec == 51)));
            }
            let mut p = Packet::new();
            assert_eq!((api.read)(s.0, &mut p), OK);
            let packets = s.drain();
            for (i, &codec) in codecs.iter().enumerate() {
                assert_eq!(packets.iter().any(|t| t.0 == i as u32), codec != 51);
            }
            drop(s);
            assert_eq!(p.data.addr() % 64, 0);
            assert_eq!(
                std::slice::from_raw_parts(p.data.add(p.size as _), 64),
                [0; 64]
            );
            (api.free_packet)(p.token);
        }
    }
}
/// Nobody may have selected the odd track, so the film still plays. The order of the tracks stays.
#[test]
fn unknown_sound_is_left_out() {
    let mut film = MULTI.to_vec();
    let mut left = 3;
    for (name, unknown, track) in [
        (&b"A_VORBIS"[..], &b"A_VORBIX"[..], 3),
        (b"A_AC3", b"A_AC9", 1),
        (b"A_FLAC", b"A_FLAX", 2),
    ] {
        let at = film.windows(name.len()).position(|w| w == name).unwrap();
        film[at..at + name.len()].copy_from_slice(unknown);
        left -= 1;
        let s = Session::new(&film, 0, 0, 0);
        let info = s.open();
        if left == 0 {
            assert_eq!(info.err(), Some(UNSUPPORTED));
            break;
        }
        assert_eq!(info.unwrap().track_count, 4);
        let mut t = Track::new();
        // SAFETY: the session and the descriptor live through the call.
        assert_eq!(unsafe { ((*api()).track)(s.0, track, &mut t) }, OK);
        assert_eq!((t.kind, t.codec, t.flags, t.valid), (2, 0, 1, 0));
        let packets = s.drain();
        assert!(packets.iter().all(|p| p.0 != track));
        assert!(packets.iter().any(|p| p.0 == 2));
    }
}
#[test]
fn middle_and_failed_seek() {
    for data in [MKV, MP4] {
        let s = Session::new(data, 500_000, 0, 0);
        let info = s.open().unwrap();
        assert!(info.landed_us <= 500_000 + info.zero_us);
        assert_eq!(info.list_position_us, info.landed_us - info.zero_us);
        // SAFETY: the session owns a reference across these calls.
        unsafe {
            let a = &*api();
            (a.interrupt_read)(s.0, 1);
            assert_eq!((a.seek)(s.0, 0, 0, &mut 0), INTERRUPTED);
            (a.interrupt_read)(s.0, 0);
            assert_eq!(s.read(), Err(INTERRUPTED));
            assert_eq!((a.seek)(s.0, 0, 0, &mut 0), OK);
            assert!(s.read().is_ok());
        }
    }
}
/// From the second cluster on, except for an index at the end.
const CLUSTER: [u8; 4] = [0x1f, 0x43, 0xb6, 0x75];
fn later_clusters(film: &[u8]) -> Range<usize> {
    let find = |id: [u8; 4], from: usize| {
        film[from..]
            .windows(4)
            .position(|w| w == id)
            .map(|at| from + at)
    };
    let first = find(CLUSTER, 0).unwrap();
    let second = find(CLUSTER, first + 4).unwrap();
    second..find([0x1c, 0x53, 0xbb, 0x6b], second).unwrap_or(usize::MAX)
}
/// PKS-D21. The app sets up its decoder while the place it resumes at is still on its way.
#[test]
fn opening_in_the_middle_reads_nothing_there() {
    let boxes = TABLE.windows(4).position(|w| w == b"mdat").unwrap();
    for (film, us, missing) in [
        (MKV, 1_300_000, later_clusters(MKV)),
        (CUES_FRONT, 1_300_000, later_clusters(CUES_FRONT)),
        (MULTI, 900_000, later_clusters(MULTI)),
        (TABLE, 1_500_000, boxes + 4..usize::MAX),
    ] {
        let s = Session::new(film, us, 0, 0);
        *s.1.missing.lock().unwrap() = missing;
        let info = s.open().unwrap();
        *s.1.missing.lock().unwrap() = 0..0;
        // The same as a skip to this place, which does read there.
        let skipped = Session::new(film, 0, 0, 0);
        let zero = skipped.open().unwrap().zero_us;
        let mut landed = 0;
        // SAFETY: the session owns a reference, landed is writable.
        let code = unsafe { ((*api()).seek)(skipped.0, zero + us, 0, &mut landed) };
        assert_eq!(code, OK);
        assert_eq!((info.zero_us, info.landed_us), (zero, landed));
        assert!(landed > zero);
        assert_eq!(s.drain(), skipped.drain());
    }
}
/// The index says 1.199 s for the keyframe at 0.8 s. All of the sound from there on is delivered.
#[test]
fn a_wrong_index_costs_no_sound() {
    for film in [MKV, MULTI] {
        let time = film.windows(4).rposition(|w| w == [0xb3, 0x82, 3, 0x20]);
        let mut film = film.to_vec();
        film[time.unwrap() + 2..][..2].copy_from_slice(&1199u16.to_be_bytes());
        let s = Session::new(&film, 1_199_500, 0, 0);
        let promised = s.open().unwrap().landed_us;
        let skipped = Session::new(&film, 0, 0, 0);
        let zero = skipped.open().unwrap().zero_us;
        let mut landed = 0;
        // SAFETY: the session owns a reference, landed is writable.
        let code = unsafe { ((*api()).seek)(skipped.0, zero + 1_199_500, 0, &mut landed) };
        assert_eq!((code, landed, promised), (OK, 800_000, 1_199_000));
        assert_eq!(s.drain(), skipped.drain());
    }
}
/// Without this the reader has little to do until the app has set up its decoder.
#[test]
fn opening_announces_what_plays_next() {
    let first = |film: &[u8]| film.windows(4).position(|w| w == CLUSTER).unwrap() as u64;
    let samples = TABLE.windows(4).position(|w| w == b"mdat").unwrap() as u64 + 4;
    for (film, us, places) in [
        (MKV, 0, first(MKV)..first(MKV) + 1),
        (MULTI, 0, first(MULTI)..first(MULTI) + 1),
        (MULTI, 900_000, first(MULTI) + 1..u64::MAX),
        (TABLE, 0, samples..samples + 1),
        (TABLE, 1_500_000, samples + 1..u64::MAX),
        (FRAGMENTS, 0, 1..u64::MAX),
    ] {
        let s = Session::new(film, us, 0, 0);
        s.open().unwrap();
        let landings = s.1.landings.lock().unwrap();
        let (offset, len) = *landings.last().unwrap();
        assert!(places.contains(&offset), "{offset}");
        // Less than the smallest announcement is left.
        assert_eq!(offset + len, film.len() as u64);
    }
}
/// The brightness is only in the pictures here, as `mkvmerge` leaves it. The first one of the film has it too.
#[test]
fn opening_in_the_middle_knows_the_brightness() {
    let s = Session::new(HDR_IN_PICTURE, 2_100_000, 0, 0);
    *s.1.missing.lock().unwrap() = later_clusters(HDR_IN_PICTURE);
    assert_eq!(s.open().unwrap().landed_us, 2_000_000);
    let mut t = Track::new();
    // SAFETY: the session and the descriptor live through the call.
    assert_eq!(unsafe { ((*api()).track)(s.0, 0, &mut t) }, OK);
    assert_eq!((t.transfer, t.max_cll, t.max_fall), (16, 1000, 400));
    assert_eq!((t.max_luminance, t.min_luminance), (10_000_000, 50));
}
#[test]
fn source_failures() {
    for code in [NETWORK, INTERNAL] {
        assert_eq!(Session::new(MKV, 0, 1, code).open().err(), Some(code));
    }
    let s = Session::new(MKV, 0, 0, NETWORK);
    s.open().unwrap();
    s.1.fail.store(s.1.calls.load(SeqCst) + 1, SeqCst);
    while s.read().is_ok() {}
    assert_eq!(s.read(), Err(NETWORK));
}

#[cfg(not(feature = "hls"))]
#[test]
fn no_hls() {
    // SAFETY: create with HLS disabled does not inspect the arguments.
    unsafe {
        assert_eq!(
            ((*api()).create)(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut()
            ),
            UNSUPPORTED
        );
    }
}

#[test]
fn file_race_200() {
    for i in 0..200 {
        let s = Session::new(MKV, 0, 0, 0);
        s.open().unwrap();
        let control = s.1.clone();
        let t = std::thread::spawn(move || {
            let p = control.source.load(SeqCst);
            // SAFETY: the main thread keeps the original reference until join.
            unsafe {
                let a = &*api();
                (a.retain)(p);
                if i % 2 == 0 {
                    (a.interrupt_read)(p, 1);
                    (a.interrupt_read)(p, 0);
                } else {
                    (a.cancel)(p);
                }
                (a.state)(p, &mut State::new());
                (a.release)(p);
            }
        });
        let r = s.read();
        t.join().unwrap();
        if i % 2 == 0 {
            assert!(r.is_ok() || r == Err(INTERRUPTED));
            assert!(s.read().is_ok());
        } else {
            assert!(r.is_ok() || r == Err(CANCELLED));
            assert_eq!(s.read(), Err(CANCELLED));
        }
    }
}

#[test]
fn seek_faults() {
    for data in [MKV, MP4] {
        let seek = |s: &Session| {
            // SAFETY: live reference and exclusive landing output.
            unsafe { ((*api()).seek)(s.0, 500_000, 0, &mut 0) }
        };
        let s = Session::new(data, 0, 0, 0);
        s.open().unwrap();
        let first = s.1.calls.load(SeqCst) + 1;
        assert_eq!(seek(&s), OK);
        for call in first..=s.1.calls.load(SeqCst) {
            for code in [CANCELLED, INTERRUPTED] {
                let s = Session::new(data, 0, call, code);
                s.open().unwrap();
                assert_eq!(seek(&s), code, "call {call}");
                assert_eq!(s.read(), Err(code));
                if code == INTERRUPTED {
                    assert_eq!(seek(&s), OK);
                    assert!(s.read().is_ok());
                }
            }
        }
    }
}

/// PKS-D31. The host can say in its log how many times were made up.
#[test]
fn made_up_times_are_counted() {
    let film = include_bytes!("../../huitzil-container/tests/fixtures/reordered_no_ctts.mp4");
    for (film, repaired) in [(&film[..], true), (MP4, false)] {
        let s = Session::new(film, 0, 0, 0);
        let info = s.open().unwrap();
        assert_eq!(info.open_first_packet_ms, u32::MAX);
        assert!(!s.drain().is_empty());
        let mut state = State::new();
        // SAFETY: one reference, initialized writable output.
        unsafe { ((*api()).state)(s.0, &mut state) };
        assert_eq!(state.pts_repaired > 0, repaired);
        assert_eq!(state.packets_sanitized, 0);
    }
}
/// PKS-D33. A packet that was cut or rewritten is handed over like every other one.
#[test]
fn repaired_packets_are_delivered() {
    let film = include_bytes!("../../huitzil-container/tests/fixtures/reordered_no_ctts.mp4");
    let word = |film: &[u8], at: usize| u32::from_be_bytes(film[at..at + 4].try_into().unwrap());
    // The settings of the encoder in one unit, then the slice of the first picture in another.
    let start = film.windows(4).position(|w| w == b"mdat").unwrap() + 4;
    let slice = start + 4 + word(film, start) as usize;
    let end = slice + 4 + word(film, slice) as usize;
    let mut no_slice = film.to_vec();
    no_slice[slice + 1] = 0xff;
    let mut cut = film.to_vec();
    cut[slice..slice + 4].copy_from_slice(&((end - slice - 28) as u32).to_be_bytes());
    cut[end - 24..end - 20].copy_from_slice(&[0, 0xff, 0xff, 0xff]);
    // An empty unit in front of the slice has to go.
    let mut rewritten = film.to_vec();
    rewritten[slice..slice + 4].fill(0);
    rewritten[slice + 4..slice + 8].copy_from_slice(&((end - slice - 8) as u32).to_be_bytes());
    let whole = Session::new(film, 0, 0, 0);
    whole.open().unwrap();
    let whole = whole.drain();
    for (film, repaired, size) in [(no_slice, 0, 0), (cut, 1, 24), (rewritten, 1, 4)] {
        let s = Session::new(&film, 0, 0, 0);
        s.open().unwrap();
        let packets = s.drain();
        assert_eq!(packets.len(), whole.len());
        assert_eq!(packets[0].2, whole[0].2 - size);
        let mut state = State::new();
        // SAFETY: one reference, initialized writable output.
        unsafe { ((*api()).state)(s.0, &mut state) };
        assert_eq!(state.packets_sanitized, repaired);
    }
}
#[test]
fn cut_and_damaged() {
    let damaged = include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_damaged.mkv");
    for data in [
        &MKV[..MKV.len() / 2],
        &MP4[..MP4.len() / 2],
        damaged.as_slice(),
    ] {
        let s = Session::new(data, 0, 0, 0);
        s.open().unwrap();
        let count = s.drain().len();
        assert!(count > 0 && count <= 145);
    }
}

fn element(id: u32, payload: &[u8]) -> Vec<u8> {
    let n = (id.leading_zeros() / 8) as usize;
    [
        &id.to_be_bytes()[n..],
        &(0x4000 | payload.len() as u16).to_be_bytes(),
        payload,
    ]
    .concat()
}
fn synthetic(video_count: u8, encrypted: bool) -> Vec<u8> {
    let mut setup = [0; 23];
    setup[0] = 1;
    setup[21] = 3;
    let mut tracks = Vec::new();
    for id in 1..=video_count {
        let mut entry = [
            element(0xd7, &[id]),
            element(0x83, &[1]),
            element(0x86, b"V_MPEGH/ISO/HEVC"),
            element(0x63a2, &setup),
            element(0xe0, &[0xb0, 0x81, 64, 0xba, 0x81, 64]),
        ]
        .concat();
        if encrypted {
            entry.extend(element(0x6d80, &element(0x6240, &element(0x5033, &[1]))));
        }
        tracks.extend(element(0xae, &entry));
    }
    tracks.extend(element(
        0xae,
        &[
            element(0xd7, &[3]),
            element(0x83, &[2]),
            element(0x86, b"A_AC3"),
        ]
        .concat(),
    ));
    let key = [0x81, 0, 0, 128, 0, 0, 0, 8, 78, 1, 144, 4, 3, 232, 1, 144];
    let body = [
        element(0x1549_a966, &[]),
        element(0x1654_ae6b, &tracks),
        element(
            0x1f43_b675,
            &[element(0xe7, &[0]), element(0xa3, &key)].concat(),
        ),
    ]
    .concat();
    [
        element(0x1a45_dfa3, &element(0x4282, b"matroska")),
        element(0x1853_8067, &body),
    ]
    .concat()
}
#[test]
fn keyframe_only_hdr_and_refusals() {
    for (count, encrypted) in [(0, false), (2, false), (1, true)] {
        let s = Session::new(&synthetic(count, encrypted), 0, 0, 0);
        assert_eq!(s.open().err(), Some(UNSUPPORTED));
    }
    let s = Session::new(&synthetic(1, false), 0, 0, 0);
    s.open().unwrap();
    let mut t = Track::new();
    // SAFETY: session owns the reference and t is initialized.
    assert_eq!(unsafe { ((*api()).track)(s.0, 0, &mut t) }, OK);
    assert_eq!((t.max_cll, t.max_fall), (1000, 400));
    assert_eq!(s.read().unwrap().0, 0);
}

#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn c_file_contract() {
    use std::{
        ffi::{CString, c_char, c_void},
        os::unix::ffi::OsStrExt,
        process::Command,
    };
    #[link(name = "dl")]
    // SAFETY: these signatures match the system dynamic loader.
    unsafe extern "C" {
        fn dlopen(path: *const c_char, flags: i32) -> Ptr;
        fn dlsym(handle: Ptr, name: *const c_char) -> *mut c_void;
        fn dlclose(handle: Ptr) -> i32;
    }
    let path = std::env::temp_dir().join(format!("file-contract-{}.so", std::process::id()));
    assert!(
        Command::new("cc")
            .args(cfg!(target_arch = "x86").then_some("-m32"))
            .args([
                "-std=c11",
                "-Wall",
                "-Werror",
                "-shared",
                "-fPIC",
                "-Iinclude",
                "tests/file.c",
                "-o"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    let s = Session::new(MULTI, 0, 0, 0);
    // SAFETY: the freshly compiled C function has this signature. The loaded
    // library and the source reference stay alive until the call returns.
    unsafe {
        let handle = dlopen(name.as_ptr(), 2);
        assert!(!handle.is_null());
        let func = dlsym(handle, c"file_contract".as_ptr());
        assert!(!func.is_null());
        let run: unsafe extern "C" fn(*const Api, Ptr) = std::mem::transmute(func);
        run(api(), s.0);
        assert_eq!(dlclose(handle), 0);
    }
    std::fs::remove_file(path).unwrap();
}
#[test]
fn sound_before_the_start_of_an_mp4_file() {
    let s = Session::new(MP4, 0, 0, 0);
    s.open().unwrap();
    let mut cuts = vec![];
    let mut p = Packet::new();
    // SAFETY: one reference, initialized output, each token returned once.
    while unsafe { ((*api()).read)(s.0, &mut p) } == OK {
        if p.track == 1 {
            cuts.push((p.pts, p.trim_start));
        }
        // SAFETY: as above.
        unsafe { ((*api()).free_packet)(p.token) };
    }
    assert_eq!(cuts[..2], [(-1024, 1024), (0, 0)]);
}

#[test]
fn file_window() {
    let s = Session::new(MKV, 0, 0, 0);
    s.open().unwrap();
    // SAFETY: the session holds a reference and the output has its size.
    assert_eq!(
        unsafe { ((*api()).window)(s.0, &mut Window::new()) },
        UNSUPPORTED
    );
}

#[test]
fn progressive_non_seekable_fmp4_reports_unknown_duration_and_plays() {
    let seekable = Session::new(FRAGMENTS, 0, 0, 0);
    seekable.open().unwrap();
    let expected = seekable.drain();
    assert!(!expected.is_empty());

    // Even when the container header states a duration, a non-seekable stream reports unknown.
    let known = Session::new(TABLE, 0, 0, 0).open().unwrap();
    assert_ne!(known.duration_us, i64::MIN);
    let non_seekable_mp4 = Session::input(TABLE, 0, 0, 0, true).open().unwrap();
    assert_eq!(non_seekable_mp4.duration_us, i64::MIN);

    // Forward-only non-seekable progressive fMP4 stream (Bale film-reading plan step 3).
    let prog = Session::input(FRAGMENTS, 0, 0, 0, true);
    let info = prog.open().unwrap();
    assert_eq!(info.duration_us, i64::MIN);
    assert_eq!(prog.drain(), expected);

    // Seeking on a non-seekable stream is refused with UNSUPPORTED.
    let mut landed = 0;
    // SAFETY: prog owns a live reference, landed is writable.
    assert_eq!(
        unsafe { ((*api()).seek)(prog.0, 500_000, 0, &mut landed) },
        UNSUPPORTED
    );

    // A cut connection mid-stream ends cleanly with NETWORK.
    let cut = Session::input(FRAGMENTS, 0, 0, NETWORK, true);
    cut.open().unwrap();
    cut.1.fail.store(cut.1.calls.load(SeqCst) + 1, SeqCst);
    while cut.read().is_ok() {}
    assert_eq!(cut.read(), Err(NETWORK));
}

#[test]
fn step4_mpeg2_primes_first_keyframe_and_delivers_all_packets() {
    let s = Session::new(MPEG2, 0, 0, 0);
    s.open().unwrap();
    let mut t = Track::new();
    // SAFETY: s owns a live reference, t is initialized.
    assert_eq!(unsafe { ((*api()).track)(s.0, 0, &mut t) }, OK);
    assert_eq!(t.codec, 5);
    assert_eq!(t.packaging, 0);
    assert_ne!(t.valid & 16384, 0);
    assert!(!t.first_keyframe.is_null() && t.first_keyframe_size > 0);
    // SAFETY: first_keyframe points to first_keyframe_size valid bytes until release.
    let primed = unsafe {
        std::slice::from_raw_parts(t.first_keyframe, t.first_keyframe_size as usize).to_vec()
    };

    // First delivered video packet matches the primed first_keyframe bytes verbatim.
    let mut p = Packet::new();
    // SAFETY: s owns a live reference, p is initialized.
    assert_eq!(unsafe { ((*api()).read)(s.0, &mut p) }, OK);
    assert_eq!(p.track, 0);
    assert_ne!(p.flags & 1, 0);
    // SAFETY: p.data points to p.size valid bytes until free_packet.
    let first_pkt = unsafe { std::slice::from_raw_parts(p.data, p.size as usize).to_vec() };
    // SAFETY: token came from read.
    unsafe { ((*api()).free_packet)(p.token) };
    assert_eq!(first_pkt, primed);
}

#[test]
fn step5_ts_m2ts_and_avi_open_and_deliver_packets() {
    for film in [TS_AVC, TS_MPEG2, M2TS] {
        let s = Session::new(film, 0, 0, 0);
        let info = s.open().unwrap();
        assert_eq!(info.container, 4);
        assert!(info.track_count >= 1);
        let pkts = s.drain();
        assert!(!pkts.is_empty());
    }
    // H.264 in AVI is intentionally refused (stays with FFmpeg per film-reading-plan.md §5).
    assert_eq!(
        Session::new(AVI_H264, 0, 0, 0).open().err(),
        Some(UNSUPPORTED)
    );
}

/// The film with all its times moved by `seconds`.
fn moved_ts(film: &[u8], seconds: u64) -> Vec<u8> {
    let mut film = film.to_vec();
    for packet in film.as_chunks_mut::<188>().0 {
        let head = match packet[3] >> 4 & 3 {
            1 => 4,
            3 => 5 + usize::from(packet[4]),
            _ => continue,
        };
        let Some(pes) = packet.get_mut(head..).filter(|p| p.len() >= 19) else {
            continue;
        };
        if !pes.starts_with(&[0, 0, 1]) || pes[3] < 0xc0 {
            continue;
        }
        for at in [9, 14]
            .into_iter()
            .take((pes[7] >> 6).count_ones() as usize)
        {
            let t = &mut pes[at..at + 5];
            let old = u64::from(t[0] >> 1 & 7) << 30
                | u64::from(t[1]) << 22
                | u64::from(t[2] >> 1) << 15
                | u64::from(t[3]) << 7
                | u64::from(t[4] >> 1);
            let new = old + seconds * 90_000;
            t[0] = t[0] & 0xf1 | (new >> 29) as u8 & 0x0e;
            t[1] = (new >> 22) as u8;
            t[2] = (new >> 14) as u8 | 1;
            t[3] = (new >> 7) as u8;
            t[4] = (new << 1) as u8 | 1;
        }
    }
    film
}

/// PKS-D32. Nobody can seek in a live stream, so its times may go on where its clock starts again.
/// A file keeps those that it has.
#[test]
fn a_new_clock_in_a_live_stream() {
    let film = [TS_AVC, &moved_ts(TS_AVC, 500)].concat();
    let highest_step = |forward| {
        let s = Session::input(&film, 0, 0, 0, forward);
        s.open().unwrap();
        let times: Vec<_> = (s.drain().iter())
            .filter(|p| p.0 == 0 && p.1 != i64::MIN)
            .map(|p| p.1)
            .collect();
        assert!(times.len() > 100);
        times.windows(2).map(|w| w[1] - w[0]).max().unwrap()
    };
    assert!(highest_step(false) > 490 * 90_000);
    assert!(highest_step(true) < 90_000);
}

/// MP4-D63, MKV-D59. The times of a film that can't be skipped in must not depend on how its bytes
/// arrive.
#[test]
fn a_read_that_ends_at_the_first_packets_changes_nothing() {
    let open = |film: &[u8], forward: bool, cut: usize| {
        let s = Session::input(film, 0, 0, 0, forward);
        s.1.cut.store(cut, SeqCst);
        let info = s.open().unwrap();
        let tracks: Vec<_> = (0..info.track_count)
            .map(|i| {
                let mut t = Track::new();
                // SAFETY: the session holds a reference and the output has its size.
                assert_eq!(unsafe { ((*api()).track)(s.0, i, &mut t) }, OK);
                (t.kind, t.start, t.fps_num, t.fps_den, t.valid)
            })
            .collect();
        ((info.zero_us, info.landed_us), tracks)
    };
    // Neither its pictures nor its sound begin at 0.
    let mut later = REORDERED_FRAGMENTS.to_vec();
    for at in 0..later.len() - 16 {
        if &later[at..at + 4] == b"tfdt" {
            assert_eq!(later[at + 4], 1, "64 bits");
            let ticks = u32::from_be_bytes(later[at + 12..at + 16].try_into().unwrap());
            later[at + 12..at + 16].copy_from_slice(&(ticks + 8000).to_be_bytes());
        }
    }
    let expected = open(&later, false, 0);
    assert!(expected.0.0 > 100_000 && expected.0.0 == expected.0.1);
    assert_eq!(expected.1[0].2, 24000);
    // The first cluster begins at 0.1 s.
    let place = |film: &[u8], what: &[u8]| film.windows(what.len()).position(|w| w == what);
    let mut later_mkv = MKV.to_vec();
    let cluster = place(MKV, &[0x1f, 0x43, 0xb6, 0x75]).unwrap();
    let time = place(&MKV[cluster..], &[0xe7, 0x81, 0]).unwrap();
    later_mkv[cluster + time + 2] = 100;
    assert_eq!(open(&later_mkv, false, 0).0, (100_000, 100_000));
    for film in [
        &later[..],
        REORDERED_FRAGMENTS,
        FRAGMENTS,
        &later_mkv,
        MULTI,
        HDR_IN_PICTURE,
    ] {
        let expected = open(film, false, 0);
        assert!(expected.1.iter().all(|t| t.1 != i64::MIN));
        let (first, data) = match place(film, b"moof") {
            Some(moof) => (moof - 4, place(film, b"mdat").unwrap() - 4),
            None => {
                let first = place(film, &[0x1f, 0x43, 0xb6, 0x75]).unwrap();
                (first, first + 40)
            }
        };
        let near = [first - 1, first, first + 7, first + 8, first + 14];
        for cut in near
            .into_iter()
            .chain([data - 8, data, data + 8, data + 99])
        {
            assert_eq!(open(film, true, cut), expected, "{cut}");
        }
    }
}
