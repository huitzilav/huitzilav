// SPDX-License-Identifier: MPL-2.0
//! A safe Rust host over the exported HLS functions, for the fuzzer and the benchmark.
//! It reaches the library only through the C entry points and checks the callback rules.
use super::*;

/// What a host does for the library. Kinds are `HUITZIL_HLS_PLAYLIST`, `HUITZIL_HLS_INIT` and `HUITZIL_HLS_MEDIA`.
pub trait HlsFetch {
    type Stream: ByteSource;
    /// `Ok(None)` answers `HUITZIL_HLS_UNCHANGED`.
    fn open(
        &mut self,
        kind: u32,
        uri: &str,
        range: Option<(u64, u64)>,
    ) -> Result<Option<Self::Stream>, IoError>;
    fn upcoming(&mut self, _uri: &str, _range: Option<(u64, u64)>) {}
}

struct Callbacks<F> {
    fetch: F,
    /// Streams open per request kind (`CAPI-D15`: at most one each).
    live: [u32; 4],
}
struct Open<S> {
    stream: S,
    kind: u32,
}

/// An open HLS handle together with its host.
pub struct HlsHost<F: HlsFetch> {
    pub(crate) handle: *mut Handle,
    callbacks: *mut Callbacks<F>,
}

/// The fields of a packet a benchmark looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostPacket {
    pub track: u32,
    pub pts: i64,
    pub size: u64,
    pub key: bool,
}

fn request<'a>(r: *const HlsRequest) -> (u32, &'a str, Option<(u64, u64)>) {
    // SAFETY: the library passes a live request with a terminated UTF-8 address during the callback.
    let (r, uri) = unsafe { (&*r, CStr::from_ptr((*r).uri)) };
    assert!((1..=3).contains(&r.kind));
    let range = (r.offset != 0 || r.len != u64::MAX).then_some((r.offset, r.len));
    (r.kind, uri.to_str().expect("addresses are UTF-8"), range)
}
extern "C" fn open<F: HlsFetch>(p: Ptr, r: *const HlsRequest, out: *mut HlsStream) -> i32 {
    // SAFETY: HlsHost keeps the callbacks alive until destroy returned, and calls never overlap.
    let host = unsafe { &mut *p.cast::<Callbacks<F>>() };
    let (kind, uri, range) = request(r);
    let stream = match host.fetch.open(kind, uri, range) {
        Ok(Some(stream)) => stream,
        Ok(None) => return 1,
        Err(_) => return -1,
    };
    host.live[kind as usize] += 1;
    assert_eq!(
        host.live[kind as usize], 1,
        "one open stream per request kind"
    );
    // SAFETY: the library grants a writable, initialized descriptor.
    let out = unsafe { &mut *out };
    out.size = stream.size().unwrap_or(u64::MAX);
    out.flags = stream.seekable().into();
    out.opaque = Box::into_raw(Box::new(Open { stream, kind })).cast();
    0
}
extern "C" fn read<F: HlsFetch>(_: Ptr, s: Ptr, off: u64, b: *mut u8, len: u64) -> i64 {
    // SAFETY: s is the live box from open, b is an exclusive buffer of len initialized bytes.
    let (s, b) = unsafe {
        (
            &mut *s.cast::<Open<F::Stream>>(),
            std::slice::from_raw_parts_mut(b, len as usize),
        )
    };
    s.stream.read_at(off, b).map_or(-1, |n| n as i64)
}
extern "C" fn close<F: HlsFetch>(p: Ptr, s: Ptr) {
    // SAFETY: the library closes each stream from open once, and p is live as in open.
    let (host, s) = unsafe {
        (
            &mut *p.cast::<Callbacks<F>>(),
            Box::from_raw(s.cast::<Open<F::Stream>>()),
        )
    };
    host.live[s.kind as usize] -= 1;
}
extern "C" fn upcoming<F: HlsFetch>(p: Ptr, r: *const HlsRequest) {
    // SAFETY: as in open.
    let host = unsafe { &mut *p.cast::<Callbacks<F>>() };
    let (kind, uri, range) = request(r);
    assert_eq!(kind, 3, "only media segments are announced");
    host.fetch.upcoming(uri, range);
}

impl<F: HlsFetch> HlsHost<F> {
    /// Opens through `huitzil_open_hls` with the engine's heap allocator. The error is the status code.
    pub fn open(
        uri: &str,
        fetch: F,
        start_hint: Option<i64>,
        seek_tolerance_us: u64,
    ) -> Result<Self, i32> {
        let uri = CString::new(uri).map_err(|_| Status::Arg as i32)?;
        let mut host = Self {
            handle: ptr::null_mut(),
            callbacks: Box::into_raw(Box::new(Callbacks {
                fetch,
                live: [0; 4],
            })),
        };
        let io = HlsIo {
            struct_size: size_of::<HlsIo>() as _,
            opaque: host.callbacks.cast(),
            open: Some(open::<F>),
            read_at: Some(read::<F>),
            close: Some(close::<F>),
            upcoming: Some(upcoming::<F>),
            ..Default::default()
        };
        let config = Config {
            struct_size: size_of::<Config>() as _,
            seek_tolerance_us,
            flags: 4 | if start_hint.is_some() { 2 } else { 0 },
            start_time_us: start_hint.unwrap_or(0),
            ..Default::default()
        };
        match huitzil_open_hls(uri.as_ptr(), &io, ptr::null(), &config, &mut host.handle) {
            0 => Ok(host),
            status => Err(status),
        }
    }

    /// Index of the first video track.
    pub fn video_track(&self) -> Option<u32> {
        (0u32..)
            .map_while(|i| {
                let mut t = Track {
                    struct_size: size_of::<Track>() as _,
                    ..Default::default()
                };
                (huitzil_track_info(self.handle, i, &mut t) == 0).then_some((i, t.kind))
            })
            .find(|&(_, kind)| kind == 1)
            .map(|(i, _)| i)
    }

    /// Reads and frees the next packet, or returns `None` at the end.
    pub fn read(&mut self) -> Result<Option<HostPacket>, i32> {
        let mut p = Packet {
            struct_size: size_of::<Packet>() as _,
            ..Default::default()
        };
        match huitzil_read_packet(self.handle, &mut p) {
            0 => {}
            1 => return Ok(None),
            status => return Err(status),
        }
        let packet = HostPacket {
            track: p.track,
            pts: p.pts,
            size: p.size,
            key: p.flags & 1 != 0,
        };
        assert_eq!(huitzil_packet_free(self.handle, &mut p), 0);
        Ok(Some(packet))
    }

    /// The stream's start on the packet clock.
    pub fn start_us(&self) -> i64 {
        let mut info = HlsInfo {
            struct_size: size_of::<HlsInfo>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_hls_get_info(self.handle, &mut info), 0);
        info.start_us
    }

    /// Change the tolerance before the next seek.
    pub fn set_seek_tolerance_us(&mut self, tolerance_us: u64) {
        assert_eq!(huitzil_hls_set_seek_tolerance(self.handle, tolerance_us), 0);
    }

    /// Seeks and returns the landing time.
    pub fn seek(&mut self, time_us: i64) -> Result<i64, i32> {
        let mut landed = 0;
        match huitzil_seek(self.handle, time_us, 0, &mut landed) {
            0 => Ok(landed),
            status => Err(status),
        }
    }
}
impl<F: HlsFetch> Drop for HlsHost<F> {
    fn drop(&mut self) {
        assert_eq!(huitzil_destroy(self.handle), 0);
        // SAFETY: allocated in open. No callback runs after destroy.
        let callbacks = unsafe { Box::from_raw(self.callbacks) };
        assert_eq!(callbacks.live, [0; 4], "every open stream was closed");
    }
}
