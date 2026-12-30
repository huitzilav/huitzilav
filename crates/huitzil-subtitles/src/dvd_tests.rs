// SPDX-License-Identifier: MPL-2.0
use crate::{
    Error, Subtitles,
    tests::{draw, packet, rgba, track},
};
use huitzil_core::CodecId;

const SETTINGS: &str = "# comment\nsize: 720x576\npalette: 000000, ff0000, 00ff00, 0000ff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, ffffff\nforced subs: OFF\n";
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
/// Colours 1 to 3 are red, green and blue.
const COLOURS: [u8; 3] = [3, 0x32, 0x10];
const OPAQUE: [u8; 3] = [4, 0xff, 0xf0];

fn area(left: u16, right: u16, top: u16, bottom: u16) -> Vec<u8> {
    let pair = |a: u16, b: u16| [(a >> 4) as u8, (a << 4) as u8 | (b >> 8) as u8, b as u8];
    [&[5][..], &pair(left, right), &pair(top, bottom)].concat()
}
/// Puts a packet together from the lines of both fields and control sequences with their delays.
fn unit(even: &[u8], odd: &[u8], sequences: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let control = 4 + even.len() + odd.len();
    let mut out = [&[0, 0][..], &(control as u16).to_be_bytes(), even, odd].concat();
    for (i, (delay, commands)) in sequences.iter().enumerate() {
        let next = out.len()
            + if i + 1 < sequences.len() {
                5 + commands.len()
            } else {
                0
            };
        out.extend(delay.to_be_bytes());
        out.extend((next as u16).to_be_bytes());
        out.extend(commands);
        out.push(0xff);
    }
    let size = (out.len() as u16).to_be_bytes();
    out[..2].copy_from_slice(&size);
    out
}
fn fields(odd: usize) -> Vec<u8> {
    [
        &[6][..],
        &4u16.to_be_bytes(),
        &(4 + odd as u16).to_be_bytes(),
    ]
    .concat()
}
/// Everything to show an area whose second field starts after so many bytes.
fn start(area: Vec<u8>, odd: usize) -> Vec<u8> {
    [&COLOURS[..], &OPAQUE, &area, &fields(odd), &[1]].concat()
}
fn subtitles(settings: &str, packets: &[(i64, i64, Vec<u8>)]) -> Subtitles {
    let mut s = Subtitles::new(&track(CodecId::DvdSubtitle, settings.as_bytes())).unwrap();
    for (ms, duration, data) in packets {
        s.push(&packet(*ms, *duration, data.clone())).unwrap();
    }
    s
}
/// Four pixels: one red, two green, one blue.
const LINE: [u8; 2] = [0b0101_1010, 0b0111_0000];

/// DVD-D01 to DVD-D03. Two fields, colours of the settings, start and stop.
#[test]
fn shows_and_stops() {
    // Lines 0 and 2: red, two green, blue. Line 1: blue to its end.
    let even = [LINE, LINE].concat();
    let data = unit(
        &even,
        &[0, 0b0000_0011],
        &[(0, start(area(100, 103, 500, 502), 4)), (88, vec![2])],
    );
    let mut s = subtitles(SETTINGS, &[(1000, 0, data)]);
    let p = draw(&mut s, 1000);
    assert_eq!(p.canvas, (720, 576));
    let line = [RED, GREEN, GREEN, BLUE];
    let expected = [line, [BLUE; 4], line].concat();
    assert_eq!(rgba(&p.images[0]), ([100, 500, 4, 3], &expected[..]));
    // 88 units of 1024/90000 s.
    assert_eq!(s.next_change(), Some(2_001_244));
    assert!(!draw(&mut s, 2001).changed);
    assert!(draw(&mut s, 2002).images.is_empty());
    assert_eq!(s.next_change(), None);
}

/// DVD-D03. Every length of a code, and a line that wants to be too long.
#[test]
fn runs() {
    let mut nibbles = vec![];
    // Lengths 3, 15, 63, 255, then 200 more than there is room for.
    for (code, size) in [
        (3 << 2 | 1, 1),
        (15 << 2 | 2, 2),
        (63 << 2 | 3, 3),
        (255 << 2 | 1, 4),
        (200 << 2 | 2, 4),
    ] {
        nibbles.extend((0..size).rev().map(|i| (code >> (4 * i)) as u8 & 15));
    }
    let data: Vec<u8> = nibbles
        .as_chunks()
        .0
        .iter()
        .map(|[a, b]| a << 4 | b)
        .collect();
    let data = unit(&data, &[], &[(0, start(area(0, 339, 0, 0), 0))]);
    let mut s = subtitles(SETTINGS, &[(0, 0, data)]);
    let p = draw(&mut s, 0);
    let expected: Vec<_> = [(RED, 3), (GREEN, 15), (BLUE, 63), (RED, 255), (GREEN, 4)]
        .iter()
        .flat_map(|&(c, n)| vec![c; n])
        .collect();
    assert_eq!(rgba(&p.images[0]), ([0, 0, 340, 1], &expected[..]));
}

/// DVD-D02. A fade, and one picture that other commands change.
#[test]
fn changes_over_time() {
    let faint = [
        &COLOURS[..],
        &[4, 0x33, 0x30],
        &area(0, 3, 0, 0),
        &fields(2),
        &[0],
    ]
    .concat();
    let steps = [
        (0, faint),
        (88, OPAQUE.to_vec()),
        (176, vec![3, 0x11, 0x10]),
        (264, vec![2]),
    ];
    let mut s = subtitles(SETTINGS, &[(0, 0, unit(&LINE, &[], &steps))]);
    let p = draw(&mut s, 0);
    assert_eq!(rgba(&p.images[0]).1[0], [51, 0, 0, 51]);
    assert!(p.images[0].forced, "DVD-D09");
    assert_eq!(
        rgba(&draw(&mut s, 1500).images[0]).1,
        [RED, GREEN, GREEN, BLUE]
    );
    assert_eq!(rgba(&draw(&mut s, 2500).images[0]).1, [RED; 4]);
    assert!(draw(&mut s, 3100).images.is_empty());
}

/// DVD-D07. The container can end a subtitle, but not make it longer.
#[test]
fn ends_with_the_packet() {
    let open = unit(&LINE, &[], &[(0, start(area(0, 3, 0, 0), 2))]);
    let long = unit(
        &LINE,
        &[],
        &[(0, start(area(0, 3, 0, 0), 2)), (880, vec![2])],
    );
    let short = unit(
        &LINE,
        &[],
        &[(0, start(area(0, 3, 0, 0), 2)), (88, vec![2])],
    );
    let packets = [
        (0, 2000, long),
        (20_000, 5000, short),
        (40_000, 0, open.clone()),
        (900_000, 3000, open),
    ];
    let mut s = subtitles(SETTINGS, &packets);
    let mut shown = |ms| !draw(&mut s, ms).images.is_empty();
    assert!(shown(1999) && !shown(2000));
    assert!(shown(21_000) && !shown(21_002));
    assert!(shown(40_000) && shown(899_999));
    assert!(shown(902_999) && !shown(903_000));
}

/// DVD-D08.
#[test]
fn joins_split_packets() {
    let whole = unit(&LINE, &[], &[(0, start(area(0, 3, 0, 0), 2))]);
    let (a, b) = whole.split_at(9);
    let packets = [
        (0, 0, a.to_vec()),
        (17, 0, b.to_vec()),
        // The second half never comes.
        (5000, 0, a.to_vec()),
        (6000, 0, whole.clone()),
        (7000, 0, a.to_vec()),
        (9000, 0, b.to_vec()),
    ];
    let mut s = subtitles(SETTINGS, &packets);
    assert!(draw(&mut s, 0).images.is_empty());
    assert_eq!(draw(&mut s, 17).images.len(), 1);
    assert!(draw(&mut s, 5000).images.is_empty());
    assert_eq!(draw(&mut s, 6000).images.len(), 1);
    assert!(draw(&mut s, 7000).images.is_empty());
    assert!(!draw(&mut s, 8999).changed);
    let _ = s.draw(9_000_000, (1, 1));
    assert!(draw(&mut s, 9001).images.is_empty());
}

/// DVD-D04. Without settings the letters are white with a black edge, and the size follows from the lines used.
#[test]
fn without_settings() {
    let low = unit(&LINE, &[], &[(0, start(area(0, 3, 440, 440), 2))]);
    let deep = unit(&LINE, &[], &[(0, start(area(0, 3, 500, 500), 2))]);
    let mut s = subtitles(
        "palette: 1, 2\nsize: 0x5",
        &[(0, 0, low.clone()), (1, 0, deep), (2, 0, low)],
    );
    let p = draw(&mut s, 0);
    assert_eq!(p.canvas, (720, 480));
    let grey = [128, 128, 128, 255];
    let white = [255; 4];
    assert_eq!(
        rgba(&p.images[0]).1,
        [white, [0, 0, 0, 255], [0, 0, 0, 255], grey]
    );
    assert_eq!(draw(&mut s, 1).canvas, (720, 576));
    assert_eq!(draw(&mut s, 2).canvas, (720, 576));
}

/// DVD-D05. Commands that aren't applied are skipped, transparent pictures aren't images.
#[test]
fn skips() {
    let change = vec![7, 0, 6, 0x0f, 0xff, 0xff, 0xff];
    let skipping = [change, start(area(0, 3, 0, 0), 2)].concat();
    let clear = [&start(area(0, 3, 0, 0), 2)[..], &[4, 0, 0]].concat();
    let hidden = start(area(0, 3, 0, 0), 2)[..18].to_vec();
    let packets = [skipping, clear, hidden].map(|c| unit(&LINE, &[], &[(0, c)]));
    let packets: Vec<_> = packets
        .into_iter()
        .zip(0..)
        .map(|(d, i)| (i, 0, d))
        .collect();
    let mut s = subtitles(SETTINGS, &packets);
    assert_eq!(draw(&mut s, 0).images.len(), 1);
    assert!(draw(&mut s, 1).images.is_empty());
    assert!(draw(&mut s, 2).images.is_empty(), "never started");
}

/// DVD-D06 and cut or senseless packets.
#[test]
fn damage() {
    let refused = |data: Vec<u8>| {
        let mut s = subtitles(SETTINGS, &[(0, 0, data)]);
        s.draw(0, (1, 1)).err() == Some(Error::Damaged)
    };
    let with = |a| unit(&LINE, &[], &[(0, start(a, 2))]);
    assert!(!refused(with(area(0, 3, 0, 0))));
    assert!(refused(with(area(0, 4095, 0, 4095))), "too large");
    assert!(refused(with(area(9, 3, 0, 0))), "inside out");
    assert!(
        refused(unit(&LINE, &[], &[(0, vec![1, 4, 0xff, 0xff])])),
        "no area"
    );
    assert!(refused(vec![]) && refused(vec![0]) && refused(vec![0, 2]));
    assert!(refused(vec![0, 4, 0, 90]), "control sequences past the end");
    // Data past the end of the packet is transparent.
    let mut beyond = with(area(0, 3, 0, 0));
    let at = beyond.len() - 6;
    beyond[at..at + 4].fill(0xff);
    let mut s = subtitles(SETTINGS, &[(0, 0, beyond)]);
    assert!(draw(&mut s, 0).images.is_empty());
}

#[test]
fn forced_with_start_and_stop_at_zero() {
    // Forced (0) followed by normal start (1) in the same block must stay forced.
    let forced_and_start = [
        &COLOURS[..],
        &OPAQUE,
        &area(0, 3, 0, 0),
        &fields(2),
        &[0, 1],
    ]
    .concat();
    let mut s = subtitles(
        SETTINGS,
        &[(0, 0, unit(&LINE, &[], &[(0, forced_and_start)]))],
    );
    let p = draw(&mut s, 0);
    assert_eq!(p.images.len(), 1);
    assert!(p.images[0].forced);

    // Stop command (2) at delay 0 ms is ignored so the subtitle stays visible.
    let data = unit(&LINE, &[], &[(0, start(area(0, 3, 0, 0), 2)), (0, vec![2])]);
    let mut s = subtitles(SETTINGS, &[(0, 0, data)]);
    assert_eq!(draw(&mut s, 0).images.len(), 1);
    assert_eq!(draw(&mut s, 1000).images.len(), 1);
}

#[test]
fn chg_colcon_karaoke_wipe() {
    // 4 pixels on line 0: all colour index 1 (default = RED).
    // Step 0: default RED across cols 100..=103.
    // Step 1 (delay 88 -> ~1 s): CHG_COLCON overrides cols >= 102 on line 0 to colour 2 (GREEN).
    let four_idx1 = [0b0001_0001, 0b0000_0000]; // run of 4 pixels of colour 1 (0b0100_01 = 0x11 -> wait: 1 nibble 4<<2|1 = 17 -> 2 nibbles: 0x1, 0x1)
    let mut colcon = vec![
        7, 0, 16, // cmd 7, size 16 (2 size + 4 ln_ctli + 6 px_ctli + 4 sentinel)
        0x00, 0x00, // start_line = 0
        0x10, 0x00, // count = 1, end_line = 0
        0x00, 102, // start_col = 102
        0x32, 0x20, // colours: index 1 -> palette 2 (GREEN)
        0xff, 0xf0, // alphas: opaque
        0, 0, 0, 0, // terminator
    ];
    let data = unit(
        &four_idx1,
        &[],
        &[
            (0, start(area(100, 103, 0, 0), 2)),
            (88, colcon.split_off(0)),
        ],
    );
    let mut s = subtitles(SETTINGS, &[(0, 0, data)]);
    assert_eq!(rgba(&draw(&mut s, 0).images[0]).1, [RED, RED, RED, RED]);
    assert_eq!(
        rgba(&draw(&mut s, 1500).images[0]).1,
        [RED, RED, GREEN, GREEN]
    );
}

/// IMG-D07. A fade goes back with the clock.
#[test]
fn steps_go_back() {
    let steps = [
        (0, start(area(0, 3, 0, 0), 2)),
        (88, vec![3, 0x11, 0x10]),
        (176, vec![2]),
    ];
    let mut s = subtitles(SETTINGS, &[(0, 0, unit(&LINE, &[], &steps))]);
    assert_eq!(rgba(&draw(&mut s, 1500).images[0]).1, [RED; 4]);
    let p = draw(&mut s, 900);
    assert_eq!(rgba(&p.images[0]).1, [RED, GREEN, GREEN, BLUE]);
    assert!(draw(&mut s, 2100).images.is_empty());
    assert_eq!(rgba(&draw(&mut s, 1500).images[0]).1, [RED; 4]);
    assert!(!draw(&mut s, 1400).changed);
}
