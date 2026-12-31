// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet, TrackKind};
use huitzil_hls::{
    Error, HlsDemuxer, MediaPlaylist, OpenOptions, Playlist, Reloaded, SeekOutcome, SegmentFetcher,
    SegmentRequest, SoundPlaylist, parse,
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
#[derive(Clone)]
struct Fetch {
    bytes: &'static [u8],
    next: Rc<Cell<Option<Vec<u8>>>>,
    interrupt: Rc<Cell<bool>>,
}
/// A rolling list and the server it comes from.
struct Side {
    all: MediaPlaylist,
    first: u64,
    fetch: Fetch,
}
impl Side {
    fn new(list: &[u8], bytes: &'static [u8]) -> Self {
        Self {
            all: media(list),
            first: 10,
            fetch: Fetch {
                bytes,
                next: Default::default(),
                interrupt: Default::default(),
            },
        }
    }
    fn start(&self) -> MediaPlaylist {
        media(&snapshot(&self.all, self.first, 192, 0))
    }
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
    /// Some of the lists come parsed (HLS-D50).
    fn reload(&mut self) -> Result<Option<Reloaded>, IoError> {
        let bytes = self.reload_playlist()?;
        Ok(bytes.map(|bytes| match parse(&bytes, "list") {
            Ok(Playlist::Media(p)) if bytes.len() % 2 == 0 => Reloaded::List(Box::new(p)),
            _ => Reloaded::Bytes(bytes),
        }))
    }
}

fn media(list: &[u8]) -> MediaPlaylist {
    let Playlist::Media(p) = parse(list, "list").unwrap() else {
        unreachable!()
    };
    p
}

fn rendition(playlist: MediaPlaylist) -> SoundPlaylist {
    let master = b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"a\",URI=\"a\"";
    let Playlist::Multivariant(mut m) = parse(master, "master").unwrap() else {
        unreachable!()
    };
    SoundPlaylist {
        playlist,
        rendition: m.media.remove(0),
    }
}

type Reader = HlsDemuxer<Fetch, HeapAllocator>;
fn sound_time_us(d: &Reader, p: &Packet) -> Option<i64> {
    let track = d.tracks().iter().find(|t| t.id == p.track_id).unwrap();
    let tb = track.time_base;
    (track.kind == TrackKind::Audio)
        .then(|| p.pts.unwrap() * i64::from(tb.num) * 1_000_000 / i64::from(tb.den))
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
        let segment = &all.segments[((first + i) % 5) as usize];
        let (off, len) = segment.byte_range.unwrap();
        writeln!(
            text,
            "#EXTINF:{},\n#EXT-X-BYTERANGE:{len}@{off}\nmedia?{token}",
            segment.duration_secs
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
    macro_rules! side {
        ($name:literal, $media:literal) => {
            Side::new(
                include_bytes!(concat!("../../crates/huitzil-hls/tests/", $name, ".m3u8")),
                include_bytes!(concat!("../../crates/huitzil-hls/tests/", $name, $media)),
            )
        };
    }
    let mut sides = match format & 3 {
        0 => vec![side!("live/mpegts", ".ts")],
        1 => vec![side!("live/fmp4", ".m4s")],
        2 => vec![
            side!("sound/mpegts-video", ".ts"),
            side!("sound/mpegts-audio", ".ts"),
        ],
        _ => vec![
            side!("sound/fmp4-video", ".m4s"),
            side!("sound/fmp4-audio", ".m4s"),
        ],
    };
    let limits = Limits::default();
    let (fetch, p) = (sides[0].fetch.clone(), sides[0].start());
    let mut d = if let Some(sound) = sides.get(1) {
        let options = OpenOptions::default();
        let rendition = rendition(sound.start());
        let sound = sound.fetch.clone();
        HlsDemuxer::open_with_sound(fetch, HeapAllocator, limits, p, options, sound, rendition)
    } else {
        HlsDemuxer::open(fetch, HeapAllocator, limits, p)
    }
    .unwrap();
    // Which list the commands change, and where the last skip landed until sound came from there.
    let mut now = 0;
    let mut landing = None;
    for (step, &op) in ops.iter().take(64).enumerate() {
        let w = d.window();
        match op & 7 {
            0..=2 => {
                let side = &mut sides[now];
                side.first = match op & 7 {
                    0 => side.first + 1,
                    1 => side.first + 9,
                    _ => side.first.saturating_sub(2),
                };
                let list = snapshot(&side.all, side.first, op, step + 1);
                side.fetch.next.set(Some(list));
            }
            3 => {
                let _ = d.refresh();
            }
            4 => {
                let result = d.seek(match (op >> 3) % 4 {
                    0 => w.oldest_us,
                    1 => w.live_us,
                    2 => w.newest_us,
                    _ => i64::MIN,
                });
                landing = match result {
                    Ok(SeekOutcome::Done { landed_us }) => Some(landed_us),
                    _ => None,
                };
            }
            5 => sides[now].fetch.interrupt.set(true),
            6 => {
                for _ in 0..=op >> 2 {
                    match d.read_packet() {
                        Ok(Some(p)) => {
                            if sides.len() == 2
                                && let Some(t) = sound_time_us(&d, &p)
                                && let Some(landed) = landing.take()
                            {
                                assert!(t >= landed);
                            }
                        }
                        Err(Error::BehindWindow) => {
                            landing = None;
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
                now = (now + 1) % sides.len();
            }
        }
        let w = d.window();
        assert!(w.oldest_us <= w.live_us && w.live_us <= w.newest_us);
        assert!(d.retained_segment_count() <= 2 * d.segment_count());
    }
});
