// SPDX-License-Identifier: MPL-2.0
//! Damaged input: the work must grow with its size, however it is cut into PES packets.
use super::*;
use huitzil_core::HeapAllocator;

fn noise(len: usize) -> Vec<u8> {
    let mut seed = 12345u32;
    std::iter::repeat_with(|| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 24) as u8
    })
    .take(len)
    .collect()
}

fn push_sound(framer: &mut AudioFramer, bytes: &[u8], piece: usize) -> Vec<(Option<i64>, Vec<u8>)> {
    let mut out = Vec::new();
    for (i, part) in bytes.chunks(piece).enumerate() {
        let (frames, _) = framer.push(&mut HeapAllocator, part, Some(i as i64), 0, false);
        out.extend(frames);
    }
    out.extend(framer.flush());
    out.into_iter()
        .map(|f| (f.pts, f.data.buffer.expect("allocated").to_vec()))
        .collect()
}

#[test]
fn damaged_sound_is_parsed_only_at_possible_frame_starts() {
    let bytes = noise(256 * 1024);
    for codec in [
        CodecId::Aac,
        CodecId::AacLatm,
        CodecId::Ac3,
        CodecId::Dts,
        CodecId::Mp3,
        CodecId::Opus,
    ] {
        STEPS.set(0);
        push_sound(&mut AudioFramer::new(codec), &bytes, 1000);
        let steps = STEPS.get();
        assert!(
            steps < bytes.len() / 50,
            "{codec:?}: {steps} parser calls for {} bytes",
            bytes.len()
        );
    }
}

#[test]
fn long_opus_size_is_read_once() {
    let mut bytes = vec![0x7f, 0xe0];
    bytes.resize(64 * 1024, 0xff);
    STEPS.set(0);
    assert!(push_sound(&mut AudioFramer::new(CodecId::Opus), &bytes, 100).is_empty());
    let steps = STEPS.get();
    assert!(
        steps < 2 * bytes.len(),
        "{steps} steps for {} bytes",
        bytes.len()
    );
}

/// Sizes whose field or payload is spread over many PES packets, with noise around the frames.
#[test]
fn opus_frames_do_not_depend_on_the_pes_cuts() {
    let mut bytes = vec![1, 2, 3];
    for (size, flags) in [
        (0usize, 0xe0),
        (254, 0xe0),
        (255, 0xf8),
        (3000, 0xe0),
        (20, 0xe4),
    ] {
        bytes.extend([0x7f, flags]);
        bytes.extend(std::iter::repeat_n(0xff, size / 255));
        bytes.push((size % 255) as u8);
        bytes.extend(match flags {
            0xf8 => &[0; 4][..],
            0xe4 => &[2, 0, 0],
            _ => &[],
        });
        bytes.extend(std::iter::repeat_n(0x11, size));
        bytes.extend([9, 9]);
    }
    let data = |piece| -> Vec<Vec<u8>> {
        push_sound(&mut AudioFramer::new(CodecId::Opus), &bytes, piece)
            .into_iter()
            .map(|(_, d)| d)
            .collect()
    };
    let whole = data(usize::MAX);
    assert_eq!(
        whole.iter().map(Vec::len).collect::<Vec<_>>(),
        [0, 254, 255, 3000, 20]
    );
    for piece in 1..20 {
        assert_eq!(data(piece), whole, "{piece} bytes per PES");
    }
}

#[test]
fn garbage_before_the_first_picture_keeps_no_growing_cost() {
    let mut splitter = AnnexBSplitter::new(false, 10_000);
    let mut push = |bytes: &[u8], pts| {
        splitter.push(
            &mut HeapAllocator,
            bytes,
            Some(pts),
            None,
            pts as u64,
            false,
        )
    };
    STEPS.set(0);
    for pts in 0..20_000 {
        assert!(push(&[0x55], pts).is_empty());
    }
    let steps = STEPS.get();
    assert!(steps < 4 * 20_000, "{steps} steps for 20000 PES");
    // The pictures after it still take the time of their own PES.
    let picture = [0, 0, 0, 1, 0x65, 0x88, 1, 2];
    assert!(push(&picture, 30_000).is_empty());
    let first = push(&picture, 30_001);
    assert_eq!((first.len(), first[0].pts), (1, Some(30_000)));
    let second = push(&picture, 30_002);
    assert_eq!(second[0].pts, Some(30_001));
    assert_eq!(second[0].data.buffer.as_deref().unwrap(), picture);
}

/// Long data without a single packet must not keep a player waiting after it gave up.
#[test]
fn abort_ends_the_search_for_the_next_packet() {
    use std::cell::Cell;
    use std::rc::Rc;
    struct Source {
        data: Vec<u8>,
        reads: Rc<Cell<usize>>,
        stop_at: Rc<Cell<usize>>,
    }
    impl ByteSource for Source {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
            self.reads.set(self.reads.get() + 1);
            let bytes = self.data.get(offset as usize..).unwrap_or_default();
            let n = bytes.len().min(buf.len());
            buf[..n].copy_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            None
        }
        fn seekable(&self) -> bool {
            false
        }
        fn aborted(&self) -> bool {
            self.reads.get() >= self.stop_at.get()
        }
    }
    let mut data = include_bytes!("../../tests/fixtures/ts/ts_h264_aac.ts").to_vec();
    data.resize(data.len() + 8 * 1024 * 1024, 0);
    let (reads, stop_at) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(usize::MAX)));
    let source = Source {
        data,
        reads: Rc::clone(&reads),
        stop_at: Rc::clone(&stop_at),
    };
    let mut demuxer = TsDemuxer::open(source, HeapAllocator, Limits::default()).unwrap();
    stop_at.set(reads.get() + 20);
    let end = loop {
        match demuxer.read_packet() {
            Ok(Some(_)) => {}
            other => break other,
        }
    };
    assert!(matches!(end, Err(Error::Io(IoError::Aborted))));
    assert_eq!(reads.get(), stop_at.get(), "reads after the abort");
}
