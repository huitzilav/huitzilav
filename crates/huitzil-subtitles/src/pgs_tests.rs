// SPDX-License-Identifier: MPL-2.0
use crate::{
    Error, Picture, Subtitles, SupIter,
    tests::{draw, packet, rgba, track},
};
use huitzil_core::CodecId;

const WHITE: [u8; 4] = [255, 255, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const HALF: [u8; 4] = [128, 128, 128, 128];
const NONE: [u8; 4] = [0; 4];
const START: u8 = 0x80;
const ACQUISITION: u8 = 0x40;
const NORMAL: u8 = 0;

fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
    [&[kind], &(body.len() as u16).to_be_bytes()[..], body].concat()
}
fn words(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}
/// Object, flags, place and, if the flags say so, the cropped part.
fn place(object: u16, flags: u8, x: u16, y: u16, crop: &[u16]) -> Vec<u8> {
    [
        &words(&[object])[..],
        &[0, flags],
        &words(&[x, y]),
        &words(crop),
    ]
    .concat()
}
fn composition(state: u8, palette: u8, places: &[Vec<u8>]) -> Vec<u8> {
    let head = [0x10, 0, 1, state, 0, palette, places.len() as u8];
    segment(
        0x16,
        &[&words(&[1920, 1080])[..], &head, &places.concat()].concat(),
    )
}
fn palette(id: u8, entries: &[[u8; 5]]) -> Vec<u8> {
    segment(0x14, &[&[id, 0][..], entries.as_flattened()].concat())
}
/// White, black and a half transparent white as 1, 2 and 3.
fn colours() -> Vec<u8> {
    let entries = [
        [1, 235, 128, 128, 255],
        [2, 16, 128, 128, 255],
        [3, 235, 128, 128, 128],
    ];
    palette(0, &entries)
}
fn object(id: u16, width: u16, height: u16, runs: &[u8]) -> Vec<u8> {
    part(id, 0xc0, &[&words(&[width, height])[..], runs].concat())
}
fn part(id: u16, flags: u8, data: &[u8]) -> Vec<u8> {
    let length: &[u8] = if flags & 0x80 != 0 { &[0, 0, 0] } else { &[] };
    segment(
        0x15,
        &[&words(&[id])[..], &[0, flags], length, data].concat(),
    )
}
fn set(parts: &[Vec<u8>]) -> Vec<u8> {
    [parts.concat(), segment(0x80, &[])].concat()
}
fn subtitles(sets: &[Vec<u8>]) -> Subtitles {
    let mut s = Subtitles::new(&track(CodecId::HdmvPgs, &[])).unwrap();
    for (i, set) in sets.iter().enumerate() {
        s.push(&packet(i as i64 * 1000, 0, set.clone())).unwrap();
    }
    s
}
fn places(p: &Picture<'_>) -> Vec<[i64; 4]> {
    p.images.iter().map(|i| rgba(i).0).collect()
}
const TWO_BY_TWO: &[u8] = &[1, 2, 0, 0, 3, 1, 0, 0];

/// PGS-D01, PGS-D08. Shown until a set without objects, whatever the packet's duration says.
#[test]
fn shows_and_clears() {
    let set1 = set(&[
        composition(START, 0, &[place(0, 0, 100, 900, &[])]),
        segment(0x17, &[0]),
        segment(0x99, &[1, 2, 3]),
        colours(),
        object(0, 2, 2, TWO_BY_TWO),
    ]);
    let mut s = Subtitles::new(&track(CodecId::HdmvPgs, &[])).unwrap();
    s.push(&packet(0, 10, set1)).unwrap();
    s.push(&packet(5000, 0, set(&[composition(NORMAL, 0, &[])])))
        .unwrap();
    let p = draw(&mut s, 0);
    assert_eq!(p.canvas, (1920, 1080));
    let expected = ([100, 900, 2, 2], &[WHITE, BLACK, HALF, WHITE][..]);
    assert_eq!(rgba(&p.images[0]), expected);
    assert!(!p.images[0].forced);
    assert!(!draw(&mut s, 4999).changed);
    let p = draw(&mut s, 5000);
    assert!(p.changed && p.images.is_empty());
}

/// PGS-D07. Every form of a run, a line that ends early, one that is too long, and one that is missing.
#[test]
fn runs() {
    let mut runs = vec![0, 0x81, 1, 0, 0x01, 0, 0xc0, 70, 2, 0, 0x40, 64, 1, 0, 0];
    runs.extend([1, 0, 0]);
    runs.extend([0, 0xc1, 0, 1, 0, 0]);
    let data = set(&[
        composition(START, 0, &[place(0, 0, 0, 0, &[])]),
        colours(),
        object(0, 137, 4, &runs),
    ]);
    let mut s = subtitles(&[data]);
    let p = draw(&mut s, 0);
    let (place, pixels) = rgba(&p.images[0]);
    // The last line is transparent, so it isn't part of the image.
    assert_eq!(place, [0, 0, 137, 3]);
    let line: Vec<_> = [(WHITE, 1), (NONE, 1), (BLACK, 70), (NONE, 64), (WHITE, 1)]
        .iter()
        .flat_map(|&(c, n)| vec![c; n])
        .collect();
    assert_eq!(pixels[..137], line);
    assert_eq!(pixels[137], WHITE);
    assert_eq!(pixels[138..274], [NONE; 136]);
    assert_eq!(pixels[274..], [WHITE; 137]);
}

/// PGS-D03. The cropped part goes to the place of the object. Being forced is another flag.
#[test]
fn crops_and_forces() {
    let runs = [1, 1, 2, 2, 0, 0, 1, 2, 1, 2, 0, 0, 2, 2, 1, 1, 0, 0];
    let first = place(5, 0x80, 10, 20, &[1, 1, 2, 9]);
    let second = place(5, 0x40, 50, 60, &[]);
    let data = set(&[
        composition(START, 0, &[first, second]),
        colours(),
        object(5, 4, 3, &runs),
    ]);
    let mut s = subtitles(&[data]);
    let p = draw(&mut s, 0);
    let expected = ([10, 20, 2, 2], &[BLACK, WHITE, BLACK, WHITE][..]);
    assert_eq!(rgba(&p.images[0]), expected);
    assert_eq!(rgba(&p.images[1]).0, [50, 60, 4, 3]);
    assert_eq!([p.images[0].forced, p.images[1].forced], [false, true]);
}

/// PGS-D02, PGS-D04. A normal set builds on what is there. An epoch starts with nothing.
#[test]
fn keeps_state_within_an_epoch() {
    let here = |state, palette| composition(state, palette, &[place(1, 0, 0, 0, &[])]);
    let mut s = subtitles(&[
        set(&[here(START, 0), colours(), object(1, 2, 1, &[1, 2, 0, 0])]),
        set(&[here(NORMAL, 0), palette(0, &[[2, 235, 128, 128, 255]])]),
        set(&[here(NORMAL, 9), palette(9, &[[1, 16, 128, 128, 255]])]),
        set(&[here(ACQUISITION, 0), object(1, 1, 1, &[1, 0, 0])]),
        set(&[here(NORMAL, 7)]),
        set(&[here(START, 0), colours()]),
    ]);
    assert_eq!(rgba(&draw(&mut s, 0).images[0]).1, [WHITE, BLACK]);
    assert_eq!(rgba(&draw(&mut s, 1000).images[0]).1, [WHITE, WHITE]);
    assert_eq!(rgba(&draw(&mut s, 2000).images[0]).1, [BLACK]);
    assert_eq!(rgba(&draw(&mut s, 3000).images[0]).1, [WHITE]);
    assert!(draw(&mut s, 4000).images.is_empty(), "unknown palette");
    assert!(
        draw(&mut s, 5000).images.is_empty(),
        "object of the last epoch"
    );
}

/// PGS-D02. After a seek into the middle nothing is shown until a set that stands alone.
#[test]
fn waits_for_a_complete_set() {
    let there = [place(0, 0, 0, 0, &[])];
    let mut s = subtitles(&[
        set(&[composition(NORMAL, 0, &there)]),
        set(&[
            composition(ACQUISITION, 0, &there),
            colours(),
            object(0, 1, 1, &[1]),
        ]),
    ]);
    assert!(draw(&mut s, 0).images.is_empty());
    assert_eq!(places(&draw(&mut s, 1000)), [[0, 0, 1, 1]]);
}

/// PGS-D05.
#[test]
fn joins_the_parts_of_an_object() {
    let c = composition(START, 0, &[place(3, 0, 0, 0, &[])]);
    let first = part(3, 0x80, &[&words(&[3, 1])[..], &[1, 1]].concat());
    let whole = set(&[
        c.clone(),
        colours(),
        first.clone(),
        part(3, 0, &[2]),
        part(3, 0x40, &[0, 0]),
    ]);
    let open = set(&[c.clone(), colours(), first.clone()]);
    let other = set(&[c, colours(), first, part(4, 0x40, &[2])]);
    let mut s = subtitles(&[whole, open, other]);
    assert_eq!(rgba(&draw(&mut s, 0).images[0]).1, [WHITE, WHITE, BLACK]);
    assert!(draw(&mut s, 1000).images.is_empty());
    assert_eq!(s.draw(2_000_000, (1, 1)).err(), Some(Error::Damaged));
}

/// PGS-D06.
#[test]
fn limits() {
    let c = composition(START, 0, &[place(0, 0, 0, 0, &[]), place(1, 0, 0, 0, &[])]);
    let huge = object(0, 65535, 65535, &[1]);
    let mut s = subtitles(&[set(&[c.clone(), colours(), huge, object(1, 1, 1, &[1])])]);
    assert_eq!(places(&draw(&mut s, 0)), [[0, 0, 1, 1]]);
    let mut parts = vec![c, colours(), part(0, 0x80, &[0; 60_000])];
    parts.extend((0..300).map(|_| part(0, 0, &[1; 60_000])));
    let mut s = subtitles(&[set(&parts)]);
    assert_eq!(s.draw(0, (1, 1)).err(), Some(Error::Damaged));
}

/// PGS-D01.
#[test]
fn damaged_segments() {
    let good = set(&[
        composition(START, 0, &[place(0, 0x80, 0, 0, &[0, 0, 1, 1])]),
        colours(),
        object(0, 1, 1, &[1]),
    ]);
    for length in 1..good.len() {
        let mut s = subtitles(&[good[..length].to_vec()]);
        let _ = s.draw(0, (1, 1));
    }
    let mut s = subtitles(&[good[..good.len() - 1].to_vec()]);
    assert_eq!(s.draw(0, (1, 1)).err(), Some(Error::Damaged));
}

#[test]
fn trailing_bytes_after_end_and_empty_crop() {
    // Trailing padding byte after a complete END segment keeps the picture.
    let mut with_trailing = set(&[
        composition(START, 0, &[place(0, 0, 10, 20, &[])]),
        colours(),
        object(0, 2, 2, TWO_BY_TWO),
    ]);
    with_trailing.push(0x00);
    let mut s = subtitles(&[with_trailing]);
    assert_eq!(places(&draw(&mut s, 0)), [[10, 20, 2, 2]]);

    // A crop with width=0 or height=0 is treated as no crop (whole object).
    let empty_crop = set(&[
        composition(START, 0, &[place(0, 0x80, 10, 20, &[0, 0, 0, 0])]),
        colours(),
        object(0, 2, 2, TWO_BY_TWO),
    ]);
    let mut s = subtitles(&[empty_crop]);
    assert_eq!(places(&draw(&mut s, 0)), [[10, 20, 2, 2]]);
}

#[test]
fn from_sup_loads_display_sets_and_pq_palette() {
    let wrap_sup = |pts_90k: u32, seg: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(10 + seg.len());
        out.extend_from_slice(b"PG");
        out.extend_from_slice(&pts_90k.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(seg);
        out
    };
    let mut sup = Vec::new();
    for seg in [
        composition(START, 0, &[place(0, 0, 10, 20, &[])]),
        // Entry 1: Y=146 (~203-nit PQ white), Entry 2: Y=16 (black).
        palette(0, &[[1, 146, 128, 128, 255], [2, 16, 128, 128, 255]]),
        object(0, 2, 1, &[1, 2, 0, 0]),
        segment(0x80, &[]),
    ] {
        sup.extend(wrap_sup(90_000, &seg));
    }
    let mut s = Subtitles::from_sup(&sup).unwrap();
    assert!(s.draw(500_000, (0, 0)).unwrap().images.is_empty());
    let sdr = s.draw(1_000_000, (0, 0)).unwrap();
    assert_eq!(sdr.images.len(), 1);
    let sdr_px = rgba(&sdr.images[0]).1.to_vec();
    // Under SDR, Y=146 is mid-grey (~151); under PQ (203-nit graphics white), it maps near 255.
    assert!(sdr_px[0][0] < 170);
    s.set_pq_palette(true);
    let pq = s.draw(1_000_000, (0, 0)).unwrap();
    let pq_px = rgba(&pq.images[0]).1;
    assert!(pq_px[0][0] >= 245, "got {:?}", pq_px[0]);
    assert_eq!(pq_px[1], BLACK);
}

#[test]
fn sup_goes_on_behind_damage() {
    let wrap = |seg: &[u8]| [b"PG".as_slice(), &[0, 1, 95, 144], &[0; 4], seg].concat();
    let one = |id: u8| -> Vec<Vec<u8>> {
        [
            composition(START, 0, &[place(0, 0, 10, 20, &[])]),
            colours(),
            object(0, 2, 1, &[id, 2, 0, 0]),
            segment(0x80, &[]),
        ]
        .map(|s| wrap(&s))
        .into()
    };
    let sets: Vec<_> = (1..=4).map(one).collect();
    let read = |file: &[u8]| {
        let (mut good, mut bad) = (vec![], 0);
        for item in SupIter::new(file) {
            match item {
                Ok((_, set)) => good.push(set),
                Err(e) => {
                    assert_eq!(e, Error::Damaged);
                    bad += 1;
                }
            }
        }
        (good, bad)
    };
    let all = read(&sets.concat().concat());
    assert_eq!((all.0.len(), all.1), (4, 0));
    let without_second = [&all.0[..1], &all.0[2..]].concat();
    // Each segment of the second set in turn: no magic, a length far beyond the file, and lengths that
    // end inside a later set.
    for n in 0..4 {
        for (at, bytes) in [
            (0, [0, 0]),
            (11, [0xff, 0xff]),
            (11, [0, 40]),
            (11, [0, 91]),
        ] {
            let mut sets = sets.clone();
            sets[1][n][at..at + 2].copy_from_slice(&bytes);
            let (good, bad) = read(&sets.concat().concat());
            // The length of an end marker isn't needed.
            if n == 3 && at == 11 {
                assert!(good == all.0 && bad == 0);
                continue;
            }
            assert!(
                good == without_second && bad >= 1,
                "{n} {at} {bytes:?}: {} {bad}",
                good.len()
            );
        }
    }
    // The file ends in the middle of its last set.
    let file = sets.concat().concat();
    let (good, bad) = read(&file[..file.len() - 20]);
    assert!(good == all.0[..3] && bad == 1);

    let mut s = Subtitles::from_sup(&[b"junk".as_slice(), &file].concat()).unwrap();
    assert_eq!(s.draw(1_000_000, (0, 0)).unwrap().images.len(), 1);
    assert!(matches!(
        Subtitles::from_sup(&[7; 500]),
        Err(Error::Damaged)
    ));
}

/// PGS-D01. Files edited without their windows would lose the subtitle, so nothing is cut at one.
#[test]
fn window_does_not_clip() {
    let row = [&[1u8; 40][..], &[0, 0]].concat();
    let data = set(&[
        composition(START, 0, &[place(0, 0, 100, 20, &[])]),
        segment(0x17, &[1, 0, 0, 110, 0, 20, 0, 10, 0, 1]),
        colours(),
        object(0, 40, 1, &row),
    ]);
    let mut s = subtitles(&[data]);
    let p = draw(&mut s, 0);
    assert_eq!(rgba(&p.images[0]).0, [100, 20, 40, 1]);
}

/// The segments of a set as they are in a `.sup` file.
fn sup(pts_90k: u32, segments: &[Vec<u8>]) -> Vec<u8> {
    segments
        .iter()
        .flat_map(|s| [b"PG", &pts_90k.to_be_bytes()[..], &[0; 4], s].concat())
        .collect()
}

/// IMG-D08, PGS-D09. A whole file stays usable after a reset, and any place in it can be drawn at any time.
#[test]
fn whole_sup_survives_reset_and_jumps() {
    let one = |i: u32| {
        // Every fourth set only moves what the one before has brought along.
        let state = if i % 4 == 3 { NORMAL } else { START };
        let mut segments = vec![composition(state, 0, &[place(0, 0, i as u16, 20, &[])])];
        if state == START {
            segments.extend([colours(), object(0, 2, 2, TWO_BY_TWO)]);
            // More than 4 MiB in total, which is what can be kept of pushed packets.
            segments.push(segment(0x99, &[0; 20_000]));
        }
        segments.push(segment(0x80, &[]));
        sup(i * 90_000, &segments)
    };
    let file: Vec<u8> = (1..=1000).flat_map(one).collect();
    let mut s = Subtitles::from_sup(&file).unwrap();
    let x = |s: &mut Subtitles, seconds: i64| places(&draw(s, seconds * 1000))[0][0];
    for seconds in [10, 999, 10, 11, 400, 399, 1000, 1] {
        assert_eq!(x(&mut s, seconds), seconds);
    }
    s.reset();
    assert!(draw(&mut s, 0).images.is_empty());
    assert_eq!(x(&mut s, 1), 1);
    s.reset();
    assert_eq!(x(&mut s, 999), 999);
    assert_eq!(s.next_change(), Some(1_000_000_000));
}

/// IMG-D07. However large, the packet before the last one is there for a step back.
#[test]
fn large_packet_is_kept_for_a_step_back() {
    let mut parts = vec![
        composition(START, 0, &[place(0, 0, 7, 0, &[])]),
        colours(),
        object(0, 1, 1, &[1]),
    ];
    parts.extend((0..80).map(|_| segment(0x99, &[0; 65_535])));
    let mut s = subtitles(&[set(&parts), set(&[composition(NORMAL, 0, &[])])]);
    assert_eq!(draw(&mut s, 0).images.len(), 1);
    assert!(draw(&mut s, 1000).images.is_empty());
    assert_eq!(places(&draw(&mut s, 960)), [[7, 0, 1, 1]]);
}

/// SUB-D23, SUB-D24. A set without its end marker is dropped, and the others keep their own times.
#[test]
fn sup_drops_unfinished_sets() {
    let end = segment(0x80, &[]);
    let one = |i: u32, whole: bool| {
        let mut s = vec![composition(START, 0, &[place(0, 0, i as u16, 0, &[])])];
        s.extend(whole.then(|| end.clone()));
        sup(i * 90_000, &s)
    };
    for (whole, times) in [
        ([false, true, true], &[Err(()), Ok(2), Ok(3)][..]),
        ([true, false, true], &[Ok(1), Err(()), Ok(3)]),
        ([true, true, false], &[Ok(1), Ok(2), Err(())]),
        ([false, false, false], &[Err(()); 3]),
    ] {
        let file: Vec<u8> = (1..=3)
            .flat_map(|i| one(i, whole[i as usize - 1]))
            .collect();
        let got: Vec<_> = SupIter::new(&file)
            .map(|r| r.map(|(t, _)| t / 90_000).map_err(|_| ()))
            .collect();
        assert_eq!(got, times);
    }
}
