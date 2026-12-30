// SPDX-License-Identifier: MPL-2.0
//! RFC 3986 §5.2 URI reference resolution (`HLS-D04`) and query parameter extraction (`HLS-D03`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedUri<'a> {
    scheme: Option<&'a str>,
    authority: Option<&'a str>,
    path: &'a str,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

fn is_scheme_char(b: u8, first: bool) -> bool {
    if first {
        b.is_ascii_alphabetic()
    } else {
        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
    }
}

fn parse_uri(s: &str) -> ParsedUri<'_> {
    // Strip fragment first.
    let (rest, fragment) = match s.find('#') {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };

    // Strip query.
    let (rest, query) = match rest.find('?') {
        Some(idx) => (&rest[..idx], Some(&rest[idx + 1..])),
        None => (rest, None),
    };

    // Parse optional scheme (must precede any `/`).
    let (scheme, rest) = if let Some(colon) = rest.find(':') {
        let candidate = &rest[..colon];
        let valid = !candidate.is_empty()
            && candidate
                .bytes()
                .enumerate()
                .all(|(i, b)| is_scheme_char(b, i == 0));
        if valid {
            (Some(candidate), &rest[colon + 1..])
        } else {
            (None, rest)
        }
    } else {
        (None, rest)
    };

    // Parse optional authority (`//...`).
    let (authority, path) = if let Some(after_slashes) = rest.strip_prefix("//") {
        match after_slashes.find('/') {
            Some(slash) => (Some(&after_slashes[..slash]), &after_slashes[slash..]),
            None => (Some(after_slashes), ""),
        }
    } else {
        (None, rest)
    };

    ParsedUri {
        scheme,
        authority,
        path,
        query,
        fragment,
    }
}

/// RFC 3986 §5.2.3 Merge Paths.
fn merge_paths(base_has_authority: bool, base_path: &str, ref_path: &str) -> String {
    if base_has_authority && base_path.is_empty() {
        format!("/{ref_path}")
    } else if let Some(last_slash) = base_path.rfind('/') {
        format!("{}{ref_path}", &base_path[..=last_slash])
    } else {
        ref_path.to_string()
    }
}

/// RFC 3986 §5.2.4 Remove Dot Segments, in one pass over `input`.
fn remove_dot_segments(input: &str) -> String {
    let mut rest = input;
    let mut output = String::with_capacity(input.len());

    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("../").or_else(|| rest.strip_prefix("./")) {
            rest = after;
        } else if rest.starts_with("/./") {
            // Replace with "/": keep the second slash.
            rest = &rest[2..];
        } else if rest == "/." {
            rest = "/";
        } else if rest.starts_with("/../") {
            pop_last_segment(&mut output);
            rest = &rest[3..];
        } else if rest == "/.." {
            pop_last_segment(&mut output);
            rest = "/";
        } else if rest == "." || rest == ".." {
            rest = "";
        } else {
            // Move the first segment, with its leading slash if any, to the output.
            let from = usize::from(rest.starts_with('/'));
            let split_at = rest[from..].find('/').map_or(rest.len(), |idx| from + idx);
            output.push_str(&rest[..split_at]);
            rest = &rest[split_at..];
        }
    }

    output
}

fn pop_last_segment(output: &mut String) {
    if let Some(pos) = output.rfind('/') {
        output.truncate(pos);
    } else {
        output.clear();
    }
}

fn has_dot_segment(path: &str) -> bool {
    path == "."
        || path == ".."
        || path.starts_with("./")
        || path.starts_with("../")
        || path.ends_with("/.")
        || path.ends_with("/..")
        || path.contains("/./")
        || path.contains("/../")
}

/// Pre-parsed base URI for resolving many references against the same playlist URI.
pub(crate) struct BaseUri<'a> {
    parsed: ParsedUri<'a>,
    /// Pre-built `scheme://authority/dir/` prefix when `base` has no dot segments,
    /// enabling single-allocation resolution for simple relative references.
    fast_prefix: Option<String>,
}

impl<'a> BaseUri<'a> {
    pub fn new(base: &'a str) -> Self {
        let parsed = parse_uri(base);
        let dir_path = if parsed.authority.is_some() && parsed.path.is_empty() {
            "/"
        } else if let Some(last_slash) = parsed.path.rfind('/') {
            &parsed.path[..=last_slash]
        } else {
            ""
        };
        let fast_prefix = if !has_dot_segment(dir_path) {
            let cap = parsed.scheme.map_or(0, |s| s.len() + 1)
                + parsed.authority.map_or(0, |a| a.len() + 2)
                + dir_path.len();
            let mut prefix = String::with_capacity(cap);
            if let Some(s) = parsed.scheme {
                prefix.push_str(s);
                prefix.push(':');
            }
            if let Some(a) = parsed.authority {
                prefix.push_str("//");
                prefix.push_str(a);
            }
            prefix.push_str(dir_path);
            Some(prefix)
        } else {
            None
        };
        Self {
            parsed,
            fast_prefix,
        }
    }

    pub fn resolve(&self, reference: &str) -> String {
        if let Some(prefix) = &self.fast_prefix
            && !reference.is_empty()
            && !reference.starts_with('/')
            && !reference.starts_with('.')
            && !reference
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, b':' | b'?' | b'#'))
            && !has_dot_segment(reference)
        {
            let mut out = String::with_capacity(prefix.len() + reference.len());
            out.push_str(prefix);
            out.push_str(reference);
            return out;
        }
        resolve_parsed(self.parsed, reference)
    }
}

fn resolve_parsed(b: ParsedUri<'_>, reference: &str) -> String {
    let r = parse_uri(reference);

    let (t_scheme, t_authority, t_path, t_query) = if r.scheme.is_some() {
        (r.scheme, r.authority, remove_dot_segments(r.path), r.query)
    } else if r.authority.is_some() {
        (b.scheme, r.authority, remove_dot_segments(r.path), r.query)
    } else if r.path.is_empty() {
        let query = if r.query.is_some() { r.query } else { b.query };
        (b.scheme, b.authority, b.path.to_string(), query)
    } else if r.path.starts_with('/') {
        (b.scheme, b.authority, remove_dot_segments(r.path), r.query)
    } else {
        let merged = merge_paths(b.authority.is_some(), b.path, r.path);
        (b.scheme, b.authority, remove_dot_segments(&merged), r.query)
    };

    let t_fragment = r.fragment;

    let cap = t_scheme.map_or(0, |s| s.len() + 1)
        + t_authority.map_or(0, |a| a.len() + 2)
        + t_path.len()
        + t_query.map_or(0, |q| q.len() + 1)
        + t_fragment.map_or(0, |f| f.len() + 1);
    let mut result = String::with_capacity(cap);
    if let Some(s) = t_scheme {
        result.push_str(s);
        result.push(':');
    }
    if let Some(a) = t_authority {
        result.push_str("//");
        result.push_str(a);
    }
    result.push_str(&t_path);
    if let Some(q) = t_query {
        result.push('?');
        result.push_str(q);
    }
    if let Some(f) = t_fragment {
        result.push('#');
        result.push_str(f);
    }
    result
}

/// Resolve `reference` against `base` according to RFC 3986 §5.2 (`HLS-D04`).
pub fn resolve_uri(base: &str, reference: &str) -> String {
    resolve_parsed(parse_uri(base), reference)
}

/// Extract a query parameter's value from `uri` for `EXT-X-DEFINE:QUERYPARAM` (`HLS-D03`).
pub fn query_param<'a>(uri: &'a str, name: &str) -> Option<&'a str> {
    let parsed = parse_uri(uri);
    let query = parsed.query?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return Some(v);
            }
        } else if pair == name {
            return Some("");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_rfc3986_cases() {
        let base = "https://example.com/a/b/c/index.m3u8?token=abc";
        let pre = BaseUri::new(base);
        for reference in [
            "seg0.ts",
            "segments/seg_0001.m4s",
            "./seg0.ts",
            "../d/seg0.ts",
            "../../e/seg0.ts",
            "sub/./seg0.ts",
            "sub/../seg0.ts",
            "sub/.",
            "sub/..",
            "/abs/seg0.ts",
            "//cdn.example.net/v/seg0.ts",
            "http://other.host/seg0.ts?x=1",
            "?new=1",
            "seg0.ts?token=xyz",
            "seg0.ts#frag",
            "a:b/seg0.ts",
            "",
        ] {
            assert_eq!(
                pre.resolve(reference),
                resolve_uri(base, reference),
                "ref={reference}"
            );
        }
        assert_eq!(
            resolve_uri(base, "seg0.ts"),
            "https://example.com/a/b/c/seg0.ts"
        );
        assert_eq!(
            resolve_uri(base, "./seg0.ts"),
            "https://example.com/a/b/c/seg0.ts"
        );
        assert_eq!(
            resolve_uri(base, "../d/seg0.ts"),
            "https://example.com/a/b/d/seg0.ts"
        );
        assert_eq!(
            resolve_uri(base, "../../e/seg0.ts"),
            "https://example.com/a/e/seg0.ts"
        );
        assert_eq!(
            resolve_uri(base, "/abs/seg0.ts"),
            "https://example.com/abs/seg0.ts"
        );
        assert_eq!(
            resolve_uri(base, "//cdn.example.net/v/seg0.ts"),
            "https://cdn.example.net/v/seg0.ts"
        );
        assert_eq!(
            resolve_uri(base, "http://other.host/seg0.ts?x=1"),
            "http://other.host/seg0.ts?x=1"
        );
        assert_eq!(
            resolve_uri(base, "?new=1"),
            "https://example.com/a/b/c/index.m3u8?new=1"
        );
        assert_eq!(
            resolve_uri("/local/dir/index.m3u8", "seg0.ts"),
            "/local/dir/seg0.ts"
        );
        assert_eq!(
            resolve_uri("fixtures/ts/index.m3u8", "../init.mp4"),
            "fixtures/init.mp4"
        );
    }

    #[test]
    fn remove_dot_segments_rfc3986_5_2_4() {
        for (input, want) in [
            ("/a/b/c/./../../g", "/a/g"),
            ("mid/content=5/../6", "mid/6"),
            ("/a/b/.", "/a/b/"),
            ("/a/b/..", "/a/"),
            ("/../../g", "/g"),
            ("./../.g", ".g"),
            ("..", ""),
            ("/a//../b/", "/a/b/"),
        ] {
            assert_eq!(remove_dot_segments(input), want, "{input}");
        }
    }

    #[test]
    fn query_param_extraction() {
        let uri = "https://example.com/stream.m3u8?api_key=secret123&session=xyz#frag";
        assert_eq!(query_param(uri, "api_key"), Some("secret123"));
        assert_eq!(query_param(uri, "session"), Some("xyz"));
        assert_eq!(query_param(uri, "missing"), None);
    }
}
