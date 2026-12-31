// SPDX-License-Identifier: MPL-2.0
//! C demuxer interface. The caller contract is in include/huitzil.h.
#[cfg(all(feature = "fuzzing", feature = "http"))]
pub use http::saved::exercise_client_saved;
#[cfg(feature = "fuzzing")]
mod fuzz;
#[cfg(feature = "fuzzing")]
pub use fuzz::exercise;
#[cfg(all(feature = "fuzzing", feature = "hls"))]
pub use fuzz::exercise_hls;
#[cfg(all(feature = "fuzzing", feature = "hls"))]
pub use hls::host::{HlsFetch, HlsHost, HostPacket};
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
#[cfg(feature = "audio")]
mod audio;
#[cfg(feature = "convert")]
mod convert;
mod extra;
pub mod ffi;
#[cfg(feature = "hls")]
mod hls;
#[cfg_attr(not(feature = "http"), path = "http/disabled.rs")]
mod http;
#[cfg(all(feature = "http", feature = "hls"))]
pub use http::lists::ListDownload;
mod metadata;
mod source;
mod storage;
#[cfg(feature = "subtitles")]
mod subtitles;
mod types;
use huitzil_container::{
    SeekOutcome,
    any::{AnyDemuxer, Error},
    detect_format,
};
use huitzil_core::{
    AllocError, AudioProfile, ByteSource, CodecId, HostBuffer, IoError, Limits, PacketBuf,
};
use metadata::Metadata;
use source::{Input, Source};
use std::{
    ffi::{CStr, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
};
use storage::{Buffer, Pool};
use types::*;
type Ptr = *mut c_void;
#[repr(i32)]
#[derive(Debug, Clone, Copy)]
enum Status {
    Ok = 0,
    End = 1,
    Reopen = 2,
    Arg = -1,
    Data = -2,
    Io = -3,
    Unsupported = -4,
    Memory = -5,
    Limit = -6,
    Aborted = -7,
    Mismatch = -8,
    Internal = -9,
    #[cfg(any(feature = "hls", feature = "http"))]
    NotReady = -10,
    #[cfg(feature = "hls")]
    NoMedia = -11,
    #[cfg(feature = "hls")]
    BehindWindow = -12,
}
impl From<IoError> for Status {
    fn from(e: IoError) -> Self {
        match e {
            IoError::Aborted | IoError::Interrupted => Self::Aborted,
            _ => Self::Io,
        }
    }
}
impl From<Error> for Status {
    fn from(e: Error) -> Self {
        match e {
            Error::NotContinuation => Self::Mismatch,
            Error::Io(e) => e.into(),
            Error::Data(_) => Self::Data,
            Error::Alloc(_) => Self::Memory,
            Error::Limit(_) => Self::Limit,
            Error::Unsupported(_) => Self::Unsupported,
        }
    }
}
type Call = Result<Status, Status>;
const HLS: u32 = 13;
const FORMATS: &[&str] = &[
    "",
    "mkv",
    "mp4",
    "ts",
    "flac",
    "ogg",
    "wav",
    "avi",
    "rawaudio",
    "srt",
    "webvtt",
    #[cfg(feature = "ass")]
    "ass",
    #[cfg(all(not(feature = "ass"), feature = "sup"))]
    "",
    #[cfg(feature = "sup")]
    "sup",
];
fn detect(bytes: &[u8]) -> Result<u32, Status> {
    let name = detect_format(bytes).ok_or(Status::Unsupported)?;
    if name == "hls" && cfg!(feature = "hls") {
        return Ok(HLS);
    }
    FORMATS
        .iter()
        .position(|&x| x == name)
        .map(|i| i as u32)
        .ok_or(Status::Unsupported)
}
/// Opaque C handle. Only pass pointers returned by the open functions.
pub struct Handle {
    #[cfg(feature = "http")]
    network: Option<std::sync::Mutex<huitzil_transport_http::Interrupter>>,
    flag: Arc<AtomicBool>,
    state: Option<State>,
}
struct State {
    flag: Arc<AtomicBool>,
    stats: Rc<Cell<Counters>>,

    demux: Engine,
    pool: Pool,
    tracks: Vec<Metadata>,
    format: Format,
    heap: Vec<Buffer>,
    packet_entries: Vec<Side>,
    packet_storage: Vec<huitzil_core::SideData>,
    events: std::collections::VecDeque<huitzil_core::Diagnostic>,
    corrupt: bool,
    strings: Vec<std::ffi::CString>,
    poisoned: bool,
}
impl State {
    fn poll_abort(&self) -> Result<(), Status> {
        if self.flag.load(Ordering::Relaxed) || self.demux.aborted() {
            return Err(Status::Aborted);
        }
        Ok(())
    }
    /// CAPI-D53. Tell the reader of a file which tracks nobody wants. Some of their packets still
    /// come, and huitzil_read_packet drops those.
    fn skip_disabled(&mut self) {
        #[cfg_attr(not(feature = "hls"), allow(irrefutable_let_patterns))]
        if let Engine::File(d, _) = &mut self.demux {
            let disabled = self.tracks.iter().filter(|t| !t.enabled);
            d.ignore_payloads(disabled.map(|t| t.id).collect());
        }
    }
}

struct OpenContext {
    #[cfg(feature = "http")]
    network: Option<huitzil_transport_http::Interrupter>,
    config: Config,
    pool: Pool,
    flag: Arc<AtomicBool>,
    stats: Rc<Cell<Counters>>,
}
impl OpenContext {
    fn new(a: *const Allocator, c: *const Config) -> Result<Self, Status> {
        let c = if c.is_null() {
            Config::default()
        } else {
            config_prefix(c)?
        };
        if c.flags > 7
            || (c.flags & 1 != 0 && c.padding != 0)
            || (c.format != HLS && c.format as usize >= FORMATS.len())
        {
            return Err(Status::Arg);
        }
        let host = if a.is_null() {
            None
        } else {
            let a = input(a)?;
            if a.alloc.is_none() || a.release.is_none() {
                return Err(Status::Arg);
            }
            Some(a)
        };
        let option = |n: u64| usize::try_from(if n == 0 { 64 } else { n }).map_err(|_| Status::Arg);
        // CAPI-D10. A zero-filled descriptor retains the original defaults.
        let pool = Pool {
            host,
            padding: if c.flags & 1 != 0 {
                0
            } else {
                option(c.padding)?
            },
            align: option(c.align)?,
        };
        if std::alloc::Layout::from_size_align(pool.padding, pool.align).is_err() {
            return Err(Status::Arg);
        }
        let flag = Arc::new(AtomicBool::new(false));
        let stats = Rc::new(Cell::new(Counters {
            struct_size: size_of::<Counters>() as _,
            ..Default::default()
        }));
        Ok(Self {
            #[cfg(feature = "http")]
            network: None,
            config: c,
            pool,
            flag,
            stats,
        })
    }
    fn finish(self, out: *mut *mut Handle, demux: Engine, tracks: Vec<Metadata>, info: Format) {
        let Self {
            flag, stats, pool, ..
        } = self;
        write(
            out,
            Box::into_raw(Box::new(Handle {
                #[cfg(feature = "http")]
                network: self.network.map(std::sync::Mutex::new),
                flag: flag.clone(),
                state: Some(State {
                    flag,
                    stats,
                    demux,
                    pool,
                    tracks,
                    format: info,
                    heap: Vec::new(),
                    packet_entries: Vec::new(),
                    packet_storage: Vec::new(),
                    events: Default::default(),
                    corrupt: false,
                    strings: Vec::new(),
                    poisoned: false,
                }),
            })),
        );
    }
}
enum Engine {
    File(AnyDemuxer<Source, Pool>, Input),
    #[cfg(feature = "hls")]
    Hls(Box<hls::Playback>),
}
impl Engine {
    fn aborted(&self) -> bool {
        match self {
            Self::File(_, io) => io.aborted(),
            #[cfg(feature = "hls")]
            Self::Hls(d) => d.aborted(),
        }
    }
    fn read_packet(&mut self) -> Result<Option<huitzil_core::Packet>, Status> {
        match self {
            Self::File(d, _) => Ok(d.read_packet()?),
            #[cfg(feature = "hls")]
            Self::Hls(d) => d.read_packet(),
        }
    }
    fn seek(&mut self, time: i64) -> Result<SeekOutcome, Status> {
        match self {
            Self::File(d, _) => Ok(d.seek(time)?),
            #[cfg(feature = "hls")]
            Self::Hls(d) => d.seek(time),
        }
    }
    fn take_diagnostics(&mut self) -> Vec<huitzil_core::Diagnostic> {
        match self {
            Self::File(d, _) => d.take_diagnostics(),
            #[cfg(feature = "hls")]
            Self::Hls(d) => d.demux.take_diagnostics(),
        }
    }
    fn file(&mut self) -> Result<(&mut AnyDemuxer<Source, Pool>, &mut Input), Status> {
        match self {
            Self::File(d, io) => Ok((d, io)),
            #[cfg(feature = "hls")]
            Self::Hls(_) => Err(Status::Unsupported),
        }
    }
}

// CAPI-D01. Only read the fixed prefix before trusting a descriptor.
fn check<T>(p: *const T) -> Result<(), Status> {
    if p.is_null() || !p.is_aligned() || p.addr().checked_add(size_of::<T>()).is_none() {
        Err(Status::Arg)
    } else {
        Ok(())
    }
}
fn descriptor<T>(p: *const T) -> Result<(), Status> {
    check(p)?;
    // SAFETY: All descriptor callers supply at least the initialized u32 prefix.
    if unsafe { p.cast::<u32>().read() } < size_of::<T>() as u32 {
        Err(Status::Arg)
    } else {
        Ok(())
    }
}
fn fits_slice(addr: usize, len: u64) -> bool {
    len <= isize::MAX as u64 && addr.checked_add(len as usize).is_some()
}

#[cfg(kani)]
mod kani_proofs {
    #[kani::proof]
    fn kani_fits_slice() {
        let (addr, len) = (kani::any(), kani::any());
        assert_eq!(
            super::fits_slice(addr, len),
            len <= isize::MAX as u64 && addr as u128 + u128::from(len) <= usize::MAX as u128
        );
    }
}

/// `len` bytes that the host keeps alive and unchanged during the call.
fn bytes<'a>(p: *const u8, len: u64) -> Result<&'a [u8], Status> {
    if len == 0 {
        return Ok(&[]);
    }
    check(p)?;
    if !fits_slice(p.addr(), len) {
        return Err(Status::Arg);
    }
    // SAFETY: the host supplies len readable bytes and the length fits a Rust slice.
    Ok(unsafe { std::slice::from_raw_parts(p, len as usize) })
}

// CAPI-D14. Accept the original through-align prefix and complete extension words.
fn config_prefix(p: *const Config) -> Result<Config, Status> {
    check(p)?;
    // SAFETY: The host supplies at least the size prefix of an aligned descriptor.
    let size = unsafe { p.cast::<u32>().read() } as usize;
    if size < 24 {
        return Err(Status::Arg);
    }
    let mut config = Config::default();
    let len = size.min(size_of::<Config>()) & !7;
    // SAFETY: The host initializes the advertised prefix. Config contains only
    // integers, and the destination is a distinct, fully initialized local.
    unsafe {
        std::ptr::copy_nonoverlapping(p.cast::<u8>(), std::ptr::addr_of_mut!(config).cast(), len);
    }
    Ok(config)
}
fn input<T: Copy>(p: *const T) -> Result<T, Status> {
    descriptor(p)?;
    // SAFETY: Checked the full known prefix and the caller initializes input fields.
    Ok(unsafe { p.read() })
}
fn write<T>(p: *mut T, value: T) {
    // SAFETY: Callers validate output capacity before work and grant exclusive access.
    unsafe { p.write(value) }
}
fn guard(f: impl FnOnce() -> Call) -> i32 {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or(Err(Status::Internal))
        .unwrap_or_else(|s| s) as i32
}
// CAPI-D05. Mark poisoned before entering parser or host code.
fn call(h: *mut Handle, f: impl FnOnce(&mut State) -> Call) -> i32 {
    guard(|| {
        check(h)?;
        // SAFETY: CAPI-D06. Owner calls serialize access to state. Project directly
        // from the live raw pointer, never borrowing the whole handle. Interrupt
        // only shares the disjoint immutable Arc field. Destroy waits for both.
        let h = unsafe { &mut (*h).state }.as_mut().ok_or(Status::Arg)?;
        if h.poisoned {
            return Err(Status::Internal);
        }
        h.poisoned = true;
        let result = f(h);
        h.poisoned = false;
        result
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_abi_version() -> u32 {
    catch_unwind(|| (1 << 16) | 21).unwrap_or(0)
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_has_capability(p: *const c_char) -> i32 {
    catch_unwind(|| {
        if p.is_null() {
            return 0;
        }
        // SAFETY: Capability names are caller-provided NUL-terminated strings.
        let name = unsafe { CStr::from_ptr(p) }.to_bytes();
        if matches!(
            name,
            b"start_hint" | b"resident" | b"landing" | b"earlier_subtitles"
        ) || (matches!(
            name,
            b"hls"
                | b"hls_live"
                | b"hls_separate_audio"
                | b"hls_start_hint"
                | b"hls_seek_tolerance"
                | b"hls_set_seek_tolerance"
        ) && cfg!(feature = "hls"))
            || (matches!(name, b"subtitles" | b"captions") && cfg!(feature = "subtitles"))
            || (matches!(name, b"http" | b"http2") && cfg!(feature = "http"))
            || (name == b"http_hls" && cfg!(all(feature = "http", feature = "hls")))
            || (name == b"http3" && cfg!(feature = "http3"))
            || (name == b"audio" && cfg!(feature = "audio"))
            || (name == b"convert" && cfg!(feature = "convert"))
        {
            return 1;
        }
        FORMATS[1..]
            .iter()
            .any(|x| !x.is_empty() && x.as_bytes() == name) as i32
    })
    .unwrap_or(0)
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_probe(p: *const u8, len: u64, size: u64, out: *mut u32) -> i32 {
    guard(|| {
        check(out)?;
        check(p)?;
        if len > size {
            return Err(Status::Arg);
        }
        let bytes = bytes(p, len)?;
        write(out, detect(bytes)?);
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_open(
    io: *const Io,
    a: *const Allocator,
    c: *const Config,
    out: *mut *mut Handle,
) -> i32 {
    guard(|| {
        check(out)?;
        let io = input(io)?;
        if io.read_at.is_none() || io.flags > 1 {
            return Err(Status::Arg);
        }
        open_file(OpenContext::new(a, c)?, Input::Host(io), out)
    })
}
fn open_file(context: OpenContext, io: Input, out: *mut *mut Handle) -> Call {
    let OpenContext {
        config: c,
        pool,
        ref flag,
        ref stats,
        ..
    } = context;
    if c.format == HLS {
        return Err(Status::Unsupported);
    }
    let mut source = Source {
        flag: flag.clone(),
        stats: stats.clone(),
        io: io.clone(),
        prefix: Vec::new(),
        end: 0,
    };
    let format = if c.format == 0 {
        source.probe()?
    } else {
        c.format
    };
    if format == HLS {
        return Err(Status::Unsupported);
    }
    let mut options = huitzil_container::any::OpenOptions::default();
    if c.flags & 2 != 0 && c.struct_size >= 48 {
        options.start_time_us = Some(c.start_time_us);
    }
    if matches!(FORMATS[format as usize], "srt" | "ass") && c.text_code_page != 0 {
        options.text_code_page = Some(
            c.text_code_page
                .try_into()
                .map_err(|_| Status::Unsupported)?,
        );
    }
    let demux = AnyDemuxer::open_with(
        FORMATS[format as usize],
        source,
        pool,
        Limits::default(),
        &options,
    )?;
    let tracks = demux.tracks().iter().map(Metadata::new).collect::<Vec<_>>();
    let mut info = Format {
        struct_size: size_of::<Format>() as _,
        format,
        track_count: tracks.len() as _,
        seekable: seekable(format, &io),
        duration_us: i64::MIN,
        ..Default::default()
    };
    info.attachment_count = demux.attachments().len() as _;
    if let AnyDemuxer::Mkv(d) = &demux {
        info.chapter_count = d.chapters().len() as _;
        info.duration_us = d.duration_us().unwrap_or(i64::MIN)
    }
    if info.duration_us == i64::MIN {
        info.duration_us = demux
            .tracks()
            .iter()
            .filter_map(|t| {
                let r = t.time_base;
                (i128::from(t.duration?) * i128::from(r.num) * 1_000_000)
                    .checked_div(r.den.into())?
                    .try_into()
                    .ok()
            })
            .max()
            .unwrap_or(i64::MIN);
    }
    context.finish(out, Engine::File(demux, io), tracks, info);
    Ok(Status::Ok)
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_format_info(h: *mut Handle, out: *mut Format) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        #[cfg(feature = "hls")]
        if let Engine::Hls(d) = &h.demux {
            h.format.duration_us = if d.demux.is_ended() {
                d.demux.listed_duration_us()
            } else {
                i64::MIN
            };
        }
        write(out, h.format);
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_track_info(h: *mut Handle, index: u32, out: *mut Track) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        let index = index as usize;
        let snapshot = h.tracks.get(index).ok_or(Status::Arg)?;
        let video = match &h.demux {
            Engine::File(d @ (AnyDemuxer::Mp4(_) | AnyDemuxer::Mkv(_)), _) => {
                d.tracks().get(index).and_then(|t| t.codec.video.as_ref())
            }
            _ => None,
        };
        write(out, snapshot.info(video));
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_set_track_enabled(h: *mut Handle, index: u32, on: i32) -> i32 {
    call(h, |h| {
        h.tracks.get_mut(index as usize).ok_or(Status::Arg)?.enabled = on != 0;
        h.skip_disabled();
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_read_packet(h: *mut Handle, out: *mut Packet) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        // CAPI-D08: a failed delivery must never leave stale list pointers.
        // SAFETY: descriptor validated the writable output. Preserve other fields on error.
        unsafe {
            ptr::addr_of_mut!((*out).side_data).write(ptr::null());
            ptr::addr_of_mut!((*out).side_data_count).write(0);
        }
        if !h.packet_entries.is_empty() {
            h.packet_entries.clear();
            h.packet_storage.clear();
        }
        loop {
            h.poll_abort()?;
            let result = h.demux.read_packet();
            h.collect_events();
            let Some(mut p) = result? else {
                return Ok(Status::End);
            };
            let index = h
                .tracks
                .iter()
                .position(|t| t.id == p.track_id)
                .ok_or(Status::Data)?;
            let mut stats = h.stats.get();
            let corrupt =
                std::mem::take(&mut h.corrupt) | std::mem::take(&mut h.tracks[index].corrupt);
            if let Some(i) = p
                .side_data
                .iter()
                .position(|s| s.kind == huitzil_core::SideDataKind::NewExtradata)
            {
                h.tracks[index].stage_config(p.side_data.remove(i).data);
            }
            if !h.tracks[index].enabled {
                stats.dropped_packets = stats.dropped_packets.saturating_add(1);
                h.stats.set(stats);
                continue;
            }
            let size = p.data.len() as u64;
            let direct = matches!(p.data, PacketBuf::Host(_));
            let mut packet = Packet {
                struct_size: size_of::<Packet>() as _,
                track: index as _,
                pts: p.pts.unwrap_or(i64::MIN),
                dts: p.dts.unwrap_or(i64::MIN),
                duration: if p.duration == 0 {
                    i64::MIN
                } else {
                    p.duration
                },
                pos: if h.format.format == HLS {
                    u64::MAX
                } else {
                    p.pos
                },
                flags: u32::from(p.keyframe) | (u32::from(corrupt) << 1),
                trim_start: p.trim_start_samples,
                trim_end: p.trim_end_samples,
                ..Default::default()
            };
            let config = h.tracks[index].pending.as_deref();
            if !p.side_data.is_empty() || config.is_some() {
                h.packet_entries
                    .try_reserve(p.side_data.len() + usize::from(config.is_some()))
                    .map_err(|_| Status::Memory)?;
                h.packet_storage = p.side_data;
                for entry in &h.packet_storage {
                    let kind = match entry.kind {
                        huitzil_core::SideDataKind::BlockAdditional => 3,
                        huitzil_core::SideDataKind::Hdr10Plus => 4,
                        huitzil_core::SideDataKind::NewExtradata => 5,
                        huitzil_core::SideDataKind::HdrVivid => 6,
                        huitzil_core::SideDataKind::DolbyVisionRpu => 7,
                    };
                    h.packet_entries.push(Side::entry(
                        kind,
                        entry.id,
                        entry.mapping_type,
                        &entry.data,
                    ));
                }
                // CAPI-D23: moving the Vec into held preserves its byte pointer.
                if let Some(bytes) = config {
                    h.packet_entries.push(Side::entry(5, 0, 0, bytes));
                }
                packet.side_data = h.packet_entries.as_ptr();
                packet.side_data_count = h.packet_entries.len() as _;
            }
            h.deliver(p.data, packet, out)?;
            h.tracks[index].delivered();
            let field = if direct {
                &mut stats.bytes_direct
            } else {
                &mut stats.bytes_copied
            };
            *field = field.saturating_add(size);
            h.stats.set(stats);
            return Ok(Status::Ok);
        }
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_packet_free(h: *mut Handle, p: *mut Packet) -> i32 {
    call(h, |h| {
        descriptor(p)?;
        // SAFETY: A free request supplies an initialized packet from read_packet.
        let token = unsafe { ptr::addr_of!((*p).token).read() };
        let i = h
            .heap
            .iter()
            .position(|b| b.data.cast() == token)
            .ok_or(Status::Arg)?;
        h.heap.swap_remove(i);
        write(
            p,
            Packet {
                struct_size: size_of::<Packet>() as _,
                ..Default::default()
            },
        );
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_seek(h: *mut Handle, time: i64, flags: u32, out: *mut i64) -> i32 {
    call(h, |h| {
        check(out)?;
        if flags != 0 {
            return Err(Status::Arg);
        }
        h.poll_abort()?;
        let result = h.demux.seek(time);
        h.collect_events();
        let (status, t) = match result? {
            SeekOutcome::Done { landed_us } => (Status::Ok, landed_us),
            SeekOutcome::NeedsReopen { time_us } => (Status::Reopen, time_us),
        };
        write(out, t);
        Ok(status)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_state(h: *mut Handle) -> i32 {
    call(h, |_| Ok(Status::Ok))
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_destroy(h: *mut Handle) -> i32 {
    guard(|| {
        if !h.is_null() {
            check(h)?;
            // SAFETY: Destroy has exclusive access. Drop callback-bearing state
            // before reclaiming the box so a synchronous close can still
            // interrupt through the disjoint, live flag (CAPI-D06).
            drop(unsafe { (*h).state.take() });
            // SAFETY: Host gives up the unique live pointer returned by open exactly once.
            drop(unsafe { Box::from_raw(h) })
        }
        Ok(Status::Ok)
    })
}

// CAPI-D07. TS bisection needs the file size.
fn seekable(format: u32, io: &Input) -> u32 {
    if matches!(FORMATS[format as usize], "srt" | "webvtt" | "ass") {
        return 1;
    }
    u32::from(
        io.seekable() && (!matches!(FORMATS[format as usize], "ts" | "sup") || io.size().is_some()),
    )
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_interrupt(h: *mut Handle) -> i32 {
    guard(|| {
        check(h)?;
        // SAFETY: CAPI-D06. The host keeps h live until interrupt returns.
        // The flag and network lock are disjoint from owner state.
        let flag = unsafe { &(*h).flag };
        #[cfg(feature = "http")]
        // SAFETY: As above. Only interrupt and clear use this lock. Holding it
        // across both steps orders each pair as a unit. Otherwise clear could
        // rearm a new interrupt after the owner had already cleared its flag.
        if let Some(lock) = unsafe { &(*h).network } {
            let interrupt = lock.lock().unwrap();
            flag.store(true, Ordering::Relaxed);
            interrupt.interrupt();
            return Ok(Status::Ok);
        }
        flag.store(true, Ordering::Relaxed);
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_clear_interrupt(h: *mut Handle) -> i32 {
    call(h, |state| {
        #[cfg(feature = "http")]
        // SAFETY: call validated h and borrows only state. See interrupt.
        if let Some(lock) = unsafe { &(*h).network } {
            let interrupt = lock.lock().unwrap();
            interrupt.rearm();
            state.flag.store(false, Ordering::Relaxed);
            return Ok(Status::Ok);
        }
        state.flag.store(false, Ordering::Relaxed);
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
extern "C" fn huitzil_resume(h: *mut Handle, io: *const Io, timeline: u32, start: i64) -> i32 {
    call(h, |h| {
        if h.format.format == HLS {
            return Err(Status::Unsupported);
        }
        let io = input(io)?;
        if io.read_at.is_none() || io.flags > 1 {
            return Err(Status::Arg);
        }
        let timeline = match timeline {
            0 => huitzil_container::Timeline::Continues,
            1 => huitzil_container::Timeline::StartsAt(start),
            _ => return Err(Status::Arg),
        };
        if h.flag.load(Ordering::Relaxed) {
            return Err(Status::Aborted);
        }
        h.collect_events();
        let (demux, previous) = h.demux.file()?;
        demux.resume(
            Source {
                io: Input::Host(io),
                prefix: Vec::new(),
                end: 0,
                flag: h.flag.clone(),
                stats: h.stats.clone(),
            },
            timeline,
        )?;
        h.corrupt = false;
        for t in &mut h.tracks {
            t.corrupt = false;
        }
        if let AnyDemuxer::Mkv(d) = demux {
            h.format.attachment_count = d.attachments().len() as _;
            h.format.chapter_count = d.chapters().len() as _;
        }
        h.strings.clear();
        *previous = Input::Host(io);
        h.format.seekable = seekable(h.format.format, previous);
        h.skip_disabled();
        Ok(Status::Ok)
    })
}

#[cfg(not(feature = "hls"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_open_hls(
    _: *const c_char,
    _: *const HlsIo,
    _: *const Allocator,
    _: *const Config,
    _: *mut *mut Handle,
) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "hls"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_hls_get_window(_: *mut Handle, _: *mut HlsWindow) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "hls"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_hls_refresh(_: *mut Handle) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "hls"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_hls_get_info(_: *mut Handle, _: *mut HlsInfo) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "hls"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_hls_set_seek_tolerance(_: *mut Handle, _: u64) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "audio"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_audio_open(_: *const Track, _: *const AudioCodec, _: *mut Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "audio"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_audio_info(_: Ptr, _: *mut AudioFormat) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "audio"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_audio_decode(_: Ptr, _: *const Packet, _: *mut Samples) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "audio"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_audio_reset(_: Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "audio"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_audio_destroy(_: Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "convert"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_converter_open(_: *const ConvertConfig, _: *mut Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "convert"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_converter_run(_: Ptr, _: *const RawSamples, _: *mut Converted) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "convert"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_converter_finish(_: Ptr, _: *mut Converted) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "convert"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_converter_set_matrix(
    _: Ptr,
    _: *const RawSamples,
    _: *const f32,
    _: u64,
) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "convert"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_converter_reset(_: Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "convert"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_converter_destroy(_: Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_text_style_default(_: *mut TextStyle) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_open(
    _: *const Track,
    _: *const TextRenderer,
    _: *const TextStyle,
    _: *mut Ptr,
) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_from_sup(_: *const u8, _: u64, _: *mut Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_from_vobsub(
    _: *const u8,
    _: u64,
    _: *const u8,
    _: u64,
    _: i32,
    _: *mut Ptr,
) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_set_pq_palette(_: Ptr, _: i32) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_captions_open(
    _: *const Track,
    _: u32,
    _: *const TextRenderer,
    _: *const TextStyle,
    _: *mut Ptr,
) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_captions_708_open(
    _: *const Track,
    _: u32,
    _: *const TextRenderer,
    _: *const TextStyle,
    _: *mut Ptr,
) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_caption_channels(_: *const Track, _: *const Packet, _: *mut u32) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_push(_: Ptr, _: *const Packet) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_end(_: Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_draw(_: Ptr, _: i64, _: u32, _: u32, _: *mut Picture) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_reset(_: Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(not(feature = "subtitles"))]
#[unsafe(no_mangle)]
extern "C" fn huitzil_subtitles_destroy(_: Ptr) -> i32 {
    Status::Unsupported as i32
}
#[cfg(test)]
mod tests {
    use super::*;

    fn open_fixture_with<const CHUNK: usize>(flags: u32) -> *mut Handle {
        static FILE: &[u8] = include_bytes!("../../../test-media/open/avc.mkv");
        extern "C" fn read<const LIMIT: usize>(_: Ptr, off: u64, p: *mut u8, len: u64) -> i64 {
            let src = FILE.get(off as usize..).unwrap_or_default();
            let n = src.len().min(len as usize).min(LIMIT);
            // SAFETY: Source::read_at supplies an exclusive slice of len bytes.
            unsafe { ptr::copy_nonoverlapping(src.as_ptr(), p, n) }
            n as i64
        }
        let io = Io {
            struct_size: size_of::<Io>() as _,
            flags,
            size: FILE.len() as _,
            read_at: Some(read::<CHUNK>),
            ..Default::default()
        };
        let mut h = ptr::null_mut();
        assert_eq!(huitzil_open(&io, ptr::null(), ptr::null(), &mut h), 0);
        h
    }

    fn open_fixture() -> *mut Handle {
        open_fixture_with::<{ usize::MAX }>(1)
    }

    #[test]
    fn probe_forward_only_short_reads() {
        fn format<const CHUNK: usize>() -> u32 {
            let h = open_fixture_with::<CHUNK>(0);
            let mut info = Format {
                struct_size: size_of::<Format>() as _,
                ..Default::default()
            };
            assert_eq!(huitzil_format_info(h, &mut info), 0);
            assert_eq!(huitzil_destroy(h), 0);
            info.format
        }
        let full = format::<{ usize::MAX }>();
        assert_eq!(format::<1>(), full);
        assert_eq!(format::<100>(), full);
    }

    #[test]
    fn keyframe_hdr_snapshot() {
        static FILE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
            let mut data =
                include_bytes!("../../huitzil-container/tests/fixtures/hdr.mp4").to_vec();
            let hvcc = data.windows(4).position(|b| b == b"hvcC").unwrap();
            data[hvcc + 4 + 22] = 0;
            data
        });
        extern "C" fn read(_: Ptr, off: u64, p: *mut u8, len: u64) -> i64 {
            let src = FILE.get(off as usize..).unwrap_or_default();
            let n = src.len().min(len as usize);
            // SAFETY: Source::read_at supplies an exclusive slice of len bytes.
            unsafe { ptr::copy_nonoverlapping(src.as_ptr(), p, n) }
            n as i64
        }
        let io = Io {
            struct_size: size_of::<Io>() as _,
            flags: 1,
            size: FILE.len() as _,
            read_at: Some(read),
            ..Default::default()
        };
        let mut h = ptr::null_mut();
        assert_eq!(huitzil_open(&io, ptr::null(), ptr::null(), &mut h), 0);
        let info = || {
            let mut t = Track {
                struct_size: size_of::<Track>() as _,
                ..Default::default()
            };
            assert_eq!(huitzil_track_info(h, 0, &mut t), 0);
            t
        };
        let before = info();
        let hdr = ffi::HUITZIL_COLOR
            | ffi::HUITZIL_FULL_RANGE
            | ffi::HUITZIL_MASTERING
            | ffi::HUITZIL_LIGHT;
        assert_eq!(before.valid & hdr, 0);
        let mut p = Packet {
            struct_size: size_of::<Packet>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_read_packet(h, &mut p), 0);
        assert_eq!(huitzil_packet_free(h, &mut p), 0);
        let after = info();
        assert_eq!(after.valid & hdr, hdr);
        assert_eq!((after.transfer, after.max_cll), (16, 1000));
        assert_eq!(before.max_cll, 0);
        assert_eq!(before.extradata, after.extradata);
        assert_eq!(huitzil_destroy(h), 0);
    }

    #[test]
    fn dolby_vision_snapshot() {
        let h = open_fixture();
        assert_eq!(
            call(h, |state| {
                let mut t = state.demux.file()?.0.tracks()[0].clone();
                t.codec.video.as_mut().unwrap().dolby_vision_config = Some(vec![1, 0, 16, 53, 64]);
                for id in [5, 6] {
                    t.block_addition_mappings
                        .push(huitzil_core::BlockAdditionMapping {
                            id,
                            mapping_type: 4,
                            extra_data: if id == 5 { vec![9] } else { Vec::new() },
                        });
                }
                state.tracks[0] = Metadata::new(&t);
                Ok(Status::Ok)
            }),
            0
        );
        let mut track = Track {
            struct_size: size_of::<Track>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_track_info(h, 0, &mut track), 0);
        assert_eq!(track.side_data_count, 3);
        assert_eq!(huitzil_set_track_enabled(h, 0, 0), 0);
        // SAFETY: The snapshot owns the three descriptors and their bytes until destroy.
        let entries = unsafe { std::slice::from_raw_parts(track.side_data, 3) };
        let side = &entries[0];
        assert_eq!(side.kind, 1);
        let m = &entries[1];
        assert_eq!((m.kind, m.id, m.mapping_type, m.size), (2, 5, 4, 1));
        // SAFETY: the mapping owns a single extra byte.
        assert_eq!(unsafe { *m.data }, 9);
        assert!(entries[2].data.is_null() && entries[2].size == 0);
        assert_eq!(
            (side.profile, side.level, side.flags, side.compatibility),
            (8, 6, 5, 4)
        );
        assert_eq!(side.size, 5);
        assert_eq!(
            // SAFETY: The five-byte record remains live on h.
            unsafe { std::slice::from_raw_parts(side.data, 5) },
            [1, 0, 16, 53, 64]
        );
        assert_eq!(huitzil_destroy(h), 0);
    }

    #[test]
    fn panic_poisons_until_destroy() {
        let h = open_fixture();
        assert_eq!(
            call(h, |state| {
                assert_eq!(huitzil_interrupt(h), 0);
                assert!(matches!(state.poll_abort(), Err(Status::Aborted)));
                Ok(Status::Ok)
            }),
            0
        );
        assert_eq!(huitzil_clear_interrupt(h), 0);
        let mut packet = Packet {
            struct_size: size_of::<Packet>() as _,
            ..Default::default()
        };
        assert_eq!(huitzil_read_packet(h, &mut packet), 0);
        assert_eq!(huitzil_packet_free(h, &mut packet), 0);
        assert_eq!(call(h, |_| panic!("test panic")), -9);
        assert_eq!(huitzil_state(h), -9);
        assert_eq!(huitzil_read_packet(h, ptr::null_mut()), -9);
        assert_eq!(huitzil_destroy(h), 0);
    }
}
