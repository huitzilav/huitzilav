// SPDX-License-Identifier: MPL-2.0
//! `seek --capi`: HLS open and seek through the exported C functions (`docs/capi-hls.md`).
//! The host follows the callback rules: `open` and `upcoming` send a request on another thread and
//! return, the first read waits for the response.

use std::thread::JoinHandle;

use huitzil::{HlsFetch, HlsHost};

use super::*;

/// A response that may still be on its way.
enum Response {
    Pending(Option<JoinHandle<Result<SegmentSource, IoError>>>),
    Arrived(Box<SegmentSource>),
}

impl Response {
    fn source(&mut self) -> Result<&mut SegmentSource, IoError> {
        if let Self::Pending(worker) = self {
            let worker = worker.take().ok_or(IoError::UnexpectedEof)?;
            let source = worker.join().map_err(|_| IoError::UnexpectedEof)??;
            *self = Self::Arrived(Box::new(source));
        }
        match self {
            Self::Arrived(source) => Ok(source),
            Self::Pending(_) => Err(IoError::UnexpectedEof),
        }
    }
}

impl ByteSource for Response {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.source()?.read_at(offset, buf)
    }
    fn size(&self) -> Option<u64> {
        None
    }
    fn seekable(&self) -> bool {
        false
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        // Never detach a request, so its bytes count for the run that asked for them.
        if let Self::Pending(Some(_)) = self {
            let _ = self.source();
        }
    }
}

type ByteRange = Option<(u64, u64)>;

struct CHost {
    client: SegmentClient,
    prepared: Option<(String, ByteRange, Response)>,
}

impl CHost {
    fn send(&self, kind: u32, uri: &str, byte_range: ByteRange) -> Response {
        let client = self.client.clone();
        let uri = uri.to_owned();
        let request = move || {
            if kind == 1 {
                let inner = BenchSource::open_target(
                    client.addr,
                    uri_path(&uri),
                    &uri,
                    &client.settings,
                    client.counters.clone(),
                    None,
                    client.http_client.as_ref(),
                    None,
                    None,
                )
                .map_err(std::io::Error::other)?;
                return Ok(SegmentSource { inner, range: None });
            }
            let request = SegmentRequest {
                uri: &uri,
                byte_range,
                kind: huitzil_hls::RequestKind::Init,
            };
            client.open_fresh(&request, None)
        };
        Response::Pending(std::thread::Builder::new().spawn(request).ok())
    }
}

impl HlsFetch for CHost {
    type Stream = Response;

    fn open(
        &mut self,
        kind: u32,
        uri: &str,
        range: ByteRange,
    ) -> Result<Option<Response>, IoError> {
        if kind != 3 {
            return Ok(Some(self.send(kind, uri, range)));
        }
        Ok(Some(match self.prepared.take() {
            Some((u, r, response)) if u == uri && r == range => response,
            // The stale response is dropped after the new request was sent.
            _stale => self.send(kind, uri, range),
        }))
    }

    fn upcoming(&mut self, uri: &str, range: ByteRange) {
        if !matches!(&self.prepared, Some((u, r, _)) if u == uri && *r == range) {
            let response = self.send(3, uri, range);
            self.prepared = Some((uri.to_owned(), range, response));
        }
    }
}

fn status(code: i32) -> String {
    format!("C interface status {code}")
}

fn first_video(
    host: &mut HlsHost<CHost>,
    video: Option<u32>,
    keyframes: u64,
) -> Result<Option<i64>, String> {
    let mut seen = 0;
    while let Some(p) = host.read().map_err(status)? {
        if video.is_none_or(|t| p.track == t) && (keyframes == 0 || p.key) {
            seen += 1;
            if seen >= keyframes {
                return Ok(Some(p.pts));
            }
        }
    }
    Ok(None)
}

/// The same steps and main fields as [`super::seek`].
pub fn seek(s: &Settings, c: &Common) -> Result<Object, String> {
    if c.format != "hls" || s.client != ClientKind::Transport {
        return Err("--capi needs an HLS playlist and --client transport".into());
    }
    let mut rec = c.record("engine-capi", s);
    let srv = Server::serve(&s.file, s.net, true).map_err(|e| format!("server: {e}"))?;
    let t0 = Instant::now();
    let http_client = huitzil_transport_http::HttpClient::new(
        &huitzil_transport_http::HttpClientConfig::default(),
    )
    .map_err(|e| format!("http client: {e}"))?;
    let fetch = CHost {
        client: SegmentClient {
            addr: srv.addr(),
            settings: s.clone(),
            http_client: Some(http_client),
            interrupter: None,
            counters: SharedCounters::default(),
        },
        prepared: None,
    };
    let mut host = HlsHost::open(
        &srv.url(),
        fetch,
        super::start_hint(s),
        s.seek_tolerance_us.unwrap_or_default(),
    )
    .map_err(status)?;
    let open_time = t0.elapsed();
    let video = host.video_track();
    if !s.immediate {
        first_video(&mut host, video, s.warmup_keyframes)?;
    }
    std::thread::sleep(s.settle);
    let before = srv.counts();
    let t_seek = Instant::now();
    let target_us = host.start_us().saturating_add(super::seek_target_us(s));
    let landed_us = host.seek(target_us).map_err(status)?;
    let first_video_pts = first_video(&mut host, video, 0)?;
    let seek_time = t_seek.elapsed();
    drop(host);
    let total = srv.counts();
    rec.set("open_ms", ms(open_time))
        .set("seek_target_s", s.target_s)
        .set("immediate", s.immediate)
        .set("start_hint", s.start_hint)
        .set(
            "seek_tolerance_ms",
            s.seek_tolerance_us.unwrap_or_default() as f64 / 1000.,
        )
        .set("landed_us", landed_us)
        .set("seek_ms", ms(seek_time))
        .set(
            "seek_requests",
            total.requests.saturating_sub(before.requests),
        )
        .set("seek_bytes", total.bytes.saturating_sub(before.bytes))
        .set("total_connections", total.connections)
        .set("first_video_pts", first_video_pts)
        .set("open_seek_ms", ms(open_time + seek_time));
    Ok(rec)
}
