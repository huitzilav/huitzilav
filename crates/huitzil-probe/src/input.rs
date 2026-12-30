// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{ByteSource, IoError, Limits, TransportHint};
use huitzil_hls::{Playlist, SegmentFetcher, SegmentRequest};
use huitzil_transport_http::{
    HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, HttpSource, Mode, SharedReader,
    TransportMonitor, TransportStats,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, OnceLock};

pub type Totals = Arc<Mutex<TransportStats>>;
#[derive(Clone)]
pub struct Fetcher<'a> {
    pub input: &'a str,
    pub proxy: Option<&'a str>,
    pub headers: &'a [(String, String)],
    pub mode: Mode,
    pub timeout_ms: u32,
    pub totals: Totals,
    pub client: Arc<OnceLock<HttpClient>>,
}

struct Local(File, u64);
impl ByteSource for Local {
    fn size(&self) -> Option<u64> {
        Some(self.1)
    }
    fn seekable(&self) -> bool {
        true
    }
    fn read_at(&mut self, offset: u64, b: &mut [u8]) -> Result<usize, IoError> {
        self.0.seek(SeekFrom::Start(offset))?;
        Ok(self.0.read(b)?)
    }
}

enum Monitor {
    Source(TransportMonitor),
    Shared(Arc<SharedReader>),
}

pub struct Source {
    inner: Box<dyn ByteSource>,
    range: Option<(u64, u64)>,
    prefix: Vec<u8>,
    monitor: Option<(Monitor, Totals)>,
}
// Fold completed segments immediately, even on long playlists.
impl Drop for Source {
    fn drop(&mut self) {
        if let Some((monitor, total)) = &self.monitor {
            let s = match monitor {
                Monitor::Source(m) => m.stats(),
                Monitor::Shared(r) => {
                    let s = r.stats();
                    r.close();
                    s
                }
            };
            if let Ok(mut t) = total.lock() {
                t.requests += s.requests;
                t.bytes_received += s.bytes_received;
                t.cache_hits += s.cache_hits;
                t.cache_misses += s.cache_misses;
                t.retries += s.retries;
                t.reconnects += s.reconnects;
                t.interrupted_bytes += s.interrupted_bytes;
            }
        }
    }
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
    fn read_at(&mut self, mut offset: u64, b: &mut [u8]) -> Result<usize, IoError> {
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
    pub fn open_input(&self, uri: &str) -> super::Result<Source> {
        self.source(uri).map_err(|_| {
            if origin(uri).is_some() {
                (3, "HTTP request failed")
            } else {
                super::OPEN
            }
        })
    }

    fn source(&self, uri: &str) -> Result<Source, IoError> {
        let mut monitor = None;
        let inner: Box<dyn ByteSource> = if let Some(host) = origin(uri) {
            let mut cfg = HttpConfig::new(uri);
            cfg.proxy = self.proxy.map(str::to_owned);
            cfg.retry.total_window_ms = u64::from(self.timeout_ms);
            cfg.connect_timeout_ms = cfg.connect_timeout_ms.min(self.timeout_ms);
            if Some(host) == origin(self.input) {
                cfg.headers = self.headers.to_vec()
            }
            if self.mode == Mode::Auto && self.proxy.is_none() {
                let mut h3_cfg = cfg.clone();
                h3_cfg.own_connections = true;
                h3_cfg.http2 = true;
                h3_cfg.http3 = true;
                let client = self.client.get_or_init(|| {
                    let client_cfg = HttpClientConfig {
                        connect_timeout_ms: h3_cfg.connect_timeout_ms,
                        ..Default::default()
                    };
                    HttpClient::new(&client_cfg).expect("HTTP client")
                });
                let reader = Arc::new(SharedReader::new(client, h3_cfg));
                match reader.open() {
                    Ok(_) => {
                        monitor = Some((Monitor::Shared(reader.clone()), self.totals.clone()));
                        Box::new(reader.view(0))
                    }
                    Err(HttpErrorKind::NoLength) => {
                        reader.close();
                        let http = HttpSource::open(cfg, Mode::Progressive)?;
                        monitor = Some((Monitor::Source(http.monitor()), self.totals.clone()));
                        Box::new(http)
                    }
                    Err(_) => {
                        reader.close();
                        return Err(IoError::Aborted);
                    }
                }
            } else {
                let http = HttpSource::open(cfg, self.mode)?;
                monitor = Some((Monitor::Source(http.monitor()), self.totals.clone()));
                Box::new(http)
            }
        } else {
            if origin(self.input).is_some() {
                return Err(IoError::Aborted);
            }
            let path = if uri == self.input {
                uri
            } else {
                uri.split(['?', '#']).next().unwrap_or_default()
            };
            let f = File::open(path)?;
            let size = f.metadata()?.len();
            Box::new(Local(f, size))
        };
        Ok(Source {
            inner,
            monitor,
            range: None,
            prefix: vec![],
        })
    }
}

impl SegmentFetcher for Fetcher<'_> {
    type Source = Source;
    fn open(&mut self, r: &SegmentRequest<'_>) -> Result<Source, IoError> {
        let mut src = self.source(r.uri)?;
        src.range = r.byte_range;
        Ok(src)
    }
}

impl Source {
    // Replay sniffed bytes so progressive streams need no rewind.
    pub fn sniff(&mut self) -> super::Result<&'static str> {
        let mut b = [0; 4096];
        let mut n = 0;
        while n < b.len() {
            let count = self
                .read_at(n as u64, &mut b[n..])
                .map_err(|_| super::READ)?;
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
                    .map_err(|_| super::READ)?;
                if count == 0 {
                    break;
                }
                self.prefix.extend_from_slice(&b[..count]);
            }
        }
        detect(&self.prefix).ok_or((2, "unrecognised input, try --format"))
    }
    pub fn playlist(
        mut self,
        uri: &str,
        imports: Option<&std::collections::BTreeMap<String, String>>,
    ) -> super::Result<Playlist> {
        let limits = Limits::default();
        let mut data = Vec::new();
        let mut buf = [0; 16384];
        loop {
            let n = self
                .read_at(data.len() as u64, &mut buf)
                .map_err(|_| super::READ)?;
            if n == 0 {
                break;
            }
            if (data.len() + n) as u64 > limits.max_hls_playlist_bytes {
                return Err((2, "playlist too large"));
            }
            data.extend_from_slice(&buf[..n]);
        }
        huitzil_hls::parse_with_options(&data, uri, imports, &limits)
            .map(|p| p.playlist)
            .map_err(|_| (2, "invalid HLS playlist"))
    }
}

use huitzil_container::{detect_format as detect, id3_end};
#[test]
fn raw_audio_is_last() {
    let mut frame = [0; 128];
    frame[..2].copy_from_slice(&[11, 119]);
    assert_eq!(detect(&frame), None);
    assert_eq!(detect(&frame.repeat(2)), Some("rawaudio"));
    assert_eq!(detect(b"ID3"), Some("rawaudio"));
    let mut ts = frame.repeat(6);
    for i in [300, 488, 676] {
        ts[i] = 0x47;
    }
    assert_eq!(detect(&ts), Some("ts"));
}

#[test]
fn audio_signatures() {
    assert_eq!(detect(b"fLaC"), Some("flac"));
    assert_eq!(detect(b"ID3\x04\0\0\0\0\0\x01xfLaC"), Some("flac"));
    assert_eq!(detect(b"OggS"), Some("ogg"));
    for h in [b"RIFF....WAVE", b"RF64....WAVE", b"BW64....WAVE"] {
        assert_eq!(detect(h), Some("wav"))
    }
    assert_eq!(detect(b"RIFF....AVI "), Some("avi"));
    assert_eq!(detect(b"RIFF....AVIX"), Some("avi"));
}
