// SPDX-License-Identifier: MPL-2.0
//! CAPI-D42. Identify and load the list once, then give each film its own cursor.
use super::*;
use huitzil_hls::{FetchedPlaylist, LoadedPlaylist, Playlist, SegmentFetcher, SegmentRequest};
use huitzil_transport_http::HttpSource;
use std::{sync::OnceLock, time::Instant};
mod parts;
mod reload;
mod segments;
use parts::{Parts, Pending};
use reload::Reload;
pub(crate) use segments::{Fetcher, Stream};

const MAGIC: &[u8; 7] = b"#EXTM3U";

#[derive(Default)]
pub(super) struct Download {
    parts: Arc<Parts>,
    loaded: OnceLock<(LoadedPlaylist, Reload, Counters, bool)>,
}

impl Download {
    pub fn close(&self) {
        self.parts.close();
    }
    pub fn resize(&self, bytes: u32) {
        self.parts.resize(bytes);
    }
    pub fn active(&self) -> bool {
        self.parts.playlist.load(Ordering::Acquire)
    }
    pub fn info(&self, info: &mut HttpInfo, s: huitzil_transport_http::TransportStats) {
        if self.active() {
            self.parts.info(info, s);
        }
    }

    fn identify(
        reader: &SharedReader,
        url: &str,
        format: u32,
        max: u64,
    ) -> Result<Option<bool>, Status> {
        let suffix = url
            .parse::<::http::Uri>()
            .is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".m3u8"));
        if format == HLS || (format == 0 && suffix) {
            return Ok(Some(false));
        }
        match reader.open() {
            Err(HttpErrorKind::NoLength) if format == 0 => Ok(Some(true)),
            Err(_) => Err(Status::Io),
            Ok(size) if format == 0 && (7..max).contains(&size) => {
                let mut buf = [0; 7];
                let mut n = reader.peek(0, &mut buf);
                while n < buf.len() {
                    let read = reader
                        .read_at(n as u64, &mut buf[n..])
                        .map_err(|_| Status::Io)?;
                    if read == 0 {
                        break;
                    }
                    n += read;
                }
                Ok((buf == *MAGIC).then_some(false))
            }
            Ok(_) => Ok(None),
        }
    }

    pub fn load(&self, reader: Arc<SharedReader>, url: &str, format: u32) -> Result<(), Status> {
        let limits = Limits::default();
        let Some(mut probe) = Self::identify(&reader, url, format, limits.max_hls_playlist_bytes)?
        else {
            return Ok(());
        };
        self.parts.playlist.store(true, Ordering::Release);
        let session = Session {
            reader,
            parts: self.parts.clone(),
            interrupt: Interrupter::new(),
            flag: Default::default(),
            stats: Default::default(),
            failure: Cell::new(None),
            trusted: Cell::new(true),
            opening: Cell::new(true),
        };
        let mut start = Instant::now();
        let loaded = session.result(huitzil_hls::load_media_playlist(url, &limits, |uri| {
            start = Instant::now();
            session.fetch(uri, std::mem::take(&mut probe))
        }))?;
        if loaded
            .playlist
            .segments
            .iter()
            .any(|s| s.key.as_ref().is_some_and(|k| k.is_encrypted()))
        {
            return Err(Status::Unsupported);
        }
        let reload = Reload::new(
            start,
            loaded.playlist.target_duration,
            loaded.playlist.segments.len(),
        );
        let _ = self
            .loaded
            .set((loaded, reload, session.stats.get(), session.trusted.get()));
        Ok(())
    }

    pub fn open(
        &self,
        reader: Arc<SharedReader>,
        mut context: OpenContext,
        out: *mut *mut Handle,
    ) -> Result<Status, Status> {
        if !matches!(context.config.format, 0 | HLS) {
            return Err(Status::Arg);
        }
        let (loaded, reload, stats, trusted) = self.loaded.get().ok_or(Status::Internal)?;
        context.stats.set(Counters {
            struct_size: size_of::<Counters>() as _,
            ..*stats
        });
        let interrupt = Interrupter::new();
        context.network = Some(interrupt.clone());
        let session = Rc::new(Session {
            reader,
            parts: self.parts.clone(),
            interrupt,
            flag: context.flag.clone(),
            trusted: Cell::new(*trusted),
            stats: context.stats.clone(),
            failure: Cell::new(None),
            opening: Cell::new(true),
        });
        let fetcher = Fetcher::new(session.clone(), loaded, *reload);
        let result = hls::finish(
            context,
            hls::Owner::Network(session.clone()),
            hls::Parts::Network(Box::new(fetcher)),
            LoadedPlaylist {
                playlist: loaded.playlist.clone(),
                imports: loaded.imports.clone(),
            },
            out,
        );
        session.opening.set(false);
        result
    }
}

pub(crate) struct Session {
    reader: Arc<SharedReader>,
    parts: Arc<Parts>,
    interrupt: Interrupter,
    flag: Arc<AtomicBool>,
    stats: Rc<Cell<Counters>>,
    failure: Cell<Option<Status>>,
    opening: Cell<bool>,
    trusted: Cell<bool>,
}

impl Session {
    pub(crate) fn poll(&self) -> Result<(), IoError> {
        if self.parts.closed.load(Ordering::Acquire) {
            return Err(IoError::Aborted);
        }
        if self.flag.load(Ordering::Relaxed) {
            return Err(IoError::Interrupted);
        }
        Ok(())
    }
    fn fail(&self, status: Status) -> IoError {
        self.failure.set(Some(status));
        IoError::Other("HLS request failed".into())
    }
    pub(crate) fn result<T>(&self, result: Result<T, huitzil_hls::Error>) -> Result<T, Status> {
        let failure = self.failure.take();
        result.map_err(|e| failure.unwrap_or_else(|| e.into()))
    }
    fn read(&self, source: &mut HttpSource, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.poll()?;
        let result = source.read_at(offset, buf);
        let mut stats = self.stats.get();
        stats.reads = stats.reads.saturating_add(1);
        stats.bytes_read = stats
            .bytes_read
            .saturating_add(result.as_ref().copied().unwrap_or(0) as u64);
        self.stats.set(stats);
        self.poll()?;
        self.parts.error(if result.is_err() {
            source.monitor().last_error()
        } else {
            None
        });
        result
    }
    fn fetch(&self, uri: &str, probe: bool) -> Result<FetchedPlaylist, IoError> {
        let mut source = self.wait(self.start(uri, false, false)?, false)?;
        // Trust follows the entire chain from master to media to reloads.
        self.trusted.set(source.part_trusted());
        let max = Limits::default().max_hls_playlist_bytes;
        let mut buf = [0; 8192];
        let mut bytes = Vec::new();
        loop {
            let left = max - bytes.len() as u64;
            let n = if bytes.len() < MAGIC.len() {
                MAGIC.len() - bytes.len()
            } else {
                (left + 1).min(buf.len() as u64) as usize
            };
            let n = self.read(&mut source, bytes.len() as u64, &mut buf[..n])?;
            if n as u64 > left {
                return Err(self.fail(Status::Limit));
            }
            bytes
                .try_reserve(n)
                .map_err(|_| self.fail(Status::Memory))?;
            bytes.extend_from_slice(&buf[..n]);
            if bytes.len() <= MAGIC.len()
                && (!MAGIC.starts_with(&bytes) || (n == 0 && bytes.len() < MAGIC.len()))
            {
                if probe {
                    self.parts.error(Some(HttpErrorKind::NoLength));
                    return Err(self.fail(Status::Io));
                }
                return Err(self.fail(Status::Data));
            }
            if n == 0 {
                break;
            }
        }
        Ok(FetchedPlaylist {
            bytes,
            effective_uri: Some(source.final_url().to_owned()),
        })
    }
}
