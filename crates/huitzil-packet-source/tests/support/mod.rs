// SPDX-License-Identifier: MPL-2.0
use crate::{huitzil_packet_source_get_api, types::*};
use std::{
    collections::{HashMap, VecDeque},
    ffi::{CStr, c_char},
    ptr,
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

pub fn api() -> &'static Api {
    // SAFETY: static version two table.
    unsafe { &*huitzil_packet_source_get_api(2) }
}
#[derive(Default)]
pub struct Script {
    pub files: HashMap<String, Vec<u8>>,
    pub lists: VecDeque<Vec<u8>>,
    pub block: Option<(&'static str, u32, u64)>,
    pub fail_open: Option<(u32, u64, i32)>,
    pub fail: Option<(u32, u64, i64)>,
    pub blocked: bool,
    pub off: bool,
    pub worker: Option<std::thread::ThreadId>,
    pub interrupts: Vec<bool>,
    pub released: usize,
    pub opened: usize,
    pub closed: usize,
    pub requests: Vec<String>,
    pub media: Vec<(u32, u64)>,
    pub reloads: usize,
    pub asked: Vec<std::time::Instant>,
    pub outage: usize,
    pub wrong: bool,
    pub short: usize,
}
impl Script {
    pub fn vod(kind: &str) -> Self {
        let mut s = Self {
            short: 1024,
            ..Default::default()
        };
        for file in std::fs::read_dir(format!("../huitzil-hls/tests/fixtures/{kind}_vod"))
            .unwrap()
            .flatten()
        {
            let name = file.file_name().into_string().unwrap();
            if !name.ends_with(".json") {
                s.files.insert(name, std::fs::read(file.path()).unwrap());
            }
        }
        s
    }
    pub fn growing(&mut self, n: usize) -> Vec<u8> {
        let text = String::from_utf8(self.files["index.m3u8"].clone())
            .unwrap()
            .replace("VOD", "EVENT");
        text.lines()
            .take_while(|l| !l.starts_with("#EXT-X-ENDLIST"))
            .collect::<Vec<_>>()
            .iter()
            .take(text.lines().count() - 1 - (3 - n) * 2)
            .map(|l| format!("{l}\n"))
            .collect::<String>()
            .into_bytes()
    }
}
#[derive(Default)]
pub struct Context(Mutex<Script>, Condvar);
impl Context {
    pub fn lock(&self) -> MutexGuard<'_, Script> {
        self.0.lock().unwrap()
    }
    pub fn wait(&self, f: impl Fn(&Script) -> bool) {
        let (g, _) = self
            .1
            .wait_timeout_while(self.lock(), Duration::from_secs(4), |s| !f(s))
            .unwrap();
        if !f(&g) {
            let requests = g.requests.clone();
            drop(g);
            panic!("event timeout, requests {requests:?}");
        }
    }
    fn event(&self, op: &str, k: u32, seq: u64) -> bool {
        let mut g = self.lock();
        if g.block == Some((op, k, seq)) {
            g.block = None;
            g.blocked = true;
            self.1.notify_all();
            while g.blocked && !g.off {
                g = self.1.wait(g).unwrap()
            }
            g.blocked = false
        }
        g.off
    }
}
struct Stream {
    bytes: Vec<u8>,
    pos: usize,
    k: u32,
    seq: u64,
}
fn context<'a>(p: Ptr) -> &'a Context {
    // SAFETY: session keeps its boxed context alive through released.
    unsafe { &*p.cast::<Context>() }
}
extern "C" fn open(p: Ptr, r: *const Request, out: *mut Ptr) -> i32 {
    let c = context(p);
    // SAFETY: request and terminated name live for open.
    let (r, name) = unsafe { (&*r, CStr::from_ptr((*r).uri).to_string_lossy().into_owned()) };
    if c.event("open", r.kind, r.sequence) {
        return -1;
    }
    let mut g = c.lock();
    if let Some((kind, seq, code)) = g.fail_open
        && r.kind == kind
        && r.sequence == seq
    {
        g.fail_open = None;
        return code;
    }
    g.worker = Some(std::thread::current().id());
    g.requests.push(name.clone());
    let key = name.rsplit('/').next().unwrap();
    if r.list != u32::from(key.contains("-audio")) {
        g.wrong = true;
    }
    if r.kind == 3 {
        g.media.push((r.list, r.sequence));
    }
    let bytes = if r.kind == 1 {
        g.reloads += 1;
        g.asked.push(std::time::Instant::now());
        if g.reloads == g.outage {
            // Simulate elapsed request time, independent of thread scheduling.
            g =
                c.1.wait_timeout_while(g, Duration::from_millis(125), |s| !s.off)
                    .unwrap()
                    .0;
        }
        c.1.notify_all();
        if g.lists.len() > 1 {
            g.lists.pop_front().unwrap()
        } else {
            g.lists.front().unwrap_or(&g.files[key]).clone()
        }
    } else {
        if !name.starts_with("redirect/") {
            g.wrong = true
        }
        let Some(data) = g.files.get(key) else {
            return -44;
        };
        let start = r.offset as usize;
        let end = if r.len == u64::MAX {
            data.len()
        } else {
            start + r.len as usize
        };
        data[start..end].to_vec()
    };
    g.opened += 1;
    // SAFETY: engine owns the stream until close.
    unsafe {
        out.write(
            Box::into_raw(Box::new(Stream {
                bytes,
                pos: 0,
                k: r.kind,
                seq: r.sequence,
            }))
            .cast(),
        )
    }
    0
}
extern "C" fn read(p: Ptr, s: Ptr, dst: *mut u8, len: u64) -> i64 {
    let c = context(p);
    // SAFETY: one worker owns the open stream.
    let s = unsafe { &mut *s.cast::<Stream>() };
    if s.k == 1 && c.lock().reloads > 1 && c.event("reload", 1, 0) {
        return -1;
    }
    if c.event("read", s.k, s.seq) {
        return -1;
    }
    if s.pos >= s.bytes.len() / 2 && c.event("half", s.k, s.seq) {
        return -1;
    }
    let g = c.lock();
    if let Some((k, seq, code)) = g.fail
        && s.k == k
        && s.seq == seq
        && s.pos >= s.bytes.len() / 2
    {
        return code;
    }
    let n = (len as usize).min(g.short).min(s.bytes.len() - s.pos);
    // SAFETY: output holds len bytes, separate from fixture.
    unsafe { ptr::copy_nonoverlapping(s.bytes.as_ptr().add(s.pos), dst, n) }
    s.pos += n;
    n as _
}
extern "C" fn final_uri(p: Ptr, _: Ptr) -> *const c_char {
    context(p).event("uri", 1, 0);
    if context(p)
        .lock()
        .requests
        .last()
        .unwrap()
        .starts_with("redirect/")
    {
        ptr::null()
    } else {
        c"redirect/index.m3u8".as_ptr()
    }
}
extern "C" fn close(p: Ptr, s: Ptr) {
    // SAFETY: consumes the stream created by open exactly once.
    let s = unsafe { Box::from_raw(s.cast::<Stream>()) };
    let c = context(p);
    c.event("close", s.k, s.seq);
    c.lock().closed += 1
}
extern "C" fn interrupt(p: Ptr, on: i32) {
    let c = context(p);
    let mut g = c.lock();
    if g.worker == Some(std::thread::current().id()) {
        g.wrong = true
    }
    g.off = on != 0;
    g.interrupts.push(on != 0);
    c.1.notify_all()
}
extern "C" fn released(p: Ptr) {
    let c = context(p);
    let mut g = c.lock();
    g.released += 1;
    c.1.notify_all()
}
/// One reference to a source.
pub struct Film {
    pub p: Ptr,
}
// SAFETY: scoped tests serialize read/seek, other calls are concurrent by contract.
unsafe impl Sync for Film {}
// SAFETY: as above.
unsafe impl Send for Film {}
/// A film over the calls of a test host.
pub struct Session {
    film: Film,
    pub ctx: Box<Context>,
}
impl std::ops::Deref for Session {
    type Target = Film;
    fn deref(&self) -> &Film {
        &self.film
    }
}
impl Session {
    pub fn new(script: Script, config: Config) -> Self {
        let ctx = Box::new(Context(Mutex::new(script), Condvar::new()));
        let net = Net {
            ctx: ptr::from_ref(&*ctx).cast_mut().cast(),
            open: Some(open),
            read: Some(read),
            final_uri: Some(final_uri),
            close: Some(close),
            interrupt: Some(interrupt),
            released: Some(released),
            ..Net::new()
        };
        let mut p = ptr::null_mut();
        // SAFETY: descriptors valid until copied, context stays boxed until release.
        assert_eq!(
            unsafe { (api().create)(c"index.m3u8".as_ptr(), &net, &config, &mut p) },
            OK
        );
        let film = Film { p };
        Self { film, ctx }
    }
}
impl Film {
    pub fn info(&self) -> Result<Info, i32> {
        let mut i = Info::new();
        // SAFETY: session holds a reference, output has size.
        match unsafe { (api().wait_open)(self.p, &mut i) } {
            OK => Ok(i),
            e => Err(e),
        }
    }
    pub fn window(&self) -> Result<Window, i32> {
        let mut w = Window::new();
        // SAFETY: session holds a reference and w is initialized.
        match unsafe { (api().window)(self.p, &mut w) } {
            OK => Ok(w),
            e => Err(e),
        }
    }
    pub fn track(&self, n: u32) -> Track {
        let mut t = Track::new();
        // SAFETY: caller keeps session alive while using track pointers.
        assert_eq!(unsafe { (api().track)(self.p, n, &mut t) }, OK);
        t
    }
    pub fn read(&self) -> Result<Packet, i32> {
        let mut p = Packet::new();
        // SAFETY: single consumer with initialized output.
        match unsafe { (api().read)(self.p, &mut p) } {
            OK => Ok(p),
            e => Err(e),
        }
    }
    pub fn seek(&self, t: i64, tol: u64) -> Result<i64, i32> {
        let mut l = 0;
        // SAFETY: single consumer with live output.
        match unsafe { (api().seek)(self.p, t, tol, &mut l) } {
            OK => Ok(l),
            e => Err(e),
        }
    }
    pub fn state(&self) -> State {
        let mut s = State::new();
        // SAFETY: session owns reference and writable state.
        unsafe { (api().state)(self.p, &mut s) }
        s
    }
    pub fn cancel(&self) {
        // SAFETY: session owns a live reference.
        unsafe { (api().cancel)(self.p) }
    }
    pub fn drain(&self) -> (Vec<Sample>, i32) {
        let mut v = vec![];
        loop {
            match self.read() {
                Ok(p) => v.push(sample(p)),
                Err(e) => return (v, e),
            }
        }
    }
}
impl Drop for Film {
    fn drop(&mut self) {
        // SAFETY: consumes the reference of create once.
        unsafe { (api().release)(std::mem::replace(&mut self.p, ptr::null_mut())) }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        // Wait for the callback before the context goes.
        drop(Film {
            p: std::mem::replace(&mut self.film.p, ptr::null_mut()),
        });
        self.ctx.wait(|g| g.released > 0);
        let g = self.ctx.lock();
        assert_eq!(g.released, 1);
        assert_eq!(g.opened, g.closed);
        assert!(!g.wrong);
    }
}
pub type Sample = (u32, u32, i64, i64, i64, Vec<u8>);
pub fn sample(p: Packet) -> Sample {
    // SAFETY: successful read transfers storage through free_packet.
    unsafe {
        let bytes = if p.size == 0 {
            assert!(p.data.is_null() && p.token.is_null());
            vec![]
        } else {
            assert_eq!(p.data.addr() % 64, 0);
            let data = std::slice::from_raw_parts_mut(p.data, p.size as usize + 64);
            let (body, pad) = data.split_at_mut(p.size as usize);
            assert_eq!(pad, [0; 64]);
            let copy = body.to_vec();
            body[0] ^= 1;
            copy
        };
        (api().free_packet)(p.token);
        (p.track, p.flags, p.pts, p.dts, p.duration, bytes)
    }
}

impl Context {
    pub fn no_reload(&self, n: usize) {
        let (g, _) = self
            .1
            .wait_timeout_while(self.lock(), crate::waiting::TIMING.maximum * 3, |s| {
                s.reloads == n
            })
            .unwrap();
        assert_eq!(g.reloads, n);
    }
    pub fn resume(&self) {
        self.lock().blocked = false;
        self.1.notify_all()
    }
}

// The live and sound fixtures list each segment as three lines, with an explicit byte range.
pub fn snapshot(list: &[u8], first: usize, end: usize, ended: bool) -> Vec<u8> {
    let text = std::str::from_utf8(list).unwrap();
    let (header, segments) = text.split_once("#EXTINF:").unwrap();
    let mut out = header.replace("SEQUENCE:0", &format!("SEQUENCE:{}", 100 + first));
    for seg in segments.split("#EXTINF:").skip(first).take(end - first) {
        out.push_str("#EXTINF:");
        out.push_str(seg.trim_end_matches("#EXT-X-ENDLIST\n"));
    }
    if ended {
        out.push_str("#EXT-X-ENDLIST\n")
    }
    out.into_bytes()
}
impl Script {
    pub fn film(format: &str) -> Self {
        let mut s = Self {
            short: 317,
            ..Default::default()
        };
        // The live TS fixture has 16 kHz ADTS, which PKS-D06 refuses.
        let (dir, format, ext) = if format == "fmp4" {
            ("live", "fmp4", "m4s")
        } else {
            ("sound", "mpegts-video", "ts")
        };
        for name in [format!("{format}.m3u8"), format!("{format}.{ext}")] {
            let bytes = std::fs::read(format!("../huitzil-hls/tests/{dir}/{name}")).unwrap();
            s.files.insert(
                if name.ends_with("m3u8") {
                    "index.m3u8".into()
                } else {
                    name
                },
                bytes,
            );
        }
        s
    }
    pub fn slide(&mut self, end: usize, ended: bool) {
        self.lists
            .push_back(snapshot(&self.files["index.m3u8"], end - 5, end, ended));
    }
}
