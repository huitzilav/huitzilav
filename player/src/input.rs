// SPDX-License-Identifier: MPL-2.0
// Source ranges and prefix replay follow huitzil-probe.
use crate::{
    Failure::{Open, Read as Failed},
    Options, Result,
};
use huitzil_container::{any::AnyDemuxer, detect_format as detect, id3_end};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet, Track, TransportHint};
use huitzil_hls::{
    HlsDemuxer, OpenOptions, Playlist, SegmentFetcher, SegmentRequest, SoundPlaylist,
};
use huitzil_transport_http::{
    HttpClient, HttpClientConfig, HttpConfig, HttpSource, Interrupter, Mode, SharedReader,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

#[derive(Clone)]
struct Fetcher<'a> {
    options: &'a Options,
    client: HttpClient,
    interrupt: Interrupter,
}

struct Local(File, u64);
impl ByteSource for Local {
    fn size(&self) -> Option<u64> {
        Some(self.1)
    }
    fn seekable(&self) -> bool {
        true
    }
    fn read_at(&mut self, offset: u64, b: &mut [u8]) -> std::result::Result<usize, IoError> {
        self.0.seek(SeekFrom::Start(offset))?;
        Ok(self.0.read(b)?)
    }
}

pub struct Source {
    inner: Box<dyn ByteSource>,
    range: Option<(u64, u64)>,
    prefix: Vec<u8>,
}
impl ByteSource for Source {
    fn size(&self) -> Option<u64> {
        self.range.map(|r| r.1).or_else(|| self.inner.size())
    }
    fn seekable(&self) -> bool {
        self.inner.seekable()
    }
    fn resident(&self, offset: u64, len: u64) -> bool {
        let cached = (self.prefix.len() as u64).saturating_sub(offset).min(len);
        if cached == len {
            return true;
        }
        let offset = offset + cached;
        let len = len - cached;
        if let Some((base, size)) = self.range {
            return offset >= size
                || base
                    .checked_add(offset)
                    .is_some_and(|pos| self.inner.resident(pos, len.min(size - offset)));
        }
        self.inner.resident(offset, len)
    }
    fn hint(&mut self, h: TransportHint) {
        if self.range.is_none() {
            self.inner.hint(h)
        }
    }
    fn read_at(&mut self, mut offset: u64, b: &mut [u8]) -> std::result::Result<usize, IoError> {
        if offset < self.prefix.len() as u64 {
            let mut bytes = &self.prefix[offset as usize..];
            return Ok(bytes.read(b)?);
        }
        let mut len = b.len();
        if let Some((base, size)) = self.range {
            if offset >= size {
                return Ok(0);
            }
            len = (len as u64).min(size - offset) as usize;
            offset = base.checked_add(offset).ok_or(IoError::UnexpectedEof)?;
        }
        self.inner.read_at(offset, &mut b[..len])
    }
}

pub fn origin(uri: &str) -> Option<&str> {
    let (scheme, rest) = uri.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    uri.get(..scheme.len() + 3 + authority.len())
}

impl Fetcher<'_> {
    fn source(&self, uri: &str, mode: Option<Mode>) -> std::result::Result<Source, IoError> {
        let input = &self.options.input;
        let inner: Box<dyn ByteSource> = if let Some(host) = origin(uri) {
            let mut cfg = HttpConfig::new(uri);
            if Some(host) == origin(input) {
                cfg.headers = self.options.headers.clone();
            }
            if let Some(mode) = mode {
                cfg.interrupter = Some(self.interrupt.clone());
                Box::new(HttpSource::open_with_client(&self.client, cfg, mode)?)
            } else {
                cfg.own_connections = true;
                cfg.http2 = true;
                cfg.http3 = true;
                let reader = Arc::new(SharedReader::new(&self.client, cfg));
                match reader.open() {
                    Ok(_) => Box::new(reader.view(0).with_interrupter(self.interrupt.clone())),
                    Err(huitzil_transport_http::HttpErrorKind::NoLength) => {
                        return self.source(uri, Some(Mode::Progressive));
                    }
                    Err(_) => return Err(IoError::Aborted),
                }
            }
        } else {
            if origin(input).is_some() {
                return Err(IoError::Aborted);
            }
            let path = if uri == input {
                uri
            } else {
                uri.split(['?', '#']).next().unwrap_or_default()
            };
            let file = File::open(path)?;
            let size = file.metadata()?.len();
            Box::new(Local(file, size))
        };
        Ok(Source {
            inner,
            range: None,
            prefix: vec![],
        })
    }
}
impl SegmentFetcher for Fetcher<'_> {
    type Source = Source;
    fn open(&mut self, r: &SegmentRequest<'_>) -> std::result::Result<Source, IoError> {
        let mut src = self.source(
            r.uri,
            Some(if r.byte_range.is_some() {
                Mode::Auto
            } else {
                Mode::Progressive
            }),
        )?;
        src.range = r.byte_range;
        Ok(src)
    }
}

impl Source {
    // Replay sniffed bytes so progressive streams need no rewind.
    pub fn sniff(&mut self) -> Result<&'static str> {
        let mut b = [0; 4096];
        let mut n = 0;
        while n < b.len() {
            let count = self.read_at(n as u64, &mut b[n..]).map_err(|_| Open)?;
            if count == 0 {
                break;
            }
            n += count;
        }
        self.prefix = b[..n].to_vec();
        if let Some(end) = id3_end(&self.prefix)
            && end + 4 <= huitzil_core::Limits::default().max_box_size as usize
        {
            while self.prefix.len() < end + 4 {
                let want = (end + 4 - self.prefix.len()).min(b.len());
                let count = self
                    .read_at(self.prefix.len() as u64, &mut b[..want])
                    .map_err(|_| Open)?;
                if count == 0 {
                    break;
                }
                self.prefix.extend_from_slice(&b[..count]);
            }
        }
        detect(&self.prefix).ok_or(Open)
    }
    pub fn playlist(
        mut self,
        uri: &str,
        imports: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Playlist> {
        let limits = Limits::default();
        let mut data = Vec::new();
        let mut buf = [0; 16384];
        loop {
            let n = self
                .read_at(data.len() as u64, &mut buf)
                .map_err(|_| Open)?;
            if n == 0 {
                break;
            }
            if (data.len() + n) as u64 > limits.max_hls_playlist_bytes {
                return Err(Open);
            }
            data.extend_from_slice(&buf[..n]);
        }
        huitzil_hls::parse_with_options(&data, uri, imports, &limits)
            .map(|p| p.playlist)
            .map_err(|_| Open)
    }
}

pub trait Input {
    fn tracks(&self) -> &[Track];
    fn packet(&mut self) -> Result<Option<Packet>>;
    /// The time in seconds at which the film starts, if the container says so.
    fn origin(&mut self) -> Option<f64> {
        None
    }
    /// The subtitle track that is shown. After a seek the lines that are already on the screen
    /// come too, where the container lists them.
    fn show_subtitle(&mut self, _id: Option<u32>) {}
    fn seek_to(&mut self, time: i64) -> Result<bool>;
}

macro_rules! input {
    ($ty:ty $(, $special:item)*) => {
        impl Input for $ty {
            fn tracks(&self) -> &[Track] {
                self.tracks()
            }
            fn seek_to(&mut self, time: i64) -> Result<bool> {
                self.seek(time)
                    .map(|outcome| matches!(outcome, huitzil_container::SeekOutcome::Done { .. }))
                    .map_err(|_| Failed)
            }
            fn packet(&mut self) -> Result<Option<Packet>> {
                self.read_packet().map_err(|_| Failed)
            }
            $($special)*
        }
    };
}
input!(AnyDemuxer<Source, HeapAllocator>, fn origin(&mut self) -> Option<f64> {
    Some(self.first_times().ok()?.zero_us? as f64 / 1e6)
}, fn show_subtitle(&mut self, id: Option<u32>) {
    self.deliver_earlier_subtitles(id.into_iter().collect())
});
input!(HlsDemuxer<Fetcher<'_>, HeapAllocator>);

pub fn open(options: &Options, interrupt: Interrupter) -> Result<Box<dyn Input + '_>> {
    open_named(options, interrupt, &mut Vec::new())
}

pub fn open_named<'a>(
    options: &'a Options,
    interrupt: Interrupter,
    names: &mut Vec<huitzil_hls::MediaRendition>,
) -> Result<Box<dyn Input + 'a>> {
    let fetch = Fetcher {
        options,
        interrupt,
        client: HttpClient::new(&HttpClientConfig::default()).map_err(|_| Open)?,
    };
    let mut src = fetch.source(&options.input, None).map_err(|_| Open)?;
    let limits = Limits::default();
    let format = src.sniff()?;
    if format != "hls" {
        return Ok(Box::new(
            AnyDemuxer::open(format, src, HeapAllocator, limits).map_err(|_| Open)?,
        ));
    }
    let base = if origin(&options.input).is_some() {
        options.input.clone()
    } else {
        std::path::absolute(&options.input)
            .map_err(|_| Open)?
            .into_os_string()
            .into_string()
            .map_err(|_| Open)?
    };
    let mut playlist = src.playlist(&base, None)?;
    let mut imports = None;
    let mut sound = None;
    if let Playlist::Multivariant(master) = playlist {
        let variant = master.variants.first().ok_or(Open)?;
        let list = |uri: &str| {
            fetch
                .source(uri, Some(Mode::Progressive))
                .map_err(|_| Open)?
                .playlist(uri, Some(&master.defines))
        };
        if let Some(rendition) = master.separate_sound(variant)
            && let Some(uri) = &rendition.uri
        {
            let Playlist::Media(playlist) = list(uri)? else {
                return Err(Open);
            };
            sound = Some(SoundPlaylist {
                rendition: rendition.clone(),
                playlist,
            });
        }
        if let Some(group) = variant.closed_captions.as_deref().filter(|g| *g != "NONE") {
            names.extend(
                master
                    .media
                    .into_iter()
                    .filter(|r| r.media_type == "CLOSED-CAPTIONS" && r.group_id == group),
            );
        }
        playlist = list(&variant.uri)?;
        imports = Some(master.defines);
    }
    let Playlist::Media(media) = playlist else {
        return Err(Open);
    };
    let mut options = OpenOptions::default();
    options.imports = imports;
    let film = if let Some(sound) = sound {
        let audio = fetch.clone();
        HlsDemuxer::open_with_sound(fetch, HeapAllocator, limits, media, options, audio, sound)
    } else {
        HlsDemuxer::open_with(fetch, HeapAllocator, limits, media, options)
    };
    Ok(Box::new(film.map_err(|_| Open)?))
}
