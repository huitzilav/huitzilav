// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_container::flac::FlacDemuxer;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| huitzil_fuzz::container_target!(FlacDemuxer, data));
