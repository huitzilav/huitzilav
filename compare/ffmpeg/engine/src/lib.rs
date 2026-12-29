// SPDX-License-Identifier: MPL-2.0
//! HuitzilAV behind four C functions, for the comparison with FFmpeg only.
//! It is set up as docs/host-guide.md recommends for a file on a web server.

use std::error::Error;
use std::ffi::{CStr, c_char};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use huitzil_container::any::{AnyDemuxer, OpenOptions};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, TrackKind, TransportHint};
use huitzil_transport_http::{
    HttpClient, HttpClientConfig, HttpConfig, PlaysFrom, ReaderView, SharedReader, TlsRoots,
};

mod c_interface;

type AnyError = Box<dyn Error>;

struct LocalFile {
    file: File,
    size: u64,
}

enum Source {
    Local(LocalFile),
    Http(ReaderView),
}

impl ByteSource for Source {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<usize, IoError> {
        match self {
            Self::Local(local) => Ok(local.file.read_at(buffer, offset)?),
            Self::Http(view) => view.read_at(offset, buffer),
        }
    }

    fn size(&self) -> Option<u64> {
        match self {
            Self::Local(local) => Some(local.size),
            Self::Http(view) => view.size(),
        }
    }

    fn seekable(&self) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Http(view) => view.seekable(),
        }
    }

    fn aborted(&self) -> bool {
        match self {
            Self::Local(_) => false,
            Self::Http(view) => view.aborted(),
        }
    }

    fn resident(&self, offset: u64, len: u64) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Http(view) => view.resident(offset, len),
        }
    }

    fn hint(&mut self, hint: TransportHint) {
        if let Self::Http(view) = self {
            view.hint(hint);
        }
    }
}

/// An open film.
pub enum Engine {
    Rust(Box<Film>),
    C(c_interface::Film),
}

pub struct Film {
    demuxer: AnyDemuxer<Source, HeapAllocator>,
    video_track: u32,
    /// Length of one tick of the video track's clock, in seconds, as a fraction.
    tick: (i128, i128),
    /// Kept for as long as the film is open.
    _client: Option<HttpClient>,
}

/// What the program wants to know about a packet. The layout is repeated in main.cpp.
#[repr(C)]
pub struct PacketInfo {
    /// Only set for video.
    time_us: i64,
    bytes: u64,
    is_video: bool,
    is_keyframe: bool,
}

/// The client of the whole program, as an app has one for all its films.
fn client() -> Result<HttpClient, AnyError> {
    static CLIENT: OnceLock<HttpClient> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let mut config = HttpClientConfig::default();
    if let Ok(path) = std::env::var("CA") {
        config.tls_roots = TlsRoots::Custom(vec![std::fs::read(path)?]);
    }
    let client = HttpClient::new(&config).map_err(|e| format!("{e:?}"))?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

fn open_http(url: &str, start_us: i64) -> Result<(Source, HttpClient), AnyError> {
    let client = client()?;
    let mut config = HttpConfig::new(url);
    config.own_connections = true;
    config.http2 = true;
    config.plays_from = match url.rsplit('.').next() {
        Some("mkv") if start_us > 0 => PlaysFrom::MiddleIndexAtEnd,
        Some("mp4") if start_us > 0 => PlaysFrom::Middle,
        _ => PlaysFrom::Start,
    };
    let reader = Arc::new(SharedReader::new(&client, config));
    reader.open().map_err(|e| format!("{e:?}"))?;
    Ok((Source::Http(reader.view(0)), client))
}

/// Reads some of a film as a player does and closes it again, so that the server is known.
fn watch_before(url: &str, keep_connections: bool) -> Result<(), AnyError> {
    const FROM: u64 = 16 << 20;
    const BYTES: u64 = 24 << 20;
    let (mut source, client) = open_http(url, 0)?;
    source.hint(TransportHint::Landing {
        offset: FROM,
        len: 1 << 20,
    });
    let (mut buffer, mut done) = (vec![0; 256 << 10], 0);
    while done < BYTES {
        match source
            .read_at(FROM + done, &mut buffer)
            .map_err(|e| format!("{e:?}"))?
        {
            0 => break,
            bytes => done += bytes as u64,
        }
    }
    drop(source);
    // Long enough for the last answers to end, and short enough for the connections to be kept.
    std::thread::sleep(Duration::from_millis(1500));
    if !keep_connections {
        client.network_changed();
    }
    Ok(())
}

fn open_local(path: &str) -> Result<Source, AnyError> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    Ok(Source::Local(LocalFile { file, size }))
}

/// The engine is told the format. The file name's ending decides it here.
fn format_of(location: &str) -> Result<&'static str, AnyError> {
    match Path::new(location).extension().and_then(|e| e.to_str()) {
        Some("mkv") => Ok("mkv"),
        Some("mp4") => Ok("mp4"),
        Some("ts") => Ok("ts"),
        _ => Err("the file name has to end in .mkv, .mp4 or .ts".into()),
    }
}

fn open(location: &str, start_us: i64, pause_ms: u32) -> Result<Film, AnyError> {
    let format = format_of(location)?;
    let (source, client) = if location.starts_with("http") {
        let (source, client) = open_http(location, start_us)?;
        (source, Some(client))
    } else {
        (open_local(location)?, None)
    };
    std::thread::sleep(Duration::from_millis(pause_ms.into()));
    let mut options = OpenOptions::default();
    options.start_time_us = (start_us > 0).then_some(start_us);
    let demuxer = AnyDemuxer::open_with(format, source, HeapAllocator, Limits::default(), &options)
        .map_err(|e| format!("{e:?}"))?;
    let video = demuxer
        .tracks()
        .iter()
        .find(|track| track.kind == TrackKind::Video)
        .ok_or("no video track")?;
    let video_track = video.id;
    let tick = (video.time_base.num.into(), video.time_base.den.into());
    Ok(Film {
        demuxer,
        video_track,
        tick,
        _client: client,
    })
}

impl Film {
    fn next(&mut self) -> Result<Option<PacketInfo>, AnyError> {
        let packet = self.demuxer.read_packet().map_err(|e| format!("{e:?}"))?;
        let Some(packet) = packet else {
            return Ok(None);
        };
        let is_video = packet.track_id == self.video_track;
        let time_us = if is_video {
            let ticks = i128::from(packet.pts.or(packet.dts).unwrap_or(0));
            (ticks * self.tick.0 * 1_000_000 / self.tick.1) as i64
        } else {
            0
        };
        Ok(Some(PacketInfo {
            time_us,
            bytes: packet.data.len() as u64,
            is_video,
            is_keyframe: packet.keyframe,
        }))
    }

    fn seek(&mut self, time_us: i64) -> Result<(), AnyError> {
        self.demuxer.seek(time_us).map_err(|e| format!("{e:?}"))?;
        Ok(())
    }
}

/// Watches a bit of another film from this server first: here it is the same one. Without
/// `keep_connections`, the server is known then, but the next film needs new connections.
/// Returns whether that worked.
///
/// # Safety
/// `url` has to be a string that ends in a zero byte.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn engine_watch_before(url: *const c_char, keep_connections: bool) -> bool {
    // SAFETY: the caller passes a string that ends in a zero byte.
    let url = unsafe { CStr::from_ptr(url) };
    url.to_str()
        .map_err(AnyError::from)
        .and_then(|url| watch_before(url, keep_connections))
        .inspect_err(|error| eprintln!("watch before: {error}"))
        .is_ok()
}

/// Opens a URL or a local file. `start_us` is where the program will skip to first, 0 for the beginning.
/// `pause_ms` is how long the app does something else between opening the file and the film in it.
/// `through_c` uses the library's C interface instead of the Rust one, for URLs only.
/// Returns null on failure.
///
/// # Safety
/// `location` has to be a string that ends in a zero byte.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn engine_open(
    location: *const c_char,
    start_us: i64,
    pause_ms: u32,
    through_c: bool,
) -> *mut Engine {
    // SAFETY: the caller passes a string that ends in a zero byte.
    let location = unsafe { CStr::from_ptr(location) };
    let opened = location
        .to_str()
        .map_err(AnyError::from)
        .and_then(|location| {
            if through_c {
                return c_interface::Film::open(location, start_us, pause_ms).map(Engine::C);
            }
            open(location, start_us, pause_ms).map(|film| Engine::Rust(Box::new(film)))
        });
    match opened {
        Ok(engine) => Box::into_raw(Box::new(engine)),
        Err(error) => {
            eprintln!("open: {error}");
            std::ptr::null_mut()
        }
    }
}

/// Reads the next packet. Returns 1 for a packet, 0 at the end and -1 on failure.
///
/// # Safety
/// `engine` has to come from `engine_open`, `info` has to point to a `PacketInfo`, and nothing else may use them
/// during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn engine_next(engine: *mut Engine, info: *mut PacketInfo) -> i32 {
    // SAFETY: the caller passes an open engine that nothing else uses.
    let engine = unsafe { &mut *engine };
    let next = match engine {
        Engine::Rust(film) => film.next(),
        Engine::C(film) => film.next(),
    };
    let result = match next {
        Ok(Some(result)) => result,
        Ok(None) => return 0,
        Err(error) => {
            eprintln!("read: {error}");
            return -1;
        }
    };
    // SAFETY: the caller passes a place for one PacketInfo.
    unsafe { info.write(result) };
    1
}

/// Skips to the last keyframe at or before `time_us`. Returns 0, or -1 on failure.
///
/// # Safety
/// `engine` has to come from `engine_open`, and nothing else may use it during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn engine_seek(engine: *mut Engine, time_us: i64) -> i32 {
    // SAFETY: the caller passes an open engine that nothing else uses.
    let engine = unsafe { &mut *engine };
    let done = match engine {
        Engine::Rust(film) => film.seek(time_us),
        Engine::C(film) => film.seek(time_us),
    };
    match done {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("seek: {error}");
            -1
        }
    }
}

/// Closes the film.
///
/// # Safety
/// `engine` has to come from `engine_open` and may not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn engine_close(engine: *mut Engine) {
    // SAFETY: `engine_open` made this pointer with `Box::into_raw`, and it is closed once.
    drop(unsafe { Box::from_raw(engine) });
}
