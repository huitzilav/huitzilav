// SPDX-License-Identifier: MPL-2.0
//! CAPI-D36. A download owns the opening wait. Once open, each film owns a reader view.
use super::*;
use crate::ffi::*;
use huitzil_core::{HintPriority, TransportHint};
use huitzil_transport_http::{HttpClient, HttpErrorKind, Interrupter, SharedReader};
use std::{
    sync::{Condvar, Mutex, RwLock},
    time::Duration,
};
mod config;
#[cfg(feature = "hls")]
pub(crate) mod lists;
#[cfg(feature = "hls")]
pub(crate) mod playlist;
pub(super) mod saved;

// A callback holds a read guard until it returns. Only destroy takes the write
// lock. In particular login can replace the headers while destroy waits.
type Gate = Arc<RwLock<bool>>;
pub struct Client {
    client: HttpClient,
    flags: u32,
    enabled: Gate,
}

pub struct Http {
    reader: Arc<SharedReader>,
    opening: Arc<Opening>,
    enabled: Gate,
}
struct Opening {
    state: Mutex<u32>,
    changed: Condvar,
    failure: std::sync::OnceLock<Status>,
    #[cfg(feature = "hls")]
    playlist: playlist::Download,
}

fn live<'a, T>(p: *mut T) -> Result<&'a T, Status> {
    check(p)?;
    // SAFETY: The host keeps this library object alive for the call. Only
    // shared references are taken until destroy has excluded callbacks too.
    Ok(unsafe { &*p })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_open(
    cfg: *const ClientConfig,
    out: *mut *mut Client,
) -> i32 {
    guard(|| {
        check(out)?;
        let cfg = if cfg.is_null() {
            ClientConfig::default()
        } else {
            input(cfg)?
        };
        write(out, Box::into_raw(Box::new(Client::new(cfg)?)));
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_network_changed(client: *mut Client) -> i32 {
    guard(|| {
        live(client)?.client.network_changed();
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_destroy(client: *mut Client) -> i32 {
    guard(|| {
        if !client.is_null() {
            *live(client)?.enabled.write().unwrap() = false;
            // SAFETY: The host releases this client once, outside all other calls.
            drop(unsafe { Box::from_raw(client) });
        }
        Ok(Status::Ok)
    })
}

impl Opening {
    fn run(&self, reader: Arc<SharedReader>, #[cfg(feature = "hls")] address: (String, u32)) {
        let result = catch_unwind(AssertUnwindSafe(|| {
            #[cfg(feature = "hls")]
            {
                let stop = playlist::Stop::default();
                self.playlist.load(reader, &address.0, address.1, stop)
            }
            #[cfg(not(feature = "hls"))]
            {
                reader.open().map(|_| ()).map_err(|_| Status::Io)
            }
        }))
        .unwrap_or(Err(Status::Internal));
        let mut state = self.state.lock().unwrap();
        if *state == HUITZIL_HTTP_CONNECTING {
            *state = if let Err(error) = result {
                let _ = self.failure.set(error);
                HUITZIL_HTTP_FAILED
            } else {
                HUITZIL_HTTP_READY
            };
            self.changed.notify_all();
        }
    }
    fn wait(&self, timeout: Option<Duration>) -> Result<(), Status> {
        let state = self.state.lock().unwrap();
        let pending = |s: &mut u32| *s == HUITZIL_HTTP_CONNECTING;
        let state = match timeout {
            Some(t) => {
                self.changed
                    .wait_timeout_while(state, t, pending)
                    .unwrap()
                    .0
            }
            None => self.changed.wait_while(state, pending).unwrap(),
        };
        match *state {
            HUITZIL_HTTP_READY => Ok(()),
            HUITZIL_HTTP_CONNECTING => Err(Status::NotReady),
            HUITZIL_HTTP_CLOSED => Err(Status::Aborted),
            _ => Err(*self.failure.get().unwrap_or(&Status::Io)),
        }
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_start(
    client: *mut Client,
    req: *const HttpRequest,
    out: *mut *mut Http,
) -> i32 {
    guard(|| {
        check(out)?;
        let req = input(req)?;
        let reader = Arc::new(live(client)?.reader(req)?);
        #[cfg(feature = "hls")]
        let address = (config::text(req.url)?.to_owned(), req.format);
        let opening = Arc::new(Opening {
            failure: Default::default(),
            #[cfg(feature = "hls")]
            playlist: Default::default(),
            state: Mutex::new(HUITZIL_HTTP_CONNECTING),
            changed: Condvar::new(),
        });
        let enabled = Arc::new(RwLock::new(true));
        let h = Box::into_raw(Box::new(Http {
            reader: reader.clone(),
            opening: opening.clone(),
            enabled: enabled.clone(),
        }));
        if let Some(login) = req.login {
            let (opaque, handle) = (req.opaque as usize, h as usize);
            reader.on_login(
                Duration::from_millis(config::default_ms(req.login_timeout_ms, 15_000)),
                move |_| {
                    let active = enabled.read().unwrap();
                    if *active {
                        login(opaque as Ptr, handle as *mut Http)
                    }
                },
            );
        }
        if std::thread::Builder::new()
            .name("hz-c-open".into())
            .spawn(move || {
                opening.run(
                    reader,
                    #[cfg(feature = "hls")]
                    address,
                )
            })
            .is_err()
        {
            // SAFETY: No thread started and the host hasn't received this pointer.
            drop(unsafe { Box::from_raw(h) });
            return Err(Status::Memory);
        }
        write(out, h);
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_wait(h: *mut Http, timeout_ms: u32) -> i32 {
    guard(|| {
        live(h)?
            .opening
            .wait(Some(Duration::from_millis(timeout_ms.into())))?;
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_set_headers(
    h: *mut Http,
    headers: *const Header,
    count: u64,
) -> i32 {
    guard(|| {
        live(h)?
            .reader
            .set_headers(config::headers(headers, count)?);
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_set_buffer(h: *mut Http, bytes: u64) -> i32 {
    guard(|| {
        let file = live(h)?;
        file.reader.set_stream_buffer(config::buffer(bytes));
        #[cfg(feature = "hls")]
        file.opening.playlist.resize(config::buffer(bytes));
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_close(h: *mut Http) -> i32 {
    guard(|| {
        let h = live(h)?;
        *h.opening.state.lock().unwrap() = HUITZIL_HTTP_CLOSED;
        h.opening.changed.notify_all();
        #[cfg(feature = "hls")]
        h.opening.playlist.close();
        h.reader.close();
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_destroy(h: *mut Http) -> i32 {
    guard(|| {
        if !h.is_null() {
            let file = live(h)?;
            // No film can exist while connecting. Cancel even though the
            // opening thread still has a reference. Once ready the last view
            // drops the reader and closes it, in either order of destruction.
            if *file.opening.state.lock().unwrap() == HUITZIL_HTTP_CONNECTING {
                #[cfg(feature = "hls")]
                file.opening.playlist.close();
                file.reader.close();
            }
            *file.enabled.write().unwrap() = false;
            // SAFETY: Even login's set_headers has returned. The host gives
            // up the pointer exactly once and has stopped using it.
            drop(unsafe { Box::from_raw(h) });
        }
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_open_http(
    h: *mut Http,
    a: *const Allocator,
    c: *const Config,
    out: *mut *mut Handle,
) -> i32 {
    guard(|| {
        check(out)?;
        let file = live(h)?;
        let mut context = OpenContext::new(a, c)?;
        file.opening.wait(None)?;
        #[cfg(feature = "hls")]
        if file.opening.playlist.active() {
            let asked = std::time::Instant::now();
            return file
                .opening
                .playlist
                .open(file.reader.clone(), context, asked, out);
        }
        let interrupt = Interrupter::new();
        let view = file.reader.view(0).with_interrupter(interrupt.clone());
        context.network = Some(interrupt);
        open_file(context, Input::Network(view), out)
    })
}

fn reason(error: Option<HttpErrorKind>) -> (u32, u32) {
    use HttpErrorKind::*;
    match error {
        None | Some(Aborted | Interrupted) => (HUITZIL_HTTP_NO_ERROR, 0),
        Some(Unauthorized) => (HUITZIL_HTTP_STATUS, 401),
        Some(Forbidden) => (HUITZIL_HTTP_STATUS, 403),
        Some(NotFound) => (HUITZIL_HTTP_STATUS, 404),
        Some(Gone) => (HUITZIL_HTTP_STATUS, 410),
        Some(RangeNotSatisfiable) => (HUITZIL_HTTP_STATUS, 416),
        Some(
            Status(n)
            | RetryExhausted {
                last_status: Some(n),
            },
        ) => (HUITZIL_HTTP_STATUS, n.into()),
        Some(RetryExhausted { last_status: None } | StreamLost { .. }) => {
            (HUITZIL_HTTP_UNREACHABLE, 0)
        }
        Some(Tls) => (HUITZIL_HTTP_TLS, 0),
        Some(SourceChanged) => (HUITZIL_HTTP_CHANGED, 0),
        Some(NoLength) => (HUITZIL_HTTP_NO_LENGTH, 0),
        Some(UnexpectedRange | Truncated { .. }) => (HUITZIL_HTTP_BAD_ANSWER, 0),
        Some(InvalidInput) => (HUITZIL_HTTP_BAD_REQUEST, 0),
    }
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_get_info(h: *mut Http, out: *mut HttpInfo) -> i32 {
    guard(|| {
        descriptor(out)?;
        let file = live(h)?;
        let state = *file.opening.state.lock().unwrap();
        #[allow(unused_mut)]
        let (mut s, mut error) = (file.reader.stats(), file.reader.last_error());
        #[allow(unused_mut)]
        let mut size = file.reader.view(0).size();
        #[cfg(feature = "hls")]
        if file.opening.playlist.active() {
            size = None;
            s.buffered_bytes = 0;
            s += file.opening.playlist.stats();
            error = file.opening.playlist.last_error();
        }
        let (error, http_status) = reason(error);
        let info = HttpInfo {
            struct_size: size_of::<HttpInfo>() as _,
            state,
            error,
            http_status,
            size: size.unwrap_or(u64::MAX),
            bytes_received: s.bytes_received,
            buffered_bytes: s.buffered_bytes,
            requests: s.requests,
            reconnects: s.reconnects,
            retries: s.retries,
            waits: s.waited_reads,
            wait_us: s.read_wait_time.as_micros() as _,
            longest_wait_us: s.longest_read_wait.as_micros() as _,
            download_us: s.download_time.as_micros() as _,
            ..Default::default()
        };
        write(out, info);
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_read_at(h: Ptr, offset: u64, buf: *mut u8, len: u64) -> i64 {
    catch_unwind(|| {
        let file = live(h.cast::<Http>())?;
        check(buf)?;
        if !fits_slice(buf.addr(), len) {
            return Err(Status::Arg);
        }
        file.opening.wait(None)?;
        #[cfg(feature = "hls")]
        if file.opening.playlist.active() {
            return Err(Status::Unsupported);
        }
        // SAFETY: The caller grants exclusive use of len writable bytes. C
        // may supply uninitialized memory, so initialize before borrowing.
        let dst = unsafe {
            buf.write_bytes(0, len as usize);
            std::slice::from_raw_parts_mut(buf, len as usize)
        };
        file.reader
            .read_at(offset, dst)
            .map(|n| n as i64)
            .map_err(|e| match e {
                HttpErrorKind::Aborted | HttpErrorKind::Interrupted => Status::Aborted,
                HttpErrorKind::InvalidInput => Status::Arg,
                _ => Status::Io,
            })
    })
    .unwrap_or(Err(Status::Internal))
    .unwrap_or_else(|s| s as i64)
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_resident(h: Ptr, offset: u64, len: u64) -> i32 {
    catch_unwind(|| {
        live(h.cast::<Http>()).is_ok_and(|file| {
            #[cfg(feature = "hls")]
            if file.opening.playlist.active() {
                return false;
            }
            file.reader.resident(offset, len)
        }) as i32
    })
    .unwrap_or(0)
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_http_hint(h: Ptr, hint: *const Hint) {
    let _ = catch_unwind(|| {
        let Ok(file) = live(h.cast::<Http>()) else {
            return;
        };
        #[cfg(feature = "hls")]
        if file.opening.playlist.active() {
            return;
        }
        let Ok(Hint {
            kind,
            offset,
            len,
            priority,
            ..
        }) = input(hint)
        else {
            return;
        };
        file.reader.hint(match kind {
            HUITZIL_WILL_READ => TransportHint::WillRead {
                offset,
                len,
                priority: if priority == HUITZIL_NOW {
                    HintPriority::Now
                } else {
                    HintPriority::Soon
                },
            },
            HUITZIL_INDEX_AT => TransportHint::IndexAt { offset, len },
            HUITZIL_SEEK_TARGET => TransportHint::SeekTarget { offset, len },
            HUITZIL_LANDING => TransportHint::Landing { offset, len },
            HUITZIL_KEEP => TransportHint::Keep { offset, len },
            HUITZIL_SEQUENTIAL => TransportHint::Sequential,
            _ => return,
        });
    });
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_save(
    client: *mut Client,
    out: *mut u8,
    cap: u64,
    needed: *mut u64,
) -> i32 {
    guard(|| {
        check(needed)?;
        write(needed, 0);
        let client = live(client)?;
        if (cap != 0 && out.is_null()) || !fits_slice(out.addr(), cap) {
            return Err(Status::Arg);
        }
        let block = saved::encode(&client.client.http3_servers())?;
        write(needed, block.len() as u64);
        if cap < block.len() as u64 {
            return Err(Status::Limit);
        }
        // SAFETY: The caller lends cap writable bytes, disjoint from the private block.
        unsafe { ptr::copy_nonoverlapping(block.as_ptr(), out, block.len()) }
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_client_restore(
    client: *mut Client,
    data: *const u8,
    len: u64,
) -> i32 {
    guard(|| {
        let client = live(client)?;
        let servers = saved::decode(bytes(data, len)?)?;
        #[cfg(feature = "http3")]
        client.client.restore_http3_servers(servers);
        #[cfg(not(feature = "http3"))]
        let _ = (client, servers);
        Ok(Status::Ok)
    })
}
