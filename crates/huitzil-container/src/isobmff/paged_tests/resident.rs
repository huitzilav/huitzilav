// SPDX-License-Identifier: MPL-2.0
use super::*;

struct Delayed<'a> {
    input: Input<'a>,
    delay: usize,
    waits: usize,
    steps: usize,
}

impl ByteSource for Delayed<'_> {
    fn size(&self) -> Option<u64> {
        self.input.size()
    }
    fn seekable(&self) -> bool {
        true
    }
    fn hint(&mut self, hint: TransportHint) {
        self.input.hint(hint);
    }
    fn resident(&self, offset: u64, len: u64) -> bool {
        self.input.hints.iter().any(|&(calls, hint)| {
            self.input.calls - calls >= self.delay
                && hint
                    == TransportHint::WillRead {
                        offset,
                        len,
                        priority: HintPriority::Soon,
                    }
        })
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if offset > 3_000_000
            && self
                .input
                .hints
                .iter()
                .any(|(_, h)| *h == TransportHint::Sequential)
        {
            self.steps += 1;
            self.waits += usize::from(!self.resident(offset, buf.len() as u64));
        }
        self.input.read_at(offset, buf)
    }
}

#[test]
fn delayed_prefix_steps() {
    let mut data = playback_film(1);
    let start = data.windows(4).position(|w| w == b"stsz").unwrap() + 16;
    for entry in data[start + 4000..start + 8000].as_chunks_mut::<4>().0 {
        *entry = 32768u32.to_be_bytes();
    }
    let mut reference = open(&data, false);
    let source = Delayed {
        input: Input::new(&data),
        delay: 32,
        waits: 0,
        steps: 0,
    };
    let mut d = Mp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();
    while d.bytes_since_reset < 63_000_000 {
        assert_eq!(
            d.read_packet().unwrap().unwrap(),
            reference.read_packet().unwrap().unwrap()
        );
    }
    let src = &d.reader.source;
    eprintln!("steps={} waits={}", src.steps, src.waits);
    assert_eq!(src.waits, 0);
    assert_eq!(src.steps, 67);
}

#[test]
fn opening_announces_its_reads() {
    let film = playback_film(1);
    let mut short = atom(b"mdat", &[42; 300_000]);
    short.extend(&film[3_000_008..]);
    for data in [&film, &short] {
        let d = open(data, false);
        let src = &d.reader.source;
        for (i, &(start, len)) in src.reads.iter().enumerate().skip(1) {
            let announced = src.hints.iter().any(|&(calls, hint)| {
                matches!(hint, TransportHint::WillRead { offset, len: all, priority: HintPriority::Now }
                    if calls <= i && offset <= start && start + len as u64 <= offset + all)
            });
            assert!(announced, "read {i} at {start}+{len}");
        }
    }
}

#[test]
fn unavailable_prefix_stays_pending() {
    let data = playback_film(1);
    let mut reference = open(&data, false);
    let source = Delayed {
        input: Input::new(&data),
        delay: usize::MAX,
        waits: 0,
        steps: 0,
    };
    let mut d = Mp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();
    let (offset, len) = d.track_states[&1]
        .runs
        .composition
        .as_ref()
        .unwrap()
        .background_range(8)
        .unwrap();
    while d.bytes_since_reset < 10_000_000 {
        assert_eq!(
            d.read_packet().unwrap().unwrap(),
            reference.read_packet().unwrap().unwrap()
        );
    }
    let src = &d.reader.source;
    assert_eq!(src.steps, 0);
    let soon = TransportHint::WillRead {
        offset,
        len,
        priority: HintPriority::Soon,
    };
    assert_eq!(
        src.input.hints.iter().filter(|(_, h)| *h == soon).count(),
        1
    );
    for time in [3_603_000_000, 44_000_000, 0] {
        assert_eq!(d.seek(time).unwrap(), reference.seek(time).unwrap());
        for _ in 0..20 {
            assert_eq!(d.read_packet().unwrap(), reference.read_packet().unwrap());
        }
    }
    assert_eq!(d.take_diagnostics(), reference.take_diagnostics());
}

#[test]
fn default_prefix_schedule() {
    let data = playback_film(1);
    let mut d = open(&data, false);
    let src = &mut d.reader.source;
    src.hints.clear();
    src.reads.clear();
    let mut calls = src.calls;
    let mut due = 2 * 1024 * 1024;
    let mut hints = Vec::new();
    let mut reads = Vec::new();
    for (kind, width, count) in [(b"ctts", 8, 210_000), (b"stsc", 12, 220_000)] {
        let table = data.windows(4).rposition(|w| w == kind).unwrap() as u64 + 12;
        let mut offset = table + 16384 / width * width;
        let end = table + count * width;
        while offset < end {
            d.bytes_since_reset = due - 1;
            d.playback_index().unwrap();
            assert_eq!(d.reader.source.hints, hints);
            assert_eq!(d.reader.source.reads.len(), reads.len().saturating_sub(1));
            d.bytes_since_reset = due;
            d.playback_index().unwrap();
            let len = (end - offset).min(65536 / width * width);
            hints.push((
                calls,
                TransportHint::WillRead {
                    offset,
                    len,
                    priority: HintPriority::Soon,
                },
            ));
            reads.push((offset, len as usize));
            calls += 1;
            due += 4 * len;
            offset += len;
        }
    }
    d.bytes_since_reset = due;
    d.playback_index().unwrap();
    assert_eq!(d.reader.source.hints, hints);
    assert_eq!(d.reader.source.reads, reads);
}

fn keep_ranges(input: &Input<'_>) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    for &(calls, hint) in &input.hints {
        if let TransportHint::Keep { offset, len } = hint {
            assert_eq!(calls, input.calls);
            ranges.push((offset, offset + len));
        } else {
            assert!(ranges.is_empty());
        }
    }
    ranges
}

#[test]
fn keep_track_order_and_resume() {
    for audio in [1, 4] {
        let mut data = film(audio);
        let start = 3_000_016;
        let video_len = u32::from_be_bytes(data[start..start + 4].try_into().unwrap()) as usize;
        data[start..].rotate_left(video_len);
        let mut expected = Vec::new();
        let mut pos = start;
        for id in (2..=audio + 1).chain([1]) {
            let end = pos + u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let (kind, skip) = match id {
                1 => (b"ctts", 12 + 16384),
                2 if audio == 1 => (b"stsc", 12 + 16380),
                2 | 3 => (b"stsz", 16),
                _ => (b"co64", 12),
            };
            let table = data[pos..end].windows(4).position(|w| w == kind).unwrap();
            expected.push(((pos + table + skip) as u64, end as u64));
            pos = end;
        }
        expected.rotate_right(1);
        let mut d = open(&data, false);
        assert_eq!(keep_ranges(&d.reader.source), expected);
        d.resume(Input::new(&data), Timeline::Continues).unwrap();
        assert_eq!(keep_ranges(&d.reader.source), expected);
    }
}

#[test]
fn keep_skips_complete_tables() {
    let n = 70_000;
    let mut sizes = vec![0, 0, n];
    sizes.resize(n as usize + 3, 1);
    let mut offsets = vec![0, n];
    offsets.extend(8..8 + n);
    let mut ctts = vec![1 << 24, n];
    for i in 0..n {
        ctts.extend([1, i % 2]);
    }
    let mut tables = words(b"stts", &[0, 1, n, 1]);
    tables.extend(words(b"stsc", &[0, 1, 1, 1, 1]));
    tables.extend(words(b"stsz", &sizes));
    tables.extend(words(b"ctts", &ctts));
    tables.extend(words(b"stco", &offsets));
    let mut data = atom(b"mdat", &vec![42; n as usize]);
    data.extend(atom(b"moov", &track(1, tables)));
    let start = data.windows(4).position(|w| w == b"stsz").unwrap() as u64 + 16;
    let end = data.len() as u64;
    let bytes = u64::from(n) * 4;
    assert_eq!(
        keep_ranges(&open(&data, false).reader.source),
        [(start, start + bytes), (end - bytes, end)]
    );
}

#[test]
fn keep_only_for_paged_movies() {
    let small = page_film(100);
    assert!(keep_ranges(&open(&small, false).reader.source).is_empty());
    let data = page_film(150_000);
    let moov = 150_008;
    let mut payload = data[moov + 8..].to_vec();
    let forward = atom(b"moov", &payload);
    let mut input = Input::new(&forward);
    input.forward = true;
    let d = try_hint(input, None, Limits::default()).unwrap();
    assert!(keep_ranges(&d.reader.source).is_empty());
    payload.extend(atom(b"mvex", &words(b"trex", &[0, 1, 1, 1, 1, 0])));
    let fragmented = atom(b"moov", &payload);
    assert!(keep_ranges(&open(&fragmented, false).reader.source).is_empty());
}

#[test]
fn retry_after_256_kib() {
    let data = playback_film(1);
    let source = Delayed {
        input: Input::new(&data),
        delay: usize::MAX,
        waits: 0,
        steps: 0,
    };
    let mut d = Mp4Demuxer::open(source, HeapAllocator, Limits::default()).unwrap();
    d.record_payload_bytes_read(2 * 1024 * 1024);
    d.playback_index().unwrap();
    d.record_payload_bytes_read(256 * 1024);
    d.playback_index().unwrap();
    d.reader.source.delay = 0;
    d.record_payload_bytes_read(256 * 1024 - 1);
    d.playback_index().unwrap();
    assert_eq!(d.reader.source.steps, 0);
    d.record_payload_bytes_read(1);
    d.playback_index().unwrap();
    assert_eq!(d.reader.source.steps, 1);
}

#[test]
fn landing_precedes_media_read() {
    let data = film(4);
    let mut d = open(&data, false);
    d.reader.source.hints.clear();
    d.seek(601_000_000).unwrap();
    let hints = &d.reader.source.hints;
    assert!(hints.windows(2).any(|pair| matches!(pair,
        [(a, TransportHint::Landing {offset, len}), (b, TransportHint::WillRead {
            offset: at, len: n, priority: HintPriority::Now
        })] if a == b && offset == at && len == n
    )));
}
