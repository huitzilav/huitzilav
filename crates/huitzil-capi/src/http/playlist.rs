// SPDX-License-Identifier: MPL-2.0
//! CAPI-D42. Identify and load the list once, then give each film its own cursor.
use super::*;
use huitzil_hls::{
    FetchedPlaylist, LoadedPlaylist, MediaPlaylist, Playlist, Reloaded, SegmentFetcher,
    SegmentRequest,
};
use huitzil_transport_http::{HttpSource, TransportStats};
use std::{sync::OnceLock, time::Instant};
mod parts;
mod reload;
mod segments;
use parts::{Beside, Front, Needed, Parts, Pending, Wanted};
use reload::Reload;
pub(crate) use segments::{Fetcher, Stream};

const MAGIC: &[u8; 7] = b"#EXTM3U";
/// How often a list is asked for if its answers are cut (HTTP-D116).
const LIST_TRIES: usize = 3;

/// What ends the waits of a film.
#[derive(Clone, Default)]
pub(super) struct Stop {
    pub flag: Arc<AtomicBool>,
    pub interrupt: Interrupter,
}

#[derive(Default)]
pub(super) struct Download {
    parts: Arc<Parts>,
    loaded: OnceLock<Lists>,
}

type Cache = Arc<Mutex<Snapshot>>;
struct Lists {
    main: Cache,
    sound: Option<(Cache, huitzil_hls::MediaRendition)>,
}

// CAPI-D47. Serialize updates to the list and its request deadline. Never
// hold this lock while opening segments or waiting for a film to finish.
struct Snapshot {
    loaded: LoadedPlaylist,
    reload: Reload,
    stats: Counters,
    /// Whether the addresses in these lists may see the login.
    trusted: bool,
    /// Whether `uri` may. That stays as it was when the list was loaded.
    own: bool,
    uri: String,
    live: bool,
    /// The latest answer, if it ends before the list in `loaded`.
    stale: Option<MediaPlaylist>,
    generation: u64,
}

/// Every address in a list.
fn named(list: &MediaPlaylist) -> impl Iterator<Item = &str> {
    list.segments
        .iter()
        .flat_map(|s| {
            let map = s.map.as_ref();
            let keys = [s.key.as_ref(), map.and_then(|m| m.key.as_ref())];
            let keys = keys.into_iter().flatten().filter_map(|k| k.uri.as_ref());
            keys.chain(map.map(|m| &m.uri)).chain([&s.uri])
        })
        .map(String::as_str)
}

impl Snapshot {
    fn update(&mut self, session: &Session) -> Result<(), IoError> {
        if self.loaded.playlist.end_list || !self.reload.begin(Instant::now()) {
            return Ok(());
        }
        let (list, trusted) = session.reload(&self.uri, self.own, self.loaded.imports.as_ref())?;
        // The film may have seen other lists than these, and that is its own affair.
        self.trusted &= trusted;
        session.trusted.set(session.trusted.get() && self.trusted);
        self.reload.loaded(list.target_duration, reload::end(&list));
        self.publish(list);
        Ok(())
    }

    fn publish(&mut self, mut list: MediaPlaylist) {
        // Give active readers stale replies for restart detection. A stale
        // ENDLIST must not disable future requests on the shared download.
        if reload::end(&list) >= reload::end(&self.loaded.playlist) {
            self.live |= list.media_sequence > self.loaded.playlist.media_sequence;
            list.start = list.start.or(self.loaded.playlist.start);
            self.loaded.playlist = list;
            self.stale = None;
        } else {
            self.stale = Some(list);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    /// The latest answer, parsed (HLS-D50).
    fn latest(&self) -> Reloaded {
        let list = self.stale.as_ref().unwrap_or(&self.loaded.playlist);
        Reloaded::List(Box::new(list.clone()))
    }
}

impl Download {
    pub fn restricted(allowed: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self {
            parts: Arc::new(Parts::restricted(Box::new(allowed))),
            loaded: OnceLock::new(),
        }
    }
    pub fn close(&self) {
        self.parts.close();
    }
    pub fn resize(&self, bytes: u32) {
        self.parts.resize(bytes);
    }
    pub fn active(&self) -> bool {
        self.parts.playlist.load(Ordering::Acquire)
    }
    pub fn is_loaded(&self) -> bool {
        self.loaded.get().is_some()
    }
    pub fn stats(&self) -> TransportStats {
        self.parts.stats()
    }
    pub fn last_error(&self) -> Option<HttpErrorKind> {
        self.parts.last_error()
    }
    pub fn last_list(&self) -> Option<Instant> {
        self.parts.last_list()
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

    pub fn load(
        &self,
        reader: Arc<SharedReader>,
        url: &str,
        format: u32,
        stop: Stop,
    ) -> Result<(), Status> {
        let limits = Limits::default();
        let Some(probe) = Self::identify(&reader, url, format, limits.max_hls_playlist_bytes)?
        else {
            return Ok(());
        };
        self.parts.playlist.store(true, Ordering::Release);
        let session = Session {
            reader,
            parts: self.parts.clone(),
            interrupt: stop.interrupt,
            flag: stop.flag,
            stats: Default::default(),
            failure: Default::default(),
            request_error: Default::default(),
            trusted: Cell::new(true),
            opening: Rc::new(Cell::new(true)),
        };
        let mut loader = Loader {
            main: &session,
            probe,
            start: Instant::now(),
            sound: None,
        };
        let (loaded, sound) =
            session.result(huitzil_hls::load_with_sound(url, &limits, &mut loader))?;
        let sound = if let Some(sound) = sound {
            let (audio, start, _) = loader.sound.ok_or(Status::Internal)?;
            let audio_list = LoadedPlaylist {
                playlist: sound.playlist,
                imports: loaded.imports.clone(),
            };
            Some((
                Snapshot::new(audio_list, &audio, start, true)?,
                sound.rendition,
            ))
        } else {
            None
        };
        let main = Snapshot::new(loaded, &session, loader.start, sound.is_some())?;
        let _ = self.loaded.set(Lists { main, sound });
        Ok(())
    }

    pub fn open(
        &self,
        reader: Arc<SharedReader>,
        mut context: OpenContext,
        asked: Instant,
        out: *mut *mut Handle,
    ) -> Result<Status, Status> {
        if !matches!(context.config.format, 0 | HLS) {
            return Err(Status::Arg);
        }
        let lists = self.loaded.get().ok_or(Status::Internal)?;
        let cache = &lists.main;
        let mut snapshot = cache.lock().unwrap();
        context.stats.set(Counters {
            struct_size: size_of::<Counters>() as _,
            ..snapshot.stats
        });
        let interrupt = context.network.get_or_insert_default().clone();
        let session = Rc::new(Session {
            reader,
            parts: self.parts.clone(),
            interrupt,
            flag: context.flag.clone(),
            trusted: Cell::new(snapshot.trusted),
            stats: context.stats.clone(),
            failure: Default::default(),
            request_error: Default::default(),
            opening: Rc::new(Cell::new(true)),
        });
        if snapshot.live || snapshot.loaded.playlist.segments.is_empty() {
            session.result(snapshot.update(&session).map_err(Into::into))?;
            snapshot.stats = session.stats.get();
        }
        let fetcher = Fetcher::new(session.clone(), &snapshot, cache.clone());
        let loaded = LoadedPlaylist {
            playlist: snapshot.loaded.playlist.clone(),
            imports: snapshot.loaded.imports.clone(),
        };
        drop(snapshot);
        let sound = if let Some((cache, rendition)) = &lists.sound {
            let mut snapshot = cache.lock().unwrap();
            let audio = Rc::new(Session {
                trusted: Cell::new(snapshot.trusted),
                ..session.as_ref().clone()
            });
            audio.result(snapshot.update(&audio).map_err(Into::into))?;
            let fetch = Fetcher::new(audio, &snapshot, cache.clone());
            Some((
                hls::Parts::Network(Box::new(fetch)),
                huitzil_hls::SoundPlaylist {
                    playlist: snapshot.loaded.playlist.clone(),
                    rendition: rendition.clone(),
                },
            ))
        } else {
            None
        };
        let result = hls::finish(
            context,
            hls::Owner::Network(session.clone()),
            hls::Parts::Network(Box::new(fetcher)),
            loaded,
            sound,
            asked,
            out,
        );
        session.opening.set(false);
        result
    }
}

type Requested = Option<Result<Pending, IoError>>;
// CAPI-D48. Start both children with the master’s trust. Only request accounting,
// interruption and the error of this operation belong to the whole film.
struct Loader<'a> {
    main: &'a Session,
    probe: bool,
    start: Instant,
    sound: Option<(Session, Instant, Requested)>,
}
impl huitzil_hls::PlaylistFetcher for Loader<'_> {
    fn upcoming_sound(&mut self, uri: &str) {
        self.main.parts.sound.store(true, Ordering::Release);
        let audio = self.main.clone();
        let start = Instant::now();
        let pending = audio.start(uri, Wanted::List);
        self.sound = Some((audio, start, Some(pending)));
    }
    fn fetch(&mut self, uri: &str, sound: bool) -> Result<FetchedPlaylist, IoError> {
        if sound {
            let (session, _, pending) = self.sound.as_mut().ok_or(IoError::UnexpectedEof)?;
            session.receive(uri, pending.take().ok_or(IoError::UnexpectedEof)??, false)
        } else {
            self.start = Instant::now();
            self.main.fetch(uri, std::mem::take(&mut self.probe))
        }
    }
}

impl Snapshot {
    fn new(
        loaded: LoadedPlaylist,
        session: &Session,
        start: Instant,
        joined: bool,
    ) -> Result<Cache, Status> {
        let list = &loaded.playlist;
        if list
            .segments
            .iter()
            .any(|s| s.key.as_ref().is_some_and(|k| k.is_encrypted()))
        {
            return Err(Status::Unsupported);
        }
        let reload = Reload::new(start, list.target_duration, reload::end(list));
        let live =
            joined || list.playlist_type.is_none() && list.media_sequence > 0 && !list.end_list;
        Ok(Arc::new(Mutex::new(Self {
            uri: list.uri.clone(),
            loaded,
            reload,
            stats: session.stats.get(),
            trusted: session.trusted.get(),
            own: session.trusted.get(),
            live,
            stale: None,
            generation: 0,
        })))
    }
}

#[derive(Clone)]
pub(crate) struct Session {
    reader: Arc<SharedReader>,
    parts: Arc<Parts>,
    interrupt: Interrupter,
    flag: Arc<AtomicBool>,
    stats: Rc<Cell<Counters>>,
    failure: Rc<Cell<Option<Status>>>,
    request_error: Rc<Cell<Option<HttpErrorKind>>>,
    opening: Rc<Cell<bool>>,
    /// Whether what is asked for next may see the login (HTTP-D50).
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
        let original = self.request_error.take();
        result.map_err(|e| {
            // Rechecking the window after a failed segment may have cleared its status.
            if let Some(kind) = original
                && matches!(e, huitzil_hls::Error::Io(_))
            {
                self.parts.error(Some(kind));
                return e.into();
            }
            failure.unwrap_or_else(|| e.into())
        })
    }
    fn record_error(&self, error: Option<HttpErrorKind>) {
        if self.request_error.get().is_none() {
            self.request_error.set(error);
        }
        self.parts.error(error);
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
        self.record_error(if result.is_err() {
            source.monitor().last_error()
        } else {
            None
        });
        result
    }
    /// A newer list, and whether what it names may see the login (CAPI-D43). Every request for one
    /// begins at the list's own address (`own`: whether that may), so another host that gave an answer
    /// has no say in the next one. But it must not choose an address at the origin that gets the login.
    fn reload(
        &self,
        uri: &str,
        own: bool,
        imports: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<(MediaPlaylist, bool), IoError> {
        let before = self.trusted.replace(own);
        let list = self.fetch(uri, false);
        let list = list.and_then(|response| self.parse_reload(&response, uri, imports));
        let answer = self.trusted.replace(before);
        let list = list?;
        let trusted = answer || !named(&list).any(|uri| self.reader.shows_login_to(uri));
        Ok((list, trusted))
    }
    fn parse_reload(
        &self,
        response: &FetchedPlaylist,
        uri: &str,
        imports: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<MediaPlaylist, IoError> {
        let parsed = huitzil_hls::parse_with_options(
            &response.bytes,
            response.effective_uri.as_deref().unwrap_or(uri),
            imports,
            &Limits::default(),
        )
        .map_err(|e| self.fail(e.into()))?;
        let Playlist::Media(list) = parsed.playlist else {
            return Err(self.fail(Status::Data));
        };
        Ok(list)
    }
    fn fetch(&self, uri: &str, probe: bool) -> Result<FetchedPlaylist, IoError> {
        let pending = self.start(uri, Wanted::List)?;
        self.receive(uri, pending, probe)
    }
    /// A list that is cut may be another one by the time the rest comes, so it begins anew, and at the
    /// first address. Only the answer that counts says whether its files may see the login.
    fn receive(
        &self,
        uri: &str,
        mut pending: Pending,
        probe: bool,
    ) -> Result<FetchedPlaylist, IoError> {
        let mut tries = 1;
        loop {
            let earlier = self.request_error.get();
            let (source, bytes) = self.list(pending, probe)?;
            let error = source.monitor().last_error();
            let cut = bytes.is_err() && matches!(error, Some(HttpErrorKind::StreamLost { .. }));
            if cut && tries < LIST_TRIES {
                tries += 1;
                self.request_error.set(earlier);
                pending = self.start(uri, Wanted::List)?;
                continue;
            }
            let bytes = bytes?;
            // Trust follows the entire chain from master to media.
            self.trusted.set(source.part_trusted());
            return Ok(FetchedPlaylist {
                bytes,
                effective_uri: Some(source.final_url().to_owned()),
            });
        }
    }

    /// One answer, as far as it came.
    fn list(
        &self,
        pending: Pending,
        probe: bool,
    ) -> Result<(HttpSource, Result<Vec<u8>, IoError>), IoError> {
        let segment = self.request_error.take();
        let result = self.wait(pending, false);
        // If the list is gone too, that explains the missing segment.
        if segment.is_some() && self.request_error.get() != Some(HttpErrorKind::Gone) {
            self.request_error.set(segment);
        }
        let mut source = result?;
        let bytes = self.list_bytes(&mut source, probe);
        Ok((source, bytes))
    }

    fn list_bytes(&self, source: &mut HttpSource, probe: bool) -> Result<Vec<u8>, IoError> {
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
            let n = self.read(source, bytes.len() as u64, &mut buf[..n])?;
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
                return Ok(bytes);
            }
        }
    }
}
