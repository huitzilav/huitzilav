// SPDX-License-Identifier: MPL-2.0
//! Complete lists whose segments are far smaller than what the reader asks for at once.
use super::*;

/// Play a little, skip, and look at where that landed and which segment was asked for first.
fn skip_around(s: &Server) {
    let mut d = s.reference();
    let start = d.start_us();
    for second in [0, 25, 3, 37, 12, 30, 11] {
        for _ in 0..20 {
            d.read_packet().unwrap().unwrap();
        }
        let target = start + second * 1_000_000 + 600_000;
        let before = s.0.borrow().requests.len();
        let SeekOutcome::Done { landed_us } = d.seek(target).unwrap() else {
            panic!()
        };
        assert!(
            (target - 600_000..=target).contains(&landed_us),
            "{second}: {landed_us} for {target}"
        );
        let RequestKind::Media { sequence } = s.0.borrow().requests[before] else {
            continue;
        };
        assert_eq!(sequence, second as u64);
    }
}

#[test]
fn skips_in_tiny_segments() {
    skip_around(&Server::new("mpegts"));
}

#[test]
fn skips_in_tiny_segments_with_sound_first() {
    let s = Server::new("mpegts");
    let mut bytes = s.0.borrow().bytes.to_vec();
    for segment in &s.0.borrow().all.segments {
        let (off, len) = segment.byte_range.unwrap();
        let packets = &mut bytes[off as usize..(off + len) as usize];
        // Tables, sound, picture. The order within each of them stays.
        packets.as_chunks_mut::<188>().0.sort_by_key(|p| {
            match u16::from(p[1] & 0x1f) << 8 | u16::from(p[2]) {
                0x100 => 2,
                0x101 => 1,
                _ => 0,
            }
        });
    }
    s.0.borrow_mut().bytes = Box::leak(bytes.into_boxed_slice());
    skip_around(&s);
}

#[test]
fn interrupted_skip_keeps_segment_times() {
    let s = Server::new("mpegts");
    (s.0.borrow_mut().now, s.0.borrow_mut().width) = (40, 40);
    let mut d = s.open_reader(Some(0));
    let target = d.start_us() + 30_600_000;
    for _ in 0..20 {
        d.read_packet().unwrap().unwrap();
    }
    s.0.borrow_mut().fail_read = Some(IoError::Interrupted);
    assert!(d.seek(target).is_err());
    // The old place goes on, and what it hands out is not from the segment that wasn't reached.
    for _ in 0..100 {
        d.read_packet().unwrap().unwrap();
    }
    let before = s.0.borrow().requests.len();
    let SeekOutcome::Done { landed_us } = d.seek(target).unwrap() else {
        panic!()
    };
    assert_eq!(landed_us, target - 600_000);
    let RequestKind::Media { sequence } = s.0.borrow().requests[before] else {
        panic!()
    };
    assert_eq!(sequence, 130);
}

#[test]
fn skips_ask_only_for_segments_they_need() {
    let s = Server::new("mpegts");
    let mut d = s.reference();
    let start = d.start_us();
    let mut counts = vec![s.0.borrow().requests.len()];
    for second in [25, 3, 37, 12] {
        s.0.borrow_mut().requests.clear();
        d.seek(start + second * 1_000_000 + 600_000).unwrap();
        counts.push(s.0.borrow().requests.len());
    }
    // The segment itself and the next one, whose first picture is behind the target.
    assert!(counts.iter().all(|n| *n <= 2), "{counts:?}");
}
