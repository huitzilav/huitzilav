// SPDX-License-Identifier: MPL-2.0
#![no_main]

//! Vorbis settings and packets.
//!
//! `sound` says what an input means.

use huitzil_container::{any::AnyDemuxer, detect_format};
use huitzil_core::{HeapAllocator, Limits};
use huitzil_fuzz::{
    Control, Host,
    sound::{self, Fixture},
};
use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

macro_rules! fixtures {
    ($($name:literal)*) => {
        [$(include_bytes!(concat!("../../crates/huitzil-audio/tests/fixtures/vorbis/", $name)).as_slice()),*]
    };
}
static FIXTURES: LazyLock<Vec<Fixture>> = LazyLock::new(|| {
    let files = fixtures![
        "floor0.ogg" "submaps.ogg" "large_book.ogg" "mono_8k.ogg" "bursts_48k.mkv" "builtin_44k.mkv" "ch6.ogg"
    ];
    files.into_iter().map(load).collect()
});

fn load(data: &'static [u8]) -> Fixture {
    let (control, _) = Control::split(&[0; 8]).expect("eight bytes");
    let source = Host::new(control).source(data.into());
    let format = detect_format(data).expect("a known format");
    let mut demuxer = AnyDemuxer::open(format, source, HeapAllocator, Limits::default())
        .unwrap_or_else(|_| panic!("a good file"));
    let track = demuxer.tracks()[0].clone();
    let mut packets = Vec::new();
    while let Ok(Some(p)) = demuxer.read_packet() {
        packets.push(p.data.to_vec());
    }
    Fixture { track, packets }
}

fuzz_target!(|data: &[u8]| {
    sound::run(&FIXTURES, 4096, data);
});
