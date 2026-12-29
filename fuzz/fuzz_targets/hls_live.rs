// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits};
use huitzil_hls::{
    Error, HlsDemuxer, MediaPlaylist, Playlist, SegmentFetcher, SegmentRequest, parse,
};
use libfuzzer_sys::fuzz_target;
use std::{cell::Cell, fmt::Write, rc::Rc};

struct Source(&'static [u8], Rc<Cell<bool>>);
impl ByteSource for Source {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if self.1.replace(false) {
            return Err(IoError::Interrupted);
        }
        let rest = self.0.get(off as usize..).unwrap_or_default();
        let n = buf.len().min(rest.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}
struct Fetch {
    bytes: &'static [u8],
    next: Rc<Cell<Option<Vec<u8>>>>,
    interrupt: Rc<Cell<bool>>,
}
impl SegmentFetcher for Fetch {
    type Source = Source;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Source, IoError> {
        if self.interrupt.replace(false) {
            return Err(IoError::Interrupted);
        }
        let (off, len) = req.byte_range.ok_or(IoError::UnexpectedEof)?;
        Ok(Source(
            &self.bytes[off as usize..(off + len) as usize],
            self.interrupt.clone(),
        ))
    }
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        if self.interrupt.replace(false) {
            return Err(IoError::Interrupted);
        }
        Ok(self.next.take())
    }
}

fn snapshot(all: &MediaPlaylist, first: u64, flags: u8, token: usize) -> Vec<u8> {
    if flags & 32 != 0 {
        return b"#EXTM3U\n\xff".to_vec();
    }
    let mut text = format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-TARGETDURATION:1\n");
    if let Some(map) = &all.segments[0].map {
        let (off, len) = map.byte_range.unwrap();
        writeln!(
            text,
            "#EXT-X-MAP:URI=\"init?{token}\",BYTERANGE=\"{len}@{off}\""
        )
        .unwrap();
    }
    for i in 0..(2 + u64::from(flags >> 6)) {
        if i == 1 && flags & 8 != 0 {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let (off, len) = all.segments[((first + i) % 5) as usize].byte_range.unwrap();
        writeln!(
            text,
            "#EXTINF:1,\n#EXT-X-BYTERANGE:{len}@{off}\nmedia?{token}"
        )
        .unwrap();
    }
    if flags & 16 != 0 {
        text.push_str("#EXT-X-ENDLIST\n");
    }
    text.into_bytes()
}

fuzz_target!(|data: &[u8]| {
    let Some((&format, ops)) = data.split_first() else {
        return;
    };
    let (list, bytes): (&[u8], &[u8]) = if format & 1 == 0 {
        (
            include_bytes!("../../crates/huitzil-hls/tests/live/mpegts.m3u8"),
            include_bytes!("../../crates/huitzil-hls/tests/live/mpegts.ts"),
        )
    } else {
        (
            include_bytes!("../../crates/huitzil-hls/tests/live/fmp4.m3u8"),
            include_bytes!("../../crates/huitzil-hls/tests/live/fmp4.m4s"),
        )
    };
    let Playlist::Media(all) = parse(list, "list").unwrap() else {
        unreachable!()
    };
    let mut first = 10;
    let Playlist::Media(p) = parse(&snapshot(&all, first, 192, 0), "list").unwrap() else {
        unreachable!()
    };
    let next = Rc::new(Cell::new(None));
    let interrupt = Rc::new(Cell::new(false));
    let fetch = Fetch {
        bytes,
        next: next.clone(),
        interrupt: interrupt.clone(),
    };
    let mut d = HlsDemuxer::open(fetch, HeapAllocator, Limits::default(), p).unwrap();
    for (step, &op) in ops.iter().take(64).enumerate() {
        let w = d.window();
        match op & 7 {
            0..=2 => {
                first = match op & 7 {
                    0 => first + 1,
                    1 => first + 9,
                    _ => first.saturating_sub(2),
                };
                next.set(Some(snapshot(&all, first, op, step + 1)));
            }
            3 => {
                let _ = d.refresh();
            }
            4 => {
                let _ = d.seek(match (op >> 3) % 4 {
                    0 => w.oldest_us,
                    1 => w.live_us,
                    2 => w.newest_us,
                    _ => i64::MIN,
                });
            }
            5 => interrupt.set(true),
            6 => {
                for _ in 0..=op >> 2 {
                    match d.read_packet() {
                        Ok(Some(_)) => {}
                        Err(Error::BehindWindow) => {
                            let before = d.window();
                            let seek = d.seek(before.oldest_us);
                            if d.window() == before {
                                assert!(!matches!(seek, Err(Error::BehindWindow)));
                                if seek.is_ok() {
                                    assert!(!matches!(d.read_packet(), Err(Error::BehindWindow)));
                                }
                            }
                            break;
                        }
                        _ => break,
                    }
                }
            }
            _ => {
                d.take_diagnostics();
            }
        }
        let w = d.window();
        assert!(w.oldest_us <= w.live_us && w.live_us <= w.newest_us);
        assert!(d.retained_segment_count() <= 2 * d.segment_count());
    }
});
