// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_transport_http::fuzz_api;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| fuzz_api::http_alt_svc(data));
