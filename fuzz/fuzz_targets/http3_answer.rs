// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_transport_http::fuzz_api::Http3;
use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

static HTTP3: LazyLock<Http3> = LazyLock::new(|| {
    let c = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
    Http3::new(c.cert.der().to_vec(), c.key_pair.serialize_der())
});

fuzz_target!(|data: &[u8]| HTTP3.answer(data));
