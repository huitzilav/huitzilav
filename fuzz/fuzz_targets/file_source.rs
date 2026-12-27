// SPDX-License-Identifier: MPL-2.0
#![no_main]
use huitzil_core::{ByteSource, IoError};
use huitzil_packet_source::{FileConfig, FileFormat, api, file_source, types::*};
use libfuzzer_sys::fuzz_target;

struct Bytes(Vec<u8>);
impl ByteSource for Bytes {
    fn read_at(&mut self, at: u64, out: &mut [u8]) -> Result<usize, IoError> {
        let data = self.0.get(at as usize..).unwrap_or_default();
        let n = data.len().min(out.len());
        out[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as _)
    }
    fn seekable(&self) -> bool {
        true
    }
}
fuzz_target!(|data: &[u8]| {
    let format = if data.first() == Some(&0x1a) {
        FileFormat::Mkv
    } else {
        FileFormat::Mp4
    };
    let cfg = FileConfig {
        format,
        // Opening in the middle has a path of its own.
        start_us: 500_000 * i64::from(data.last().is_some_and(|b| b & 1 == 1)),
        subtitle_track: Some(2),
    };
    let p = file_source(Bytes(data.into()), |_| {}, cfg).unwrap();
    // SAFETY: one live reference, initialized outputs and one free per successful read.
    unsafe {
        let a = &*api();
        let mut info = Info::new();
        let status = (a.wait_open)(p, &mut info);
        assert_ne!(status, INTERNAL);
        if status == OK {
            for i in 0..128 {
                if i == 8 {
                    assert_ne!((a.seek)(p, 500_000, 0, &mut 0), INTERNAL);
                }
                let mut packet = Packet::new();
                let code = (a.read)(p, &mut packet);
                assert_ne!(code, INTERNAL);
                if code != OK {
                    break;
                }
                assert!(packet.track < info.track_count);
                assert_eq!(packet.data.addr() % 64, 0);
                (a.free_packet)(packet.token);
            }
        }
        (a.release)(p);
    }
});
