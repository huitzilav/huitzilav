// SPDX-License-Identifier: MPL-2.0
//! PKS-D22. The index of a film arrives after its header.
use huitzil_core::{ByteSource, IoError, TransportHint};
use huitzil_packet_source::{FileConfig, FileFormat, api, file_source, types::*};
use std::{
    ops::Range,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

const FILM: &[u8] = include_bytes!("../../huitzil-container/tests/fixtures/mkv/mkv_h264_aac.mkv");
const START: i64 = 1_300_000;
const LANDING: i64 = 1_200_000;

#[derive(Default)]
struct State {
    /// What has yet to arrive.
    missing: Range<u64>,
    /// Reading there fails instead of waiting.
    lost: bool,
    stopped: bool,
    /// Somebody waits for it.
    waited_for: bool,
    landings: Vec<u64>,
}
#[derive(Default)]
struct Line(Mutex<State>, Condvar);
impl Line {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
    fn change(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.1.notify_all();
    }
    fn until(&self, what: &str, done: impl Fn(&State) -> bool) {
        let limit = Duration::from_secs(20);
        let wait = self.1.wait_timeout_while(self.state(), limit, |s| !done(s));
        assert!(!wait.unwrap().1.timed_out(), "{what}");
    }
}
struct Input(Arc<Line>);
impl ByteSource for Input {
    fn read_at(&mut self, at: u64, out: &mut [u8]) -> Result<usize, IoError> {
        let mut s = self.0.state();
        loop {
            if s.stopped {
                return Err(IoError::Interrupted);
            }
            if !s.missing.contains(&at) {
                break;
            }
            if s.lost {
                return Err(IoError::Other("lost".into()));
            }
            s.waited_for = true;
            self.0.1.notify_all();
            s = self.0.1.wait(s).unwrap();
        }
        let end = match s.missing.start > at {
            true => s.missing.start.min(FILM.len() as u64),
            false => FILM.len() as u64,
        };
        let bytes = FILM.get(at as usize..end as usize).unwrap_or_default();
        let n = bytes.len().min(out.len());
        out[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(FILM.len() as _)
    }
    fn seekable(&self) -> bool {
        true
    }
    fn resident(&self, at: u64, len: u64) -> bool {
        let missing = &self.0.state().missing;
        at + len <= missing.start || at >= missing.end
    }
    fn hint(&mut self, hint: TransportHint) {
        if let TransportHint::Landing { offset, .. } = hint {
            self.0.change(|s| s.landings.push(offset));
        }
    }
}
struct Session(Ptr, Arc<Line>);
// SAFETY: every function of the table can be called on any thread.
unsafe impl Sync for Session {}
impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: owns one live reference.
        unsafe { ((*api()).release)(self.0) }
    }
}
impl Session {
    fn new(missing: Range<u64>) -> Self {
        let line = Arc::new(Line::default());
        line.change(|s| s.missing = missing);
        let signal = line.clone();
        let config = FileConfig {
            format: FileFormat::Mkv,
            start_us: START,
            subtitle_track: None,
        };
        let interrupt = move |on| signal.change(|s| s.stopped = on);
        Self(
            file_source(Input(line.clone()), interrupt, config).unwrap(),
            line,
        )
    }
    /// A film whose index is missing, opened.
    fn late() -> Self {
        let index = FILM.windows(4).rposition(|w| w == [0x1c, 0x53, 0xbb, 0x6b]);
        let s = Self::new(index.unwrap() as u64..FILM.len() as u64);
        let info = s.open();
        assert_eq!(
            (info.landed_us, info.list_position_us),
            (i64::MIN, i64::MIN)
        );
        assert_eq!((info.zero_us, info.track_count), (0, 2));
        s
    }
    fn open(&self) -> Info {
        let mut i = Info::new();
        // SAFETY: one reference, initialized writable output.
        assert_eq!(unsafe { ((*api()).wait_open)(self.0, &mut i) }, OK);
        i
    }
    fn interrupt(&self, on: bool) {
        // SAFETY: one reference.
        unsafe { ((*api()).interrupt_read)(self.0, on.into()) }
    }
    fn seek(&self, to: i64) -> Result<i64, i32> {
        let mut landed = 0;
        // SAFETY: one reference, landed is writable.
        match unsafe { ((*api()).seek)(self.0, to, 0, &mut landed) } {
            OK => Ok(landed),
            code => Err(code),
        }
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
        let packets: Vec<_> = std::iter::from_fn(|| self.read().ok()).collect();
        assert_eq!(self.read(), Err(END));
        packets
    }
    fn arrive(&self) {
        self.1.change(|s| s.missing = 0..0);
    }
    fn waits(&self) {
        self.1.until("nobody waits for the index", |s| s.waited_for);
    }
}
/// What an opening delivers that finds everything there.
fn expected() -> Vec<(u32, i64, u64)> {
    let s = Session::new(0..0);
    assert_eq!(s.open().landed_us, LANDING);
    s.drain()
}

#[test]
fn the_landing_loads_before_the_first_read() {
    let s = Session::late();
    s.waits();
    assert!(s.1.state().landings.is_empty());
    s.arrive();
    s.1.until("the landing wasn't announced", |s| !s.landings.is_empty());
    let packets = s.drain();
    let picture = packets.iter().find(|p| p.0 == 0).unwrap();
    assert_eq!(picture.1 * 1000, LANDING);
    assert_eq!(packets, expected());
}

#[test]
fn the_first_read_may_come_first() {
    for _ in 0..50 {
        let s = Session::late();
        let packets = std::thread::scope(|scope| {
            let reader = scope.spawn(|| s.drain());
            s.waits();
            s.arrive();
            reader.join().unwrap()
        });
        assert_eq!(packets, expected());
    }
}

#[test]
fn an_interrupt_leaves_the_landing_for_the_next_read() {
    let s = Session::late();
    s.waits();
    s.interrupt(true);
    assert_eq!(s.read(), Err(INTERRUPTED));
    s.interrupt(false);
    s.arrive();
    assert_eq!(s.drain(), expected());
}

#[test]
fn a_skip_replaces_the_landing() {
    let s = Session::late();
    s.arrive();
    assert_eq!(s.seek(500_000), Ok(400_000));
    let packets = s.drain();
    assert_eq!(packets.iter().find(|p| p.0 == 0).unwrap().1, 400);
}

/// Players often stop pending reads for a moment and then skip to the place they opened at.
#[test]
fn a_skip_after_a_short_interrupt() {
    for _ in 0..50 {
        let s = Session::late();
        s.waits();
        s.interrupt(true);
        s.interrupt(false);
        let landed = std::thread::scope(|scope| {
            let skip = scope.spawn(|| s.seek(START));
            s.arrive();
            skip.join().unwrap()
        });
        assert_eq!(landed, Ok(LANDING));
        assert_eq!(s.drain(), expected());
    }
}

#[test]
fn a_lost_index_shows_in_the_first_read() {
    let s = Session::late();
    s.1.change(|s| s.lost = true);
    assert_eq!(s.read(), Err(NETWORK));
}

#[test]
fn the_last_release_ends_the_wait() {
    let s = Session::late();
    s.waits();
    let line = Arc::downgrade(&s.1);
    drop(s);
    for _ in 0..2000 {
        if line.strong_count() == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the source is still there");
}
