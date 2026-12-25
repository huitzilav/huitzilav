// SPDX-License-Identifier: MPL-2.0
//! MP4-D41 and HLS-D17. A replacement stream always starts at byte zero.
#![forbid(unsafe_code)]
use huitzil_core::{ByteSource, Diagnostic, HeapAllocator, IoError, Limits, Packet};
use huitzil_hls::{
    Error, HlsDemuxer, Playlist, RequestKind, SegmentFetcher, SegmentRequest, parse,
};
use std::{collections::BTreeSet, rc::Rc};

struct Fetch {
    segments: [Rc<[u8]>; 3],
    cut: Option<usize>,
    chunk: usize,
}
struct Source {
    data: Rc<[u8]>,
    pos: usize,
    cut: Option<usize>,
    chunk: usize,
}
impl SegmentFetcher for Fetch {
    type Source = Source;
    fn open(&mut self, r: &SegmentRequest<'_>) -> Result<Source, IoError> {
        let (data, cut) = match r.kind {
            RequestKind::Init => (
                Rc::from(include_bytes!("fixtures/fmp4_vod/init.mp4").as_slice()),
                None,
            ),
            RequestKind::Media { sequence } => (
                self.segments[sequence as usize].clone(),
                if sequence == 2 { self.cut.take() } else { None },
            ),
        };
        Ok(Source {
            data,
            pos: 0,
            cut,
            chunk: self.chunk,
        })
    }
}
impl ByteSource for Source {
    fn read_at(&mut self, off: u64, dst: &mut [u8]) -> Result<usize, IoError> {
        assert_eq!(off, self.pos as u64);
        let end = self.cut.unwrap_or(self.data.len());
        if self.cut == Some(self.pos) {
            return Err(match self.pos % 3 {
                0 => IoError::Interrupted,
                1 => IoError::Aborted,
                _ => IoError::Other("read failed".into()),
            });
        }
        let n = dst.len().min(self.chunk).min(end - self.pos);
        dst[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
    fn seekable(&self) -> bool {
        false
    }
    fn size(&self) -> Option<u64> {
        None
    }
}

fn play(
    segments: &[Rc<[u8]>; 3],
    list: &huitzil_hls::MediaPlaylist,
    chunk: usize,
    cut: Option<usize>,
    cap: u64,
) -> (Vec<Packet>, Vec<Diagnostic>) {
    let fetch = Fetch {
        segments: segments.clone(),
        cut,
        chunk,
    };
    let mut d = HlsDemuxer::open(
        fetch,
        HeapAllocator,
        Limits {
            max_reorder_buffer: cap,
            ..Limits::default()
        },
        list.clone(),
    )
    .unwrap();
    let mut packets = vec![];
    let mut errors = 0;
    loop {
        match d.read_packet() {
            Ok(Some(p)) => packets.push(p),
            Ok(None) => break,
            Err(Error::Io(_)) if errors == 0 => errors += 1,
            Err(e) => panic!("cut {cut:?}: {e}"),
        }
    }
    assert_eq!(errors, usize::from(cut.is_some()), "cut {cut:?}");
    (packets, d.take_diagnostics())
}
fn boundaries(bytes: &[u8], base: usize, cuts: &mut BTreeSet<usize>) {
    let mut pos = 0;
    while pos < bytes.len() {
        let mut size = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        if size == 1 {
            size = u64::from_be_bytes(bytes[pos + 8..pos + 16].try_into().unwrap()) as usize;
            cuts.extend(base + pos + 10..base + pos + 32);
        }
        assert!(size >= 8);
        for delta in [0, 1, 7, 8, 9] {
            cuts.insert(base + pos + delta);
        }
        if matches!(&bytes[pos + 4..pos + 8], b"moof" | b"traf") {
            boundaries(&bytes[pos + 8..pos + size], base + pos + 8, cuts)
        }
        pos += size;
    }
}
fn sweep(kind: &str, last: Option<Vec<u8>>, cap: u64) {
    let root = format!("tests/fixtures/{kind}_vod");
    let Playlist::Media(list) = parse(
        &std::fs::read(format!("{root}/index.m3u8")).unwrap(),
        "index.m3u8",
    )
    .unwrap() else {
        unreachable!()
    };
    let ext = if kind == "ts" { "ts" } else { "m4s" };
    let mut segments: [Rc<[u8]>; 3] = std::array::from_fn(|i| {
        std::fs::read(format!("{root}/seg{i}.{ext}"))
            .unwrap()
            .into()
    });
    let reorder = last.is_some();
    if let Some(data) = last {
        segments[2] = data.into()
    }
    let size = segments[2].len();
    let mut cuts = BTreeSet::new();
    if kind == "ts" {
        for pos in (0..size).step_by(188) {
            for delta in [0, 1, 7, 8, 9] {
                cuts.insert(pos + delta);
            }
        }
    } else {
        boundaries(&segments[2], 0, &mut cuts)
    }
    cuts.insert(size);
    let mut other = 0;
    for pos in (0..size).step_by((size / 300).max(1)) {
        if cuts.insert(pos) {
            other += 1
        }
    }
    assert!(other >= 200);
    for chunk in [113, 65536] {
        let (expected, diagnostics) = play(&segments, &list, chunk, None, cap);
        if reorder {
            assert_eq!(diagnostics.len(), if cap == 8 { 2 } else { 0 });
            assert!(diagnostics.iter().all(|d| d.rule == "MP4-D14"));
            if cap > 1024 {
                assert_eq!(expected[expected.len() - 2].data.as_slice(), &[4, 5, 6, 7]);
            }
        }
        for &cut in &cuts {
            let (actual, events) = play(&segments, &list, chunk, Some(cut), cap);
            assert_eq!(events, diagnostics, "chunk {chunk}, cut {cut}");
            assert_eq!(actual.len(), expected.len(), "chunk {chunk}, cut {cut}");
            assert!(actual == expected, "chunk {chunk}, cut {cut}");
        }
    }
}
#[test]
fn forward_mp4() {
    sweep("fmp4", None, Limits::default().max_reorder_buffer)
}
#[test]
fn forward_ts() {
    sweep("ts", None, Limits::default().max_reorder_buffer)
}

fn boxed(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    [
        ((8 + data.len()) as u32).to_be_bytes().as_slice(),
        kind,
        data,
    ]
    .concat()
}
fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}
// Later decode times point back into the gap skipped to reach the second sample.
fn reordered() -> Vec<u8> {
    let moof = |start: u32| {
        let mut traf = boxed(b"tfhd", &words(&[0x20008, 1, 1024]));
        traf.extend(boxed(b"tfdt", &words(&[0, 61440])));
        for offset in [0, 1024, 4, 1028] {
            traf.extend(boxed(b"trun", &words(&[0x201, 1, start + offset, 4])))
        }
        boxed(
            b"moof",
            &[boxed(b"mfhd", &words(&[0, 3])), boxed(b"traf", &traf)].concat(),
        )
    };
    // Exercise interruptions in an extended-size UUID header as well.
    let mut part = words(&[1, u32::from_be_bytes(*b"uuid"), 0, 40]);
    part.extend([0; 24]);
    part.extend(moof(moof(0).len() as u32 + 8));
    part.extend(boxed(
        b"mdat",
        &(0..1032).map(|i| i as u8).collect::<Vec<_>>(),
    ));
    part
}
#[test]
fn forward_reorder() {
    for cap in [8, 2048] {
        sweep("fmp4", Some(reordered()), cap)
    }
}
