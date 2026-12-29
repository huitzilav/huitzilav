// SPDX-License-Identifier: MPL-2.0
use super::*;

fn movie(order: &[u32], edits: &[i32]) -> Vec<u8> {
    movie_of(order, edits, 1)
}

fn movie_of(order: &[u32], edits: &[i32], size: u32) -> Vec<u8> {
    let header = |base| {
        let mut moov = words(b"mvhd", &[0, 0, 0, 1000, 0]);
        for (index, &edit) in edits.iter().enumerate() {
            let id = index as u32 + 1;
            let scale = 1000 * id;
            let mut offsets = vec![0, 0];
            for (i, &tid) in order.iter().enumerate() {
                if tid == id {
                    offsets.push(base + i as u32 * size);
                }
            }
            let n = offsets.len() as u32 - 2;
            offsets[1] = n;
            let mut tables = words(b"stts", &[0, 1, n, scale / 4]);
            tables.extend(words(b"stsc", &[0, 1, 1, 1, 1]));
            tables.extend(words(b"stsz", &[0, size, n]));
            tables.extend(words(b"stco", &offsets));
            let mut t = track(id, tables);
            if n == 1 && id != 1 {
                let handler = t.windows(4).position(|b| b == b"soun").unwrap();
                t[handler..handler + 4].copy_from_slice(b"subt");
                let entry = t.windows(4).position(|b| b == b"mp4a").unwrap();
                t[entry..entry + 4].copy_from_slice(b"tx3g");
            }
            let mdhd = t.windows(4).position(|b| b == b"mdhd").unwrap();
            t[mdhd + 16..mdhd + 20].copy_from_slice(&scale.to_be_bytes());
            let entry = if edit > 0 {
                [edit as u32, u32::MAX]
            } else {
                [0, (-edit) as u32 * id]
            };
            t.extend(atom(
                b"edts",
                &words(b"elst", &[0, 1, entry[0], entry[1], 65536]),
            ));
            let len = t.len() as u32;
            t[..4].copy_from_slice(&len.to_be_bytes());
            moov.extend(t);
        }
        atom(b"moov", &moov)
    };
    let mut data = header(header(0).len() as u32 + 8);
    data.extend(atom(b"mdat", &vec![1; order.len() * size as usize]));
    data
}

fn drain(
    d: &mut Mp4Demuxer<Input<'_>, HeapAllocator>,
    order: &[u32],
    start: usize,
    edits: &[i32],
    bound: bool,
) -> Vec<u32> {
    let mut next = vec![start; edits.len()];
    let mut ids = vec![];
    while let Some(p) = d.read_packet().unwrap() {
        let i = p.track_id as usize - 1;
        let pos = order
            .iter()
            .enumerate()
            .filter(|(_, id)| **id == p.track_id)
            .nth(next[i])
            .unwrap()
            .0;
        assert_eq!(
            p.pos as usize,
            d.reader.source.data.len() - order.len() + pos
        );
        assert_eq!(
            p.dts,
            Some((next[i] as i64 * 250 + i64::from(edits[i])) * i64::from(p.track_id))
        );
        next[i] += 1;
        ids.push(p.track_id);
        if bound {
            for j in 1..next.len() {
                assert!(next[0].abs_diff(next[j]) <= 7, "{next:?}");
            }
        }
    }
    for (i, n) in next.iter().enumerate() {
        assert_eq!(*n, order.iter().filter(|&&id| id == i as u32 + 1).count());
    }
    ids
}

#[test]
fn separated_tracks() {
    for tracks in [vec![1, 2], vec![2, 1], vec![1, 2, 3], (1..=8).collect()] {
        let edits = vec![0; tracks.len()];
        let order = tracks.iter().flat_map(|&id| [id; 48]).collect::<Vec<_>>();
        let data = movie(&order, &edits);
        let mut d = open(&data, false);
        let ids = drain(&mut d, &order, 0, &edits, true);
        assert_eq!(ids[..7], [tracks[0]; 7]);
        assert_eq!(ids[7..20], [tracks[1]; 13]);
        let start = (data.len() - order.len() + 48) as u64;
        let mut soon = d.reader.source.hints.iter().filter_map(|&(calls, h)| {
            if let TransportHint::WillRead {
                offset,
                len,
                priority: HintPriority::Soon,
            } = h
            {
                Some((calls, offset, len))
            } else {
                None
            }
        });
        let (calls, offset, len) = soon.next().unwrap();
        assert_eq!((offset, len), (start, 13));
        assert!(calls <= d.reader.source.calls - order.len() + 4);
        assert!(soon.any(|(_, offset, _)| offset == start - 48 + 7));
        d.seek(4_000_000).unwrap();
        for _ in 0..9 {
            d.read_packet().unwrap();
        }
        d.seek(6_000_000).unwrap();
        assert_eq!(drain(&mut d, &order, 24, &edits, true)[..7], ids[..7]);
    }
}

#[test]
fn file_order() {
    for order in [[1, 2].repeat(48), [[1; 48], [2; 48]].concat()] {
        let data = movie(&order, &[0, 0]);
        let mut input = Input::new(&data);
        input.forward = order[1] == 1;
        let mut d = try_hint(input, None, Limits::default()).unwrap();
        assert_eq!(drain(&mut d, &order, 0, &[0, 0], false), order);
    }
}

#[test]
fn sparse_and_edited() {
    let order = [[1; 48].as_slice(), &[2; 48], &[3]].concat();
    let edits = [0, -1750, 5500];
    let data = movie(&order, &edits);
    let mut d = open(&data, false);
    assert_eq!(d.tracks()[2].kind, TrackKind::Subtitle);
    for _ in 0..3 {
        d.read_packet().unwrap();
    }
    d.resume(Input::new(&data), Timeline::Continues).unwrap();
    let ids = drain(&mut d, &order, 0, &edits, false);
    assert_eq!(ids[..13], [2; 13]);
    assert_eq!(
        ids[..ids.iter().position(|&id| id == 3).unwrap()]
            .iter()
            .filter(|&&id| id == 1)
            .count(),
        29
    );
}

#[test]
fn repeated_id_shares_one_cursor() {
    let mut data = movie(&[1, 2, 1, 2], &[0, 0]);
    let second = data
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"tkhd")
        .nth(1)
        .unwrap()
        .0;
    data[second + 16..second + 20].copy_from_slice(&1u32.to_be_bytes());
    let mut d = open(&data, false);
    let first = d.read_packet().unwrap().unwrap();
    let second = d.read_packet().unwrap().unwrap();
    assert_ne!(first.pos, second.pos);
    assert!(d.read_packet().unwrap().is_none());
}

#[test]
fn burst_hint_includes_boundary_sample() {
    let order = [[1; 24].as_slice(), &[2; 48]].concat();
    let mut data = movie(&order, &[0, 0]);
    let timing = data.windows(4).position(|b| b == b"stts").unwrap();
    data[timing + 16..timing + 20].copy_from_slice(&500u32.to_be_bytes());
    let mut d = open(&data, false);
    for _ in 0..3 {
        d.read_packet().unwrap();
    }
    let offset = (data.len() - 48) as u64;
    assert!(d.reader.source.hints.iter().any(|(_, h)| *h
        == TransportHint::WillRead {
            offset,
            len: 14,
            priority: HintPriority::Soon
        }));
    assert_eq!(d.read_packet().unwrap().unwrap().track_id, 1);
    for _ in 0..14 {
        assert_eq!(d.read_packet().unwrap().unwrap().track_id, 2);
    }
    assert_eq!(d.read_packet().unwrap().unwrap().track_id, 1);
}

#[test]
fn distant_switch_defers_burst_hint() {
    // At 10,000 samples per second, the switch is over 5,000 samples away.
    let order = [[1; 6000].as_slice(), &[2; 8]].concat();
    let mut data = movie(&order, &[0, -1000]);
    let timing = data.windows(4).position(|b| b == b"stts").unwrap();
    data[timing + 16..timing + 20].copy_from_slice(&1u32.to_be_bytes());
    let mdhd = data.windows(4).position(|b| b == b"mdhd").unwrap();
    data[mdhd + 16..mdhd + 20].copy_from_slice(&10000u32.to_be_bytes());
    let mut d = open(&data, false);
    assert_eq!(d.read_packet().unwrap().unwrap().track_id, 1);
    let audio = (data.len() - 8) as u64;
    assert!(!d.reader.source.hints.iter().any(|(_, h)| matches!(h,
        TransportHint::WillRead { offset, priority: HintPriority::Soon, .. } if *offset == audio)));
}

// MP4-D26. The next read-ahead goes on where the last one stopped. Starting again from the current
// sample must announce the same.
#[test]
fn read_ahead_goes_on() {
    let orders = [
        [1, 2].repeat(150),
        [1, 1, 1, 2, 3].repeat(60),
        // The second track lags behind, so there are bursts in between.
        [
            [1, 2].repeat(60),
            vec![1; 40],
            vec![2; 40],
            [2, 1].repeat(60),
        ]
        .concat(),
        // The third one ends early.
        [[1, 2, 3].repeat(30), [1, 2].repeat(80)].concat(),
    ];
    for order in orders {
        let edits = vec![0; *order.iter().max().unwrap() as usize];
        let data = movie_of(&order, &edits, 70_001);
        let hints = |again| {
            let mut d = open(&data, false);
            let mut kept = 0;
            for n in 0.. {
                if again {
                    d.merge.ahead = None;
                }
                if n == 200 {
                    d.seek(3_000_000).unwrap();
                }
                kept += u32::from(d.merge.ahead.is_some());
                if d.read_packet().unwrap().is_none() {
                    break;
                }
            }
            (kept, format!("{:?}", d.reader.source.hints))
        };
        let ((kept, on), (_, again)) = (hints(false), hints(true));
        // Every other sample of the second film starts or ends a burst.
        assert_eq!(kept > 0, order[1] == 2);
        assert_eq!(on, again);
    }
}
