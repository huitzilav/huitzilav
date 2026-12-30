// SPDX-License-Identifier: MPL-2.0
//! CAPI-D15–17. Synchronous host requests and HLS handle dispatch.
use super::*;
use huitzil_hls::{
    Error as HlsError, FetchedPlaylist, HlsDemuxer, RequestKind, SegmentFetcher, SegmentRequest,
};
use std::ffi::CString;

impl From<HlsError> for Status {
    fn from(error: HlsError) -> Self {
        match error {
            HlsError::Io(e) => e.into(),
            HlsError::Alloc(_) => Self::Memory,
            HlsError::InvalidPlaylist(_) | HlsError::Container { .. } => Self::Data,
            HlsError::Unsupported(_) => Self::Unsupported,
            HlsError::NotReady => Self::NotReady,
            HlsError::NoMedia => Self::NoMedia, // CAPI-D22
            HlsError::BehindWindow => Self::BehindWindow,
            HlsError::Restarted | HlsError::TrackMismatch => Self::Mismatch,
            HlsError::LimitExceeded { .. } => Self::Limit,
        }
    }
}

mod parts;
pub(crate) use parts::{Owner, Parts};

pub(crate) struct Host {
    io: HlsIo,
    list: u32,
    flag: Arc<AtomicBool>,
    stats: Rc<Cell<Counters>>,
    // SegmentFetcher can only return IoError. Keep richer adapter failures
    // through the current operation, even when the loader sanitizes its text.
    failure: Rc<Cell<Option<Status>>>,
}
impl Host {
    fn fail(&self, status: Status) -> IoError {
        self.failure.set(Some(status));
        IoError::Other("HLS request failed".into())
    }
    fn result<T>(&self, result: Result<T, HlsError>) -> Result<T, Status> {
        let failure = self.failure.take();
        result.map_err(|e| match e {
            HlsError::Io(IoError::Other(_)) => failure.unwrap_or_else(|| e.into()),
            _ => e.into(),
        })
    }
    fn poll(&self) -> Result<(), IoError> {
        if self.flag.load(Ordering::Relaxed) {
            return Err(IoError::Interrupted);
        }
        if self.io.abort.is_some_and(|f| f(self.io.opaque) != 0) {
            return Err(IoError::Aborted);
        }
        if self.flag.load(Ordering::Relaxed) {
            return Err(IoError::Interrupted);
        }
        Ok(())
    }
    fn open(
        self: &Rc<Self>,
        uri: &str,
        mut request: HlsRequest,
        reload: bool,
    ) -> Result<Option<Stream>, IoError> {
        let uri = CString::new(uri).map_err(|_| self.fail(Status::Data))?;
        request.list = self.list;
        request.uri = uri.as_ptr();
        let mut desc = HlsStream {
            struct_size: size_of::<HlsStream>() as _,
            size: u64::MAX,
            ..Default::default()
        };
        self.poll()?;
        let status = self.io.open.unwrap()(self.io.opaque, &request, &mut desc);
        // Own the close obligation before polling or checking any fields.
        let stream = (status == 0).then(|| Stream {
            host: self.clone(),
            desc,
            end: 0,
        });
        self.poll()?;
        if reload && status == 1 {
            return Ok(None);
        }
        let stream = stream.ok_or_else(|| self.fail(Status::Io))?;
        if descriptor(&desc).is_err() || desc.flags > 1 {
            return Err(self.fail(Status::Io));
        }
        Ok(Some(stream))
    }
    fn playlist(
        self: &Rc<Self>,
        uri: &str,
        reload: bool,
        limits: &Limits,
    ) -> Result<Option<FetchedPlaylist>, IoError> {
        let request = HlsRequest {
            struct_size: size_of::<HlsRequest>() as _,
            kind: 1,
            len: u64::MAX,
            ..Default::default()
        };
        let Some(mut stream) = self.open(uri, request, reload)? else {
            return Ok(None);
        };
        let effective_uri = if stream.desc.uri.is_null() {
            None
        } else {
            // SAFETY: The host keeps this terminated string live until close.
            let s = unsafe { CStr::from_ptr(stream.desc.uri) }
                .to_str()
                .map_err(|_| self.fail(Status::Io))?;
            if s.len() > limits.max_hls_line_bytes {
                return Err(self.fail(Status::Limit));
            }
            let mut copy = String::new();
            copy.try_reserve(s.len())
                .map_err(|_| self.fail(Status::Memory))?;
            copy.push_str(s);
            Some(copy)
        };
        let mut bytes = Vec::new();
        let mut buf = [0; 8192];
        loop {
            let remaining = limits.max_hls_playlist_bytes - bytes.len() as u64;
            let len = remaining.saturating_add(1).min(buf.len() as u64) as usize;
            let n = stream.read_at(bytes.len() as u64, &mut buf[..len])?;
            if n == 0 {
                break;
            }
            if n as u64 > remaining {
                return Err(self.fail(Status::Limit));
            }
            bytes
                .try_reserve(n)
                .map_err(|_| self.fail(Status::Memory))?;
            bytes.extend_from_slice(&buf[..n]);
        }
        Ok(Some(FetchedPlaylist {
            bytes,
            effective_uri,
        }))
    }
}

pub(super) struct Stream {
    host: Rc<Host>,
    desc: HlsStream,
    end: u64,
}
impl Drop for Stream {
    fn drop(&mut self) {
        let io = self.host.io;
        io.close.unwrap()(io.opaque, self.desc.opaque);
    }
}
impl ByteSource for Stream {
    fn size(&self) -> Option<u64> {
        (self.desc.size != u64::MAX).then_some(self.desc.size)
    }
    fn seekable(&self) -> bool {
        self.desc.flags == 1
    }
    fn aborted(&self) -> bool {
        self.host.poll().is_err()
    }
    fn read_at(&mut self, off: u64, b: &mut [u8]) -> Result<usize, IoError> {
        self.host.poll()?;
        if !self.seekable() && off != self.end {
            return Err(IoError::UnexpectedEof);
        }
        let io = self.host.io;
        let n = io.read_at.unwrap()(
            io.opaque,
            self.desc.opaque,
            off,
            b.as_mut_ptr(),
            b.len() as u64,
        );
        let mut stats = self.host.stats.get();
        stats.reads = stats.reads.saturating_add(1);
        let valid = n >= 0 && n as u64 <= b.len() as u64;
        if valid {
            stats.bytes_read = stats.bytes_read.saturating_add(n as u64)
        }
        self.host.stats.set(stats);
        self.host.poll()?;
        if !valid {
            return Err(IoError::Other("read callback failed".into()));
        }
        self.end = off.checked_add(n as u64).ok_or(IoError::UnexpectedEof)?;
        Ok(n as usize)
    }
}

impl HlsRequest {
    fn segment(req: &SegmentRequest<'_>) -> Self {
        let (offset, len) = req.byte_range.unwrap_or((0, u64::MAX));
        let (kind, sequence) = match req.kind {
            RequestKind::Init => (2, 0),
            RequestKind::Media { sequence } => (3, sequence),
        };
        Self {
            struct_size: size_of::<Self>() as _,
            kind,
            sequence,
            offset,
            len,
            ..Default::default()
        }
    }
}
pub(super) struct Fetcher {
    host: Rc<Host>,
    playlist_uri: String,
    reload_uri: Option<String>,
    limits: Limits,
}
impl SegmentFetcher for Fetcher {
    type Source = Stream;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Stream, IoError> {
        self.host
            .open(req.uri, HlsRequest::segment(req), false)?
            .ok_or(IoError::UnexpectedEof)
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        let io = self.host.io;
        if let Some(f) = io.upcoming
            && let Ok(uri) = CString::new(req.uri)
        {
            f(
                io.opaque,
                &HlsRequest {
                    list: self.host.list,
                    uri: uri.as_ptr(),
                    ..HlsRequest::segment(req)
                },
            );
        }
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        Ok(self
            .host
            .playlist(&self.playlist_uri, true, &self.limits)?
            .map(|p| {
                self.reload_uri = p.effective_uri;
                p.bytes
            }))
    }
    fn reload_uri(&self) -> Option<&str> {
        self.reload_uri.as_deref()
    }
}

pub(super) struct Playback {
    host: Owner,
    pub demux: HlsDemuxer<Parts, Pool>,
}
impl Playback {
    pub fn aborted(&self) -> bool {
        self.host.poll().is_err()
    }
    pub fn read_packet(&mut self) -> Result<Option<huitzil_core::Packet>, Status> {
        self.host.result(self.demux.read_packet())
    }
    pub fn seek(&mut self, time: i64) -> Result<SeekOutcome, Status> {
        self.host.result(self.demux.seek(time))
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_open_hls(
    uri: *const c_char,
    io: *const HlsIo,
    a: *const Allocator,
    c: *const Config,
    out: *mut *mut Handle,
) -> i32 {
    guard(|| {
        check(out)?;
        check(uri)?;
        // SAFETY: The caller supplies a terminated string for this call.
        let uri = unsafe { CStr::from_ptr(uri) }
            .to_str()
            .map_err(|_| Status::Arg)?;
        let io = input(io)?;
        if io.flags & !crate::ffi::HUITZIL_HLS_SEPARATE_AUDIO != 0
            || io.open.is_none()
            || io.close.is_none()
            || io.read_at.is_none()
        {
            return Err(Status::Arg);
        }
        let context = OpenContext::new(a, c)?;
        if !matches!(context.config.format, 0 | HLS) {
            return Err(Status::Arg);
        }
        let host = Rc::new(Host {
            io,
            list: 0,
            flag: context.flag.clone(),
            stats: context.stats.clone(),
            failure: Default::default(),
        });
        let limits = Limits::default();
        let asked = std::time::Instant::now();
        let (loaded, sound) = if io.flags == 0 {
            let loaded = host.result(huitzil_hls::load_media_playlist(uri, &limits, |uri| {
                host.playlist(uri, false, &limits)?
                    .ok_or(IoError::UnexpectedEof)
            }))?;
            (loaded, None)
        } else {
            let mut loader = Lists {
                main: host.clone(),
                sound: Rc::new(Host {
                    io,
                    list: 1,
                    flag: host.flag.clone(),
                    stats: host.stats.clone(),
                    failure: host.failure.clone(),
                }),
                limits,
            };
            let (loaded, sound) =
                host.result(huitzil_hls::load_with_sound(uri, &limits, &mut loader))?;
            (
                loaded,
                sound.map(|s| (loader.sound.parts(&s.playlist.uri, limits), s)),
            )
        };
        let fetcher = host.parts(&loaded.playlist.uri, limits);
        finish(
            context,
            Owner::Host(host),
            fetcher,
            loaded,
            sound,
            asked,
            out,
        )
    })
}

struct Lists {
    main: Rc<Host>,
    sound: Rc<Host>,
    limits: Limits,
}
impl huitzil_hls::PlaylistFetcher for Lists {
    fn fetch(&mut self, uri: &str, sound: bool) -> Result<FetchedPlaylist, IoError> {
        let host = if sound { &self.sound } else { &self.main };
        host.playlist(uri, false, &self.limits)?
            .ok_or(IoError::UnexpectedEof)
    }
}
impl Host {
    fn parts(self: &Rc<Self>, uri: &str, limits: Limits) -> Parts {
        Parts::Host(Box::new(Fetcher {
            host: self.clone(),
            playlist_uri: uri.into(),
            reload_uri: None,
            limits,
        }))
    }
}
pub(crate) fn finish(
    context: OpenContext,
    host: Owner,
    fetcher: Parts,
    loaded: huitzil_hls::LoadedPlaylist,
    sound: Option<(Parts, huitzil_hls::SoundPlaylist)>,
    asked: std::time::Instant,
    out: *mut *mut Handle,
) -> Result<Status, Status> {
    let limits = Limits::default();
    let mut options = huitzil_hls::OpenOptions::default();
    options.imports = loaded.imports;
    // CAPI-D19. Older hosts may still use the last word as padding.
    if context.config.flags & 4 != 0 && context.config.struct_size >= 56 {
        options.seek_tolerance_us = context.config.seek_tolerance_us;
    }
    // CAPI-D14, D18: older config prefixes may omit the hint word.
    if context.config.flags & 2 != 0 && context.config.struct_size >= 48 {
        options.start_time_us = Some(context.config.start_time_us);
    }
    options.asked_at = Some(asked); // CAPI-D50
    let demux = host.result(match sound {
        Some((audio, sound)) => HlsDemuxer::open_with_sound(
            fetcher,
            context.pool,
            limits,
            loaded.playlist,
            options,
            audio,
            sound,
        ),
        None => HlsDemuxer::open_with(fetcher, context.pool, limits, loaded.playlist, options),
    })?;
    let tracks = demux.tracks().iter().map(Metadata::new).collect();
    let info = Format {
        struct_size: size_of::<Format>() as _,
        format: HLS,
        seekable: 1,
        track_count: demux.tracks().len() as _,
        ..Default::default()
    };
    context.finish(
        out,
        Engine::Hls(Box::new(Playback { host, demux })),
        tracks,
        info,
    );
    Ok(Status::Ok)
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_hls_get_info(h: *mut Handle, out: *mut HlsInfo) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        let Engine::Hls(d) = &h.demux else {
            return Err(Status::Unsupported);
        };
        let d = &d.demux;
        let t = d.open_timings();
        let ms = |v: Option<u64>| {
            v.map_or(u32::MAX, |us| {
                (us / 1_000).min(u64::from(u32::MAX - 1)) as u32
            })
        };
        let repairs = d.repair_stats();
        let count = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        write(
            out,
            HlsInfo {
                struct_size: size_of::<HlsInfo>() as _,
                flags: d.is_ended().into(),
                start_us: d.start_us(),
                listed_us: d.listed_duration_us(),
                segment_count: d.segment_count() as _,
                target_duration_us: d.target_duration_us(), // CAPI-D24
                open_playlist_ms: ms(t.playlist_us),
                open_init_ms: ms(t.init_us),
                open_first_byte_ms: ms(t.first_segment_byte_us),
                open_first_packet_ms: ms(t.first_packet_us),
                packets_sanitized: count(repairs.packets_sanitized),
                pts_repaired: count(repairs.pts_repaired),
            },
        );
        Ok(Status::Ok)
    })
}

// CAPI-D20. Like huitzil_hls_get_info, leave any pending interrupt alone.
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_hls_set_seek_tolerance(h: *mut Handle, tolerance_us: u64) -> i32 {
    call(h, |h| {
        let Engine::Hls(d) = &mut h.demux else {
            return Err(Status::Unsupported);
        };
        d.demux.set_seek_tolerance_us(tolerance_us);
        Ok(Status::Ok)
    })
}

#[cfg(feature = "fuzzing")]
pub mod host;

// CAPI-D46. A lookup never consumes an interrupt or calls the transport.
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_hls_get_window(h: *mut Handle, out: *mut HlsWindow) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        let Engine::Hls(d) = &h.demux else {
            return Err(Status::Unsupported);
        };
        let w = d.demux.window();
        write(
            out,
            HlsWindow {
                struct_size: size_of::<HlsWindow>() as _,
                flags: u32::from(w.ended) | (u32::from(w.rolling) << 1),
                oldest_us: w.oldest_us,
                newest_us: w.newest_us,
                live_us: w.live_us,
                dropped: w.dropped as _,
                ..Default::default()
            },
        );
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_hls_refresh(h: *mut Handle) -> i32 {
    call(h, |h| {
        if !matches!(h.demux, Engine::Hls(_)) {
            return Err(Status::Unsupported);
        }
        h.poll_abort()?;
        let Engine::Hls(d) = &mut h.demux else {
            unreachable!()
        };
        let result = d.host.result(d.demux.refresh());
        h.collect_events();
        result.map(|_| Status::Ok)
    })
}

#[cfg(test)]
mod tests;
