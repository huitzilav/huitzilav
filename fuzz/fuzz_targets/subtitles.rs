// SPDX-License-Identifier: MPL-2.0
#![no_main]
use huitzil_container::{SeekOutcome, any::AnyDemuxer};
use huitzil_core::{HeapAllocator, Limits};
use huitzil_fuzz::{Control, Host};
use libfuzzer_sys::fuzz_target;
use std::rc::Rc;

fuzz_target!(|input: &[u8]| {
    let Some((control, bytes)) = Control::split(input) else {
        return;
    };
    huitzil_container::ass::header_font_names(bytes);
    huitzil_container::ass::event_font_names(bytes);
    let data: Rc<[u8]> = bytes.into();
    for format in ["srt", "webvtt", "ass"] {
        let host = Host::new(control);
        let Ok(mut d) = AnyDemuxer::open(
            format,
            host.source(data.clone()),
            HeapAllocator,
            Limits::default(),
        ) else {
            continue;
        };
        host.set_opened();
        for i in 0..d.attachments().len() {
            assert_eq!(
                d.read_attachment(i).unwrap().as_slice().len() as u64,
                d.attachments()[i].length
            );
        }
        let mut packets = Vec::new();
        while let Some(p) = d.read_packet().unwrap() {
            assert!(p.duration >= 0);
            packets.push(p);
        }
        assert!(packets.windows(2).all(|w| w[0].pts <= w[1].pts));
        for target in control.seek_targets().chain([1_000_000]) {
            assert_eq!(
                d.seek(target).unwrap(),
                SeekOutcome::Done { landed_us: target }
            );
            for p in packets
                .iter()
                .filter(|p| i128::from(p.pts.unwrap() + p.duration) * 1000 > i128::from(target))
            {
                assert_eq!(d.read_packet().unwrap().as_ref(), Some(p));
            }
            assert!(d.read_packet().unwrap().is_none());
        }
    }
});
