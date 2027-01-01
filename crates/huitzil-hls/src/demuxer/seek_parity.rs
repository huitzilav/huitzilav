// SPDX-License-Identifier: MPL-2.0
//! Differential tests against the packet-by-packet seek path.
use super::*;
use huitzil_core::HeapAllocator;
use std::fs;

/// The second says whether the next read fails.
struct Bytes(Vec<u8>, bool);
impl ByteSource for Bytes {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if std::mem::take(&mut self.1) {
            return Err(IoError::Interrupted);
        }
        let bytes = self.0.get(offset as usize..).unwrap_or_default();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Default)]
struct Fixture {
    join: bool,
    damage: bool,
    unmarked: bool,
    reordered: bool,
}
impl SegmentFetcher for Fixture {
    type Source = Bytes;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
        let mut data = fs::read(req.uri)?;
        if self.join && req.uri.ends_with("seg0.m4s") {
            data.extend(fs::read(req.uri.replace("seg0", "seg1"))?);
        }
        if self.damage && matches!(req.kind, RequestKind::Media { sequence: 1 }) {
            data.truncate(data.len() / 2);
        }
        if self.reordered && req.uri.ends_with("seg0.m4s") {
            add_composition_offsets(&mut data);
        }
        if self.unmarked && req.uri.ends_with(".m4s") {
            let tfhd = data.windows(4).position(|w| w == b"tfhd").unwrap();
            let trun = data.windows(4).position(|w| w == b"trun").unwrap();
            // Mark neither the default nor the first video sample as sync.
            data[tfhd + 21] |= 1;
            data[trun + 17] |= 1;
        }
        if let Some((start, len)) = req.byte_range {
            data = data[start as usize..(start + len) as usize].to_vec();
        }
        Ok(Bytes(data, false))
    }
}

fn playlist(name: &str) -> MediaPlaylist {
    let path = format!("tests/fixtures/{name}/index.m3u8");
    let Playlist::Media(p) =
        crate::parse(&fs::read(&path).unwrap(), &format!("{path}?dir=ts_vod")).unwrap()
    else {
        unreachable!()
    };
    p
}

fn compare(pl: MediaPlaylist, f: Fixture) {
    let open = || HlsDemuxer::open(f, HeapAllocator, Limits::default(), pl.clone());
    let mut old = open().unwrap();
    old.shared.borrow_mut().legacy_seek = true;
    let mut new = open().unwrap();
    for target in [
        1_500_000, 3_900_000, 2_000_000, 0, 5_999_999, 7_000_000, 900_000,
    ] {
        let expected = old.seek(target);
        let actual = new.seek(target);
        assert_eq!(
            format!("{expected:?}"),
            format!("{actual:?}"),
            "{} @ {target}",
            pl.uri
        );
        if expected.is_err() {
            continue;
        }
        for _ in 0..1000 {
            match (old.read_packet(), new.read_packet()) {
                (Ok(Some(a)), Ok(Some(b))) => {
                    assert!(a == b, "{} @ {target}, packet {}", pl.uri, a.pos)
                }
                (Ok(None), Ok(None)) => break,
                (Err(a), Err(b)) => {
                    assert_eq!(format!("{a:?}"), format!("{b:?}"));
                    break;
                }
                _ => panic!("different packet count or error {} @ {target}", pl.uri),
            }
        }
    }
}

#[test]
fn fixture_seeks() {
    for entry in fs::read_dir("tests/fixtures").unwrap() {
        let name = entry.unwrap().file_name();
        if name == "encrypted" {
            continue;
        } // Rejected before seek.
        compare(playlist(name.to_str().unwrap()), Fixture::default());
    }
}

#[test]
fn synthetic_seeks() {
    for name in ["fmp4_vod", "ts_vod"] {
        let mut p = playlist(name);
        compare(
            p.clone(),
            Fixture {
                damage: true,
                ..Fixture::default()
            },
        );
        p.end_list = false;
        p.playlist_type = Some(crate::playlist::PlaylistType::Event);
        compare(p, Fixture::default());
    }
    let mut p = playlist("fmp4_vod");
    compare(
        p.clone(),
        Fixture {
            unmarked: true,
            ..Fixture::default()
        },
    );
    compare(
        p.clone(),
        Fixture {
            reordered: true,
            ..Fixture::default()
        },
    );
    p.segments[1].discontinuity = true;
    let map = Arc::make_mut(p.segments[1].map.as_mut().unwrap());
    map.byte_range = Some((0, fs::metadata(&map.uri).unwrap().len()));
    compare(p, Fixture::default());
    let mut p = playlist("fmp4_vod");
    p.segments.remove(1);
    p.segments[0].duration_secs = 4.;
    compare(
        p,
        Fixture {
            join: true,
            ..Fixture::default()
        },
    );
}

// Turn the fixture's size-only video trun into a signed CTO trun. The
// second picture presents before the sync picture, then pairs swap PTS.
fn add_composition_offsets(data: &mut Vec<u8>) {
    let find = |tag: &[u8]| data.windows(4).position(|w| w == tag).unwrap();
    let video = find(b"trun");
    let audio = data.windows(4).rposition(|w| w == b"trun").unwrap();
    let count = u32::from_be_bytes(data[video + 8..video + 12].try_into().unwrap());
    for pos in [
        find(b"moof") - 4,
        find(b"traf") - 4,
        video - 4,
        video + 12,
        audio + 12,
    ] {
        let value = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
        data[pos..pos + 4].copy_from_slice(&(value + 4 * count).to_be_bytes());
    }
    data[video + 4] = 1;
    data[video + 6] |= 8;
    for i in (0..count as usize).rev() {
        let pos = video + 24 + 4 * i;
        let offset: i32 = match i {
            0 => 0,
            1 => -2048,
            _ if i % 2 == 0 => 1024,
            _ => -1024,
        };
        data.splice(pos..pos, offset.to_be_bytes());
    }
}

#[test]
fn first_seek_stops_at_fragment_sync_packet() {
    let mut d = HlsDemuxer::open(
        Fixture::default(),
        HeapAllocator,
        Limits::default(),
        playlist("fmp4_vod"),
    )
    .unwrap();
    d.seek(1_500_000).unwrap();
    assert_eq!(d.buffered_packets.len(), 1);
}

#[derive(Default)]
struct RecordingFetcher {
    requests: Vec<(bool, RequestKind)>,
    /// None for a landing, and the film before each segment after the one being read.
    film: Vec<Option<f64>>,
    /// So many segments fail at their first read.
    failures: u32,
}
impl SegmentFetcher for RecordingFetcher {
    type Source = Bytes;
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Bytes, IoError> {
        self.requests.push((false, req.kind));
        let mut source = Fixture::default().open(req)?;
        if self.failures > 0 {
            self.failures -= 1;
            source.1 = true;
        }
        Ok(source)
    }
    fn upcoming(&mut self, req: &SegmentRequest<'_>) {
        self.requests.push((true, req.kind));
    }
    fn upcoming_after(&mut self, req: &SegmentRequest<'_>, film: std::time::Duration) {
        self.film.push(Some(film.as_secs_f64()));
        self.upcoming(req);
    }
    fn landed(&mut self) {
        self.film.push(None);
    }
}

/// HLS-D51.
#[test]
fn film_before_the_next_segment() {
    for name in ["ts_vod", "fmp4_vod"] {
        let p = playlist(name);
        let second = p.segments[1].duration_secs;
        let first = p.segments[0].duration_secs;
        let d = HlsDemuxer::open(
            RecordingFetcher::default(),
            HeapAllocator,
            Limits::default(),
            p,
        );
        let mut d = d.unwrap();
        // A segment that is asked for again isn't more film.
        d.shared.borrow_mut().fetcher.failures = 2;
        while !matches!(d.read_packet(), Ok(None)) {}
        let mut film = std::mem::take(&mut d.shared.borrow_mut().fetcher.film);
        film.dedup();
        let [None, Some(a), Some(b)] = film[..] else {
            panic!("{film:?}")
        };
        assert!(
            (0.0..=first).contains(&a) && (b - a - second).abs() < 1e-6,
            "{film:?}"
        );
        d.seek(d.start_us()).unwrap();
        let film = &d.shared.borrow().fetcher.film;
        assert!(
            matches!(film[..], [None, Some(again)] if again <= first),
            "{film:?}"
        );
    }
}

#[test]
fn reuse_only_the_last_complete_map() {
    let mut p = playlist("fmp4_vod");
    let map = Arc::make_mut(p.segments[1].map.as_mut().unwrap());
    map.byte_range = Some((0, fs::metadata(&map.uri).unwrap().len()));
    let mut d = HlsDemuxer::open(
        RecordingFetcher::default(),
        HeapAllocator,
        Limits::default(),
        p,
    )
    .unwrap();
    for (target, expected) in [(500_000, 1), (2_500_000, 2), (2_600_000, 2), (0, 3)] {
        d.seek(target).unwrap();
        let state = d.shared.borrow();
        assert_eq!(
            state
                .fetcher
                .requests
                .iter()
                .filter(|&&(_, k)| k == RequestKind::Init)
                .count(),
            expected
        );
    }
}

#[test]
fn init_announces_current_media_before_opening_it() {
    use RequestKind::{Init, Media};
    let mut d = HlsDemuxer::open(
        RecordingFetcher::default(),
        HeapAllocator,
        Limits::default(),
        playlist("fmp4_vod"),
    )
    .unwrap();
    while d.read_packet().unwrap().is_some() {}
    assert_eq!(
        d.shared.borrow().fetcher.requests,
        [
            (false, Init),
            (true, Media { sequence: 0 }),
            (false, Media { sequence: 0 }),
            (true, Media { sequence: 1 }),
            (false, Media { sequence: 1 }),
            (true, Media { sequence: 2 }),
            (false, Media { sequence: 2 }),
        ]
    );
}

#[test]
fn seek_announces_only_after_landing() {
    use RequestKind::Media;
    for name in ["ts_vod", "fmp4_vod"] {
        let mut p = playlist(name);
        p.segments[0].duration_secs = 1.;
        let mut d = HlsDemuxer::open(
            RecordingFetcher::default(),
            HeapAllocator,
            Limits::default(),
            p,
        )
        .unwrap();
        d.shared.borrow_mut().fetcher.requests.clear();
        d.seek(d.base_offset_us + 1_500_000).unwrap();
        let requests = d.shared.borrow().fetcher.requests.clone();
        assert_eq!(requests[0], (false, Media { sequence: 1 }));
        assert!(requests.contains(&(false, Media { sequence: 0 })));
        let (hint, opens) = requests.split_last().unwrap();
        assert!(opens.iter().all(|(hint, _)| !hint));
        let (_, Media { sequence }) = opens.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(
            *hint,
            (
                true,
                Media {
                    sequence: sequence + 1
                }
            )
        );
    }
}

#[test]
fn tolerance_records_only_observed_intervals() {
    for name in ["ts_vod", "fmp4_vod"] {
        let options = OpenOptions {
            seek_tolerance_us: u64::MAX,
            ..Default::default()
        };
        let mut d = HlsDemuxer::open_with(
            Fixture::default(),
            HeapAllocator,
            Limits::default(),
            playlist(name),
            options,
        )
        .unwrap();
        for offset in [3_500_000, 5_500_000, 1_500_000] {
            d.seek(d.start_us() + offset).unwrap();
            assert!(d.min_primary_kf_interval_us.is_none());
            assert!(!d.diagnostics.iter().any(|diag| diag.rule == "HLS-D13"));
        }
        while d.read_packet().unwrap().is_some() {}
        assert_eq!(d.min_primary_kf_interval_us, Some(2_000_000));
    }
}
