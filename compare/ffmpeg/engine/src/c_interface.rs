// SPDX-License-Identifier: MPL-2.0
//! The same film through the library's C interface, called as a C program calls it.

use std::ffi::CString;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::Duration;

use huitzil::ffi::*;

use super::{AnyError, PacketInfo, format_of};

/// The client of the whole program. It lives until the program ends.
struct SharedClient(*mut Client);
// SAFETY: the header allows calls on a client from any thread at any time.
unsafe impl Send for SharedClient {}
// SAFETY: as above.
unsafe impl Sync for SharedClient {}

/// A film, the file it is in, and what is needed to name the time of a picture.
pub struct Film {
    handle: *mut Handle,
    http: *mut Http,
    video_track: u32,
    tick: (i128, i128),
}

fn check(code: i32, what: &str) -> Result<i32, AnyError> {
    if code < 0 {
        return Err(format!("{what} returned {code}").into());
    }
    Ok(code)
}

fn client() -> Result<*mut Client, AnyError> {
    static CLIENT: OnceLock<SharedClient> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.0);
    }
    let root = std::env::var("CA").ok().map(std::fs::read).transpose()?;
    let roots = root.as_ref().map(|der| Bytes {
        data: der.as_ptr(),
        size: der.len() as u64,
    });
    let config = ClientConfig {
        struct_size: size_of::<ClientConfig>() as u32,
        // As on the Rust side, whose reader only uses HTTP/3 when it is asked to.
        flags: HUITZIL_NO_HTTP3,
        roots: roots.as_ref().map_or(null(), |bytes| bytes),
        root_count: roots.iter().len() as u64,
        ..Default::default()
    };
    let mut client = null_mut();
    // SAFETY: all pointers are live during the call.
    let code = unsafe { huitzil_client_open(&config, &mut client) };
    check(code, "huitzil_client_open")?;
    Ok(CLIENT.get_or_init(|| SharedClient(client)).0)
}

impl Film {
    pub fn open(location: &str, start_us: i64, pause_ms: u32) -> Result<Self, AnyError> {
        let format = match format_of(location)? {
            "mkv" => HUITZIL_FORMAT_MKV,
            "mp4" => HUITZIL_FORMAT_MP4,
            _ => HUITZIL_FORMAT_TS,
        };
        let resumes = start_us > 0;
        let url = CString::new(location)?;
        let request = HttpRequest {
            struct_size: size_of::<HttpRequest>() as u32,
            flags: if resumes { HUITZIL_HTTP_RESUMES } else { 0 },
            url: url.as_ptr(),
            format,
            ..Default::default()
        };
        let mut film = Self {
            handle: null_mut(),
            http: null_mut(),
            video_track: 0,
            tick: (0, 1),
        };
        // SAFETY: all pointers are live during the call.
        let code = unsafe { huitzil_http_start(client()?, &request, &mut film.http) };
        check(code, "huitzil_http_start")?;
        if pause_ms > 0 {
            // SAFETY: the download was just started.
            check(
                unsafe { huitzil_http_wait(film.http, 60_000) },
                "huitzil_http_wait",
            )?;
            std::thread::sleep(Duration::from_millis(pause_ms.into()));
        }
        let config = Config {
            struct_size: size_of::<Config>() as u32,
            format,
            flags: if resumes { HUITZIL_START_HINT } else { 0 },
            start_time_us: start_us,
            ..Default::default()
        };
        // SAFETY: the download is open, and all pointers are live during the call.
        let code = unsafe { huitzil_open_http(film.http, null(), &config, &mut film.handle) };
        check(code, "huitzil_open_http")?;
        film.find_video()?;
        Ok(film)
    }

    fn find_video(&mut self) -> Result<(), AnyError> {
        for index in 0.. {
            let mut track = Track {
                struct_size: size_of::<Track>() as u32,
                ..Default::default()
            };
            // SAFETY: the film is open and the output is live.
            let code = unsafe { huitzil_track_info(self.handle, index, &mut track) };
            check(code, "no video track: huitzil_track_info")?;
            if track.kind == HUITZIL_VIDEO {
                self.video_track = index;
                self.tick = (track.tb_num.into(), track.tb_den.into());
                break;
            }
        }
        Ok(())
    }

    pub fn next(&mut self) -> Result<Option<PacketInfo>, AnyError> {
        let mut packet = Packet {
            struct_size: size_of::<Packet>() as u32,
            ..Default::default()
        };
        // SAFETY: the film is open and the output is live.
        let code = unsafe { huitzil_read_packet(self.handle, &mut packet) };
        if check(code, "huitzil_read_packet")? == HUITZIL_END {
            return Ok(None);
        }
        let is_video = packet.track == self.video_track;
        let ticks = [packet.pts, packet.dts]
            .into_iter()
            .find(|&time| time != i64::MIN);
        let info = PacketInfo {
            time_us: if is_video {
                (i128::from(ticks.unwrap_or(0)) * self.tick.0 * 1_000_000 / self.tick.1) as i64
            } else {
                0
            },
            bytes: packet.size,
            is_video,
            is_keyframe: packet.flags & HUITZIL_KEY != 0,
        };
        // SAFETY: the packet comes from this film and is given back once.
        let code = unsafe { huitzil_packet_free(self.handle, &mut packet) };
        check(code, "huitzil_packet_free")?;
        Ok(Some(info))
    }

    pub fn seek(&mut self, time_us: i64) -> Result<(), AnyError> {
        let mut landed = 0;
        // SAFETY: the film is open and the output is live.
        let code = unsafe { huitzil_seek(self.handle, time_us, 0, &mut landed) };
        check(code, "huitzil_seek").map(drop)
    }
}

impl Drop for Film {
    fn drop(&mut self) {
        // SAFETY: both come from the library or are null, and nothing uses them any more.
        unsafe {
            huitzil_destroy(self.handle);
            huitzil_http_destroy(self.http);
        }
    }
}
