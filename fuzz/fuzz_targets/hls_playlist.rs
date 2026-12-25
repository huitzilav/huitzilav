// SPDX-License-Identifier: MPL-2.0
#![no_main]

use std::collections::BTreeMap;

use huitzil_core::Limits;
use huitzil_hls::{Playlist, parse, parse_with_options};
use libfuzzer_sys::fuzz_target;

const URI: &str = "https://example.com/a/b/index.m3u8?dir=x&token=1";

fuzz_target!(|data: &[u8]| {
    let _ = parse(data, URI);
    let imports = BTreeMap::from([("dir".to_string(), "imported".to_string())]);
    if let Ok(out) = parse_with_options(data, URI, Some(&imports), &Limits::default())
        && let Playlist::Multivariant(m) = out.playlist
    {
        // Variables of a multivariant playlist are imported by its media playlists.
        let _ = parse_with_options(data, "index.m3u8", Some(&m.defines), &Limits::default());
    }
});
