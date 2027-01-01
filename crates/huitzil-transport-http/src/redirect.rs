// SPDX-License-Identifier: MPL-2.0
//! HTTP-D50. Rebuild every GET so credentials follow the original origin only.
use ureq::http::{Response, Uri};

use crate::HttpConfig;
use crate::idle::{Choice, with_choice};

pub(crate) const MAX_REDIRECTS: usize = 10;

fn default_port(uri: &Uri) -> Option<u16> {
    match uri.scheme_str()? {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

pub(crate) fn trusted(original: &Uri, target: &Uri) -> bool {
    let (Some(from), Some(to)) = (default_port(original), default_port(target)) else {
        return false;
    };
    let Some(host) = original.host() else {
        return false;
    };
    if !target.host().is_some_and(|h| h.eq_ignore_ascii_case(host)) {
        return false;
    }
    let a = original.port_u16().unwrap_or(from);
    let b = target.port_u16().unwrap_or(to);
    (from == to && a == b) || (from == 80 && to == 443 && (a == b || (a == from && b == to)))
}

// RFC 3986 §5.2.4. Keep empty segments, escaped dots and the trailing slash.
fn normalize(path: &str) -> String {
    let mut pieces = Vec::new();
    for part in path.split('/').skip(1) {
        match part {
            "." => {}
            ".." => {
                pieces.pop();
            }
            _ => pieces.push(part),
        }
    }
    if path.ends_with("/.") || path.ends_with("/..") {
        pieces.push("");
    }
    format!("/{}", pieces.join("/"))
}

// Resolve against the preceding hop, never against a cached final URL.
pub(crate) fn resolve(base: &Uri, location: &str) -> Option<Uri> {
    let reference = location.split('#').next()?;
    if reference.is_empty() {
        return Some(base.clone());
    }
    let (path, query) = reference.split_at(reference.find('?').unwrap_or(reference.len()));
    let (origin, path) = if path.starts_with("//") || path.split('/').next()?.contains(':') {
        let absolute = if path.starts_with("//") {
            format!("{}:{reference}", base.scheme_str()?)
        } else {
            reference.to_owned()
        };
        let uri: Uri = absolute.parse().ok()?;
        default_port(&uri)?;
        let authority = uri.authority()?.as_str();
        let host = uri.host()?;
        if host.is_empty()
            || authority.contains('@')
            || (authority != host && uri.port_u16().is_none())
        {
            return None;
        }
        let path = normalize(uri.path());
        (uri, path)
    } else if path.is_empty() {
        (base.clone(), base.path().to_owned())
    } else if path.starts_with('/') {
        (base.clone(), normalize(path))
    } else {
        let (dir, _) = base.path().rsplit_once('/')?;
        (base.clone(), normalize(&format!("{dir}/{path}")))
    };
    Uri::builder()
        .scheme(origin.scheme()?.clone())
        .authority(origin.authority()?.clone())
        .path_and_query(format!("{path}{query}"))
        .build()
        .ok()
}

pub(crate) fn allow_hop(original: &Uri, previous: &Uri, target: &Uri, shared: bool) -> bool {
    trusted(original, target) && (!shared || trusted(previous, target))
}

/// Return whether this response may trigger an origin credential refresh.
pub(crate) fn get(
    agent: &ureq::Agent,
    cfg: &HttpConfig,
    range: Option<&str>,
    validator: Option<&str>,
    cancel: &crate::http::CancelInner,
    stopped: impl Fn() -> bool,
    background: bool,
) -> Result<(Response<ureq::Body>, bool, u64), ureq::Error> {
    #[cfg(any(debug_assertions, feature = "outage"))]
    let _guard = crate::outage::Request::begin(cancel)?;
    let original: Uri = cfg.url.parse().map_err(|_| ureq::Error::RedirectFailed)?;
    let mut target = original.clone();
    let (generation, auth) = if cancel.shared {
        cancel.request_login().snapshot()
    } else {
        (
            0,
            cfg.auth.as_ref().map(|a| a.headers()).unwrap_or_default(),
        )
    };
    // Once another origin has picked the target, headers stay off, even on the way back. The next
    // request begins at the first address again, and so does this.
    let part = cancel.part.as_ref();
    let origin = part.map_or(&original, |part| &part.uri);
    let mut allow = trusted(origin, &target) && part.is_none_or(|part| !part.restricted());
    let choice = match part.and_then(|part| part.spare.lock().unwrap().take()) {
        Some(spare) => Choice::Ahead(spare),
        None if background => Choice::Coldest,
        None => Choice::Best,
    };
    for redirects in 0..=MAX_REDIRECTS {
        let mut req = agent.get(target.clone());
        for (name, value) in cfg.headers.iter().chain(&auth) {
            if allow || name.eq_ignore_ascii_case("user-agent") {
                req = req.header(name.as_str(), value.as_str());
            }
        }
        if let Some(range) = range {
            req = req.header("Range", range);
            if let Some(value) = validator {
                req = req.header("If-Range", value);
            }
        }
        if stopped() {
            return Err(ureq::Error::RedirectFailed);
        }
        let _turn = cfg.turn.as_ref().and_then(|turn| turn.begin());
        let response = with_choice(choice.clone(), || req.call())?;
        #[cfg(any(debug_assertions, feature = "outage"))]
        if let Some(request) = crate::outage::Request::current() {
            request.check()?;
        }
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308)
            || redirects == MAX_REDIRECTS
        {
            return Ok((response, allow, generation));
        }
        let Some(next) = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| resolve(&target, v))
        else {
            // Return only the status to the usual final error mapping.
            return Ok((response, allow, generation));
        };
        allow &= allow_hop(origin, &target, &next, cancel.shared);
        target = next;
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_upgrade_then_downgrade_stops_headers() {
        let original = "http://a.test".parse().unwrap();
        let upgraded = "https://a.test".parse().unwrap();
        assert!(allow_hop(&original, &original, &upgraded, true));
        assert!(!allow_hop(&original, &upgraded, &original, true));
    }

    #[test]
    fn redirect_origin_includes_scheme_host_and_effective_port() {
        for (from, to, expected) in [
            ("http://a.test", "http://A.test:80", true),
            ("http://a.test", "https://a.test", true),
            ("http://a.test:80", "https://a.test:443", true),
            ("http://a.test:8000", "https://a.test:8000", true),
            ("http://a.test:8000", "https://a.test", false),
            ("https://a.test", "http://a.test:443", false),
            ("https://a.test", "https://b.test", false),
            ("https://a.test", "https://a.test:8000", false),
        ] {
            assert_eq!(
                trusted(&from.parse().unwrap(), &to.parse().unwrap()),
                expected
            );
        }
    }

    #[test]
    fn redirect_reference_resolution() {
        let base = "https://a.test/a/b/c?old".parse().unwrap();
        for (location, expected) in [
            ("//b.test/p", "https://b.test/p"),
            ("?new#fragment", "https://a.test/a/b/c?new"),
            ("#fragment", "https://a.test/a/b/c?old"),
            ("/a/../b/.", "https://a.test/b/"),
            ("../../../../d//%2e", "https://a.test/d//%2e"),
            ("../x?q=/../z", "https://a.test/a/x?q=/../z"),
        ] {
            assert_eq!(resolve(&base, location).unwrap().to_string(), expected);
        }
        assert!(resolve(&base, "file:///unknown").is_none());
        assert!(resolve(&base, "//user@a.test/path").is_none());
        assert!(resolve(&base, "//a.test:99999/path").is_none());
    }
}
