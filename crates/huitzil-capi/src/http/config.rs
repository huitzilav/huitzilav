// SPDX-License-Identifier: MPL-2.0
use super::*;
use ::http::{HeaderName, HeaderValue, Uri};
use huitzil_transport_http::{
    CertificateCheck, HttpClientConfig, HttpConfig, PlaysFrom, RetryPolicy, TlsRoots,
};
use std::ffi::CString;

pub(super) fn text<'a>(p: *const c_char) -> Result<&'a str, Status> {
    check(p)?;
    // SAFETY: The host keeps the NUL-terminated string readable during this call.
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .map_err(|_| Status::Arg)
}

fn array<'a, T>(p: *const T, count: u64) -> Result<&'a [T], Status> {
    if count == 0 {
        return Ok(&[]);
    }
    check(p)?;
    let size = count
        .checked_mul(size_of::<T>() as u64)
        .ok_or(Status::Arg)?;
    if !fits_slice(p.addr(), size) {
        return Err(Status::Arg);
    }
    // SAFETY: The host supplies count initialized entries. The whole range fits.
    Ok(unsafe { std::slice::from_raw_parts(p, count as usize) })
}

pub(super) fn headers(p: *const Header, count: u64) -> Result<Vec<(String, String)>, Status> {
    array(p, count)?
        .iter()
        .map(|h| {
            let name = text(h.name)?;
            let value = text(h.value)?;
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| Status::Arg)?;
            HeaderValue::from_bytes(value.as_bytes()).map_err(|_| Status::Arg)?;
            Ok((name.to_owned(), value.to_owned()))
        })
        .collect()
}

struct Certificate {
    enabled: Gate,
    opaque: usize,
    check: extern "C" fn(Ptr, *const c_char, *const Bytes, u64) -> i32,
}
impl CertificateCheck for Certificate {
    fn accept(&self, host: &str, chain: &[&[u8]]) -> bool {
        let Ok(host) = CString::new(host) else {
            return false;
        };
        let chain: Vec<_> = chain
            .iter()
            .map(|der| Bytes {
                data: der.as_ptr(),
                size: der.len() as _,
            })
            .collect();
        let enabled = self.enabled.read().unwrap();
        *enabled
            && (self.check)(
                self.opaque as Ptr,
                host.as_ptr(),
                chain.as_ptr(),
                chain.len() as _,
            ) != 0
    }
}

impl Client {
    pub(super) fn new(c: ClientConfig) -> Result<Self, Status> {
        if c.flags & !(HUITZIL_NO_HTTP2 | HUITZIL_NO_HTTP3) != 0 {
            return Err(Status::Arg);
        }
        let mut cfg = HttpClientConfig::default();
        if !c.roots.is_null() || c.root_count != 0 {
            let roots = array(c.roots, c.root_count)?
                .iter()
                .map(|b| Ok(bytes(b.data, b.size)?.to_vec()))
                .collect::<Result<_, Status>>()?;
            cfg.tls_roots = TlsRoots::Custom(roots);
        }
        let enabled = Arc::new(RwLock::new(true));
        if let Some(check) = c.accept_certificate {
            cfg.certificate_check = Some(Arc::new(Certificate {
                enabled: enabled.clone(),
                opaque: c.opaque as usize,
                check,
            }));
        }
        if c.connect_timeout_ms != 0 {
            cfg.connect_timeout_ms = c.connect_timeout_ms
        }
        if c.stall_timeout_ms != 0 {
            cfg.stall_timeout_ms = c.stall_timeout_ms
        }
        Ok(Self {
            client: HttpClient::new(&cfg).map_err(|_| Status::Arg)?,
            flags: c.flags,
            enabled,
        })
    }

    pub(super) fn reader(&self, r: HttpRequest) -> Result<SharedReader, Status> {
        if r.flags & !HUITZIL_HTTP_RESUMES != 0 {
            return Err(Status::Arg);
        }
        let url = text(r.url)?;
        let uri = url.parse::<Uri>().map_err(|_| Status::Arg)?;
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.host().is_none_or(str::is_empty)
        {
            return Err(Status::Arg);
        }
        let mut cfg = HttpConfig::new(url);
        cfg.headers = headers(r.headers, r.header_count)?;
        if !r.proxy.is_null() {
            cfg.proxy = Some(text(r.proxy)?.to_owned())
        }
        cfg.own_connections = true;
        cfg.http2 = self.flags & HUITZIL_NO_HTTP2 == 0;
        cfg.http3 = cfg!(feature = "http3") && cfg.http2 && self.flags & HUITZIL_NO_HTTP3 == 0;
        // CAPI-D37. MiddleIndexAtEnd made an MKV slower with a real server.
        if (r.flags, r.format) == (HUITZIL_HTTP_RESUMES, HUITZIL_FORMAT_MP4) {
            cfg.plays_from = PlaysFrom::Middle;
        }
        cfg.stream_buffer = buffer(r.buffer_bytes);
        if r.history_bytes != 0 {
            cfg.history_bytes = r.history_bytes.min(cfg.history_bytes.into()) as u32;
        }
        cfg.open_retry = Some(RetryPolicy {
            total_window_ms: default_ms(r.open_retry_ms, 15_000),
            ..Default::default()
        });
        cfg.retry.total_window_ms = default_ms(r.retry_ms, 120_000);
        Ok(SharedReader::new(&self.client, cfg))
    }
}

pub(super) fn buffer(bytes: u64) -> u32 {
    if bytes == 0 {
        16 << 20
    } else {
        bytes.min(256 << 20) as u32
    }
}
pub(super) fn default_ms(ms: u32, default: u64) -> u64 {
    if ms == 0 { default } else { ms.into() }
}
