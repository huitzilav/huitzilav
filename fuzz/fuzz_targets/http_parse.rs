// SPDX-License-Identifier: MPL-2.0
#![no_main]

//! Input: two blocks of `name: value` lines separated by an empty line: the headers of the
//! first response and of a later range response. Every value also goes through each parser.

use std::time::Duration;

use huitzil_transport_http::fuzz_api;
use libfuzzer_sys::fuzz_target;

const RETRY_CAP_MS: u64 = 30_000;
/// 10000-01-01T00:00:00Z plus a leap second.
const MAX_HTTP_DATE: u64 = 253_402_300_800;

type Header<'a> = (&'a str, &'a [u8]);

fn parse_values(value: &[u8]) {
    let Ok(s) = std::str::from_utf8(value) else {
        return;
    };
    let _ = fuzz_api::parse_content_range(s);
    if let Some(t) = fuzz_api::parse_http_date(s) {
        assert!(t <= MAX_HTTP_DATE);
    }
    if let Some(d) = fuzz_api::parse_retry_after(s, RETRY_CAP_MS) {
        assert!(d <= Duration::from_millis(RETRY_CAP_MS));
    }
}

fuzz_target!(|data: &[u8]| {
    parse_values(data);
    let mut blocks: [Vec<Header<'_>>; 2] = [Vec::new(), Vec::new()];
    let mut block = 0;
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            block = 1;
            continue;
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let Ok(name) = std::str::from_utf8(&line[..colon]) else {
            continue;
        };
        parse_values(&line[colon + 1..]);
        blocks[block].push((name, &line[colon + 1..]));
    }
    let [first, later] = &blocks;
    let _ = fuzz_api::range_response_matches(first, 206, later);
    assert!(!fuzz_api::range_response_matches(first, 200, later));
    assert!(
        fuzz_api::range_response_matches(first, 206, first),
        "a response must match its own validators"
    );
});
