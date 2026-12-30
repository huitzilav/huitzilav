// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::Subtitles;
use huitzil_core::{CodecConfig, CodecId, Packet, PacketBuf, Rational, Track, TrackKind};

fn decoder(settings: &[u8]) -> Subtitles {
    Subtitles::new(&Track {
        block_addition_mappings: vec![],
        id: 0,
        kind: TrackKind::Subtitle,
        time_base: Rational::new(1, 1_000_000),
        codec: CodecConfig {
            codec: CodecId::DvbSubtitle,
            extradata: settings.to_vec(),
            video: None,
            audio: None,
            nal_format: None,
        },
        language: None,
        default: true,
        duration: None,
        name: None,
        forced: false,
        hearing_impaired: false,
        visual_impaired: false,
        original: false,
        commentary: false,
        codec_delay_ns: None,
        seek_preroll_ns: None,
    })
    .unwrap()
}

fn push(sub: &mut Subtitles, time: i64, data: Vec<u8>) {
    sub.push(&Packet {
        side_data: vec![],
        track_id: 0,
        pts: Some(time),
        dts: None,
        duration: 0,
        keyframe: true,
        pos: 0,
        data: PacketBuf::from_vec(data),
        trim_start_samples: 0,
        trim_end_samples: 0,
    })
    .unwrap();
}

fn segment(kind: u8, page: u8, body: &[u8]) -> Vec<u8> {
    let mut data = vec![15, kind, 0, page];
    data.extend((body.len() as u16).to_be_bytes());
    data.extend(body);
    data
}

fn page(timeout: u8, state: u8) -> Vec<u8> {
    segment(16, 1, &[timeout, state << 2, 3, 0, 0, 5, 0, 6])
}

fn region(depth: u8, fill: bool) -> Vec<u8> {
    segment(
        17,
        1,
        &[
            3,
            u8::from(fill) << 3,
            0,
            4,
            0,
            2,
            depth << 2,
            7,
            16,
            0x14,
            0,
            9,
            0,
            0,
            0,
            0,
        ],
    )
}

fn bitmap(top: &[u8], bottom: &[u8], holes: bool) -> Vec<u8> {
    let mut body = vec![
        0,
        9,
        u8::from(holes) << 1,
        0,
        top.len() as u8,
        0,
        bottom.len() as u8,
    ];
    body.extend(top);
    body.extend(bottom);
    segment(19, 2, &body)
}

fn pixels(image: &Image) -> &[u8] {
    let Pixels::Rgba(p) = &image.pixels else {
        panic!()
    };
    p
}

#[test]
fn pages_and_packets() {
    let mut sub = decoder(&[0, 1, 0, 2, 16]);
    let dds = segment(20, 1, &[8, 7, 127, 4, 55, 0, 10, 2, 255, 0, 20, 1, 255]);
    push(
        &mut sub,
        0,
        [vec![32, 0], dds, page(5, 2), region(1, true), vec![255]].concat(),
    );
    let mut other = bitmap(&[16, 0x40, 240], &[], false);
    other[3] = 3;
    push(
        &mut sub,
        0,
        [
            other,
            bitmap(&[16, 0xc0, 240], &[], false),
            segment(18, 2, &[7, 0, 3, 129, 16, 128, 128, 0]),
            segment(16, 2, &[0, 8]),
            segment(128, 2, &[]),
        ]
        .concat(),
    );
    let pic = sub.draw(0, (0, 0)).unwrap();
    assert_eq!(pic.canvas, (1920, 1080));
    let image = &pic.images[0];
    assert_eq!((image.x, image.y), (15, 26));
    assert_eq!(&pixels(image)[..4], &[0, 0, 0, 255]);
    sub.reset();
    push(&mut sub, 1, page(2, 0));
    let pic = sub.draw(1, (0, 0)).unwrap();
    // Display definition survives reset until the next entry point (state 1 or 2).
    assert_eq!(pic.canvas, (1920, 1080));
    assert!(pic.images.is_empty());
}

#[test]
fn cumulative_regions() {
    let mut sub = decoder(&[]);
    push(
        &mut sub,
        0,
        [
            segment(16, 1, &[5, 8]),
            region(1, true),
            bitmap(&[16, 0x80, 240], &[], false),
        ]
        .concat(),
    );
    assert!(sub.draw(0, (0, 0)).unwrap().images.is_empty());
    push(
        &mut sub,
        1,
        [
            page(5, 1),
            region(1, false),
            bitmap(&[16, 0x70, 0], &[], true),
        ]
        .concat(),
    );
    let pic = sub.draw(1, (0, 0)).unwrap();
    assert_eq!(
        &pixels(&pic.images[0])[..12],
        &[0, 0, 0, 255, 128, 128, 128, 255, 255, 255, 255, 255]
    );
    push(&mut sub, 2, region(1, true));
    assert_eq!(pixels(&sub.draw(2, (0, 0)).unwrap().images[0]), [255; 32]);
    push(&mut sub, 3, page(5, 2));
    assert!(sub.draw(3, (0, 0)).unwrap().images.is_empty());
}

#[test]
fn timeout_and_refresh() {
    let mut sub = decoder(&[]);
    push(&mut sub, 5, [page(1, 2), region(1, true)].concat());
    assert_eq!(sub.draw(5, (0, 0)).unwrap().images.len(), 1);
    assert_eq!(sub.next_change(), Some(1_000_005));
    push(&mut sub, 10, region(1, false));
    assert_eq!(sub.draw(1_000_009, (0, 0)).unwrap().images.len(), 1);
    assert!(sub.draw(1_000_010, (0, 0)).unwrap().images.is_empty());
    assert_eq!(sub.next_change(), None);
    push(&mut sub, 2_000_000, page(0, 0));
    assert!(sub.draw(2_000_000, (0, 0)).unwrap().images.is_empty());
    push(&mut sub, 3_000_000, page(1, 0));
    assert_eq!(sub.draw(3_000_000, (0, 0)).unwrap().images.len(), 1);
}

#[test]
fn default_and_defined_colours() {
    assert_eq!(DEFAULT.colours(2)[3], [128, 128, 128, 255]);
    assert_eq!(DEFAULT.colours(4)[10], [0, 128, 0, 255]);
    assert_eq!(DEFAULT.colours(8)[1], [64, 0, 0, 64]);
    assert_eq!(DEFAULT.colours(8)[0x77], [255; 4]);
    assert_eq!(DEFAULT.colours(8)[0x88], [0, 0, 0, 255]);
    let mut sub = decoder(&[]);
    let clut = segment(
        18,
        1,
        &[
            7, 0, 1, 65, 0, 128, 128, 0, 2, 64, 0xea, 0x22, 3, 65, 235, 128, 128, 255,
        ],
    );
    push(
        &mut sub,
        0,
        [
            page(5, 2),
            region(2, true),
            clut,
            bitmap(&[17, 0x12, 0x34, 0], &[], false),
        ]
        .concat(),
    );
    let pic = sub.draw(0, (0, 0)).unwrap();
    let row = &pixels(&pic.images[0])[..16];
    assert_eq!(
        row,
        &[0, 0, 0, 0, 126, 126, 126, 128, 1, 1, 1, 1, 0, 0, 255, 255]
    );
}

#[test]
fn fields_and_maps() {
    let mut sub = decoder(&[]);
    let top = [0x21, 0, 1, 0x77, 0x88, 16, 0x60, 0, 18, 0x88, 0, 0, 240];
    let mut bottom = vec![0x22];
    bottom.extend([0x77; 16]);
    bottom.extend([17, 0x12, 0, 16, 0x60, 0, 240]);
    push(
        &mut sub,
        0,
        [page(5, 2), region(3, true), bitmap(&top, &bottom, true)].concat(),
    );
    let pic = sub.draw(0, (0, 0)).unwrap();
    let p = pixels(&pic.images[0]);
    assert_eq!(
        &p[..12],
        &[170, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255]
    );
    assert_eq!(&p[16..28], &[255; 12]);
    assert_eq!(&p[28..], &[0, 0, 0, 255]);
    push(
        &mut sub,
        1,
        [
            page(5, 2),
            region(2, true),
            bitmap(&[32, 0x02, 0x47, 16, 0x60, 0], &[], false),
        ]
        .concat(),
    );
    let pic = sub.draw(1, (0, 0)).unwrap();
    let p = pixels(&pic.images[0]);
    assert_eq!(&p[..8], &[0, 255, 0, 255, 0, 0, 255, 255]);
    assert_eq!(&p[..16], &p[16..]);
}

#[test]
fn damage_and_limits() {
    let mut sub = decoder(&[]);
    for data in [
        vec![15],
        vec![0; MAX_PACKET + 1],
        segment(17, 1, &[0, 0, 255, 255, 255, 255, 4, 0, 0, 0]),
        [page(5, 2), region(1, true), bitmap(&[16, 0xff], &[], false)].concat(),
        segment(128, 1, &[]).repeat(MAX_SEGMENTS + 1),
    ] {
        push(&mut sub, 0, data);
        assert_eq!(sub.draw(0, (0, 0)), Err(Error::Damaged));
    }
    push(&mut sub, 1, [page(5, 2), region(1, true)].concat());
    assert_eq!(sub.draw(1, (0, 0)).unwrap().images.len(), 1);
}

#[test]
fn reuse_and_recolour() {
    let mut sub = decoder(&[]);
    push(&mut sub, 0, [page(5, 2), region(1, true)].concat());
    let old = sub.draw(0, (0, 0)).unwrap().images[0].clone();
    push(
        &mut sub,
        1,
        [
            page(5, 1),
            region(1, true),
            segment(18, 1, &[7, 0, 2, 129, 16, 128, 128, 0]),
        ]
        .concat(),
    );
    let pic = sub.draw(1, (0, 0)).unwrap();
    assert!(!pic.changed);
    assert_eq!(pic.images[0].pixels, old.pixels);
    push(
        &mut sub,
        2,
        segment(18, 1, &[7, 0, 1, 129, 16, 128, 128, 0]),
    );
    let pic = sub.draw(2, (0, 0)).unwrap();
    assert!(pic.changed);
    assert_ne!(pic.images[0].pixels, old.pixels);
    assert_eq!(&pixels(&pic.images[0])[..4], &[0, 0, 0, 255]);
}

#[test]
fn page_order_and_unsupported_segments() {
    let mut sub = decoder(&[0, 1, 0, 2]);
    let both = segment(16, 1, &[5, 8, 4, 0, 0, 2, 0, 4, 3, 0, 0, 3, 0, 8]);
    let text = segment(
        17,
        1,
        &[4, 8, 0, 2, 0, 2, 4, 0, 0, 8, 0, 1, 64, 0, 0, 0, 1, 2],
    );
    push(
        &mut sub,
        0,
        [
            both,
            region(1, true),
            text,
            segment(19, 1, &[0, 1, 4]),
            segment(19, 1, &[0, 9, 8]),
            segment(21, 1, &[]),
            segment(22, 1, &[]),
            segment(128, 2, &[]),
        ]
        .concat(),
    );
    let pic = sub.draw(0, (0, 0)).unwrap();
    assert_eq!(pic.images.len(), 2);
    assert_eq!((pic.images[0].x, pic.images[1].x), (2, 3));
    assert_eq!(&pixels(&pic.images[0])[..4], &[0, 0, 0, 255]);
    assert_eq!(&pixels(&pic.images[1])[..4], &[255; 4]);
}

#[test]
fn long_runs_clip_to_rows() {
    let mut sub = decoder(&[]);
    for (depth, field) in [
        (1, vec![16, 0x0f, 0xff, 0, 240]),
        (2, vec![17, 0x0f, 0xff, 0x70, 0, 240]),
        (3, vec![18, 0, 0xff, 0x77, 0, 0, 240]),
    ] {
        push(
            &mut sub,
            0,
            [page(5, 2), region(depth, true), bitmap(&field, &[], false)].concat(),
        );
        let pic = sub.draw(0, (0, 0)).unwrap();
        let colour = if depth == 1 {
            [128, 128, 128, 255]
        } else {
            [255; 4]
        };
        assert_eq!(pixels(&pic.images[0]), colour.repeat(8));
    }
}

#[test]
fn clut_and_display_survive_reset_until_entry_point() {
    let mut sub = decoder(&[]);
    // Display definition: 1920x1080 (stored as w-1, h-1), no window offset.
    let dds = segment(20, 1, &[0, 0x07, 0x7f, 0x04, 0x37]);
    // CLUT 7: index 1 (2-bit flag 0x80 | full-range 0x01) -> black (Y=16, Cr=128, Cb=128, T=0).
    let clut = segment(18, 1, &[7, 0, 1, 0x81, 16, 128, 128, 0]);
    push(
        &mut sub,
        0,
        [dds, page(5, 2), clut, region(1, true)].concat(),
    );
    let pic = sub.draw(0, (0, 0)).unwrap();
    assert_eq!(pic.canvas, (1920, 1080));
    assert_eq!(&pixels(&pic.images[0])[..4], &[0, 0, 0, 255]);

    // Seek/reset: landing between entry points (state = 0, no DDS, no CLUT).
    sub.reset();
    push(&mut sub, 10_000_000, [page(5, 0), region(1, true)].concat());
    let pic = sub.draw(10_000_000, (0, 0)).unwrap();
    assert_eq!(pic.canvas, (1920, 1080));
    assert_eq!(&pixels(&pic.images[0])[..4], &[0, 0, 0, 255]);

    // Next entry point (state = 2, no DDS, no CLUT) drops pre-seek state and reverts to defaults.
    push(&mut sub, 20_000_000, [page(5, 2), region(1, true)].concat());
    let pic = sub.draw(20_000_000, (0, 0)).unwrap();
    assert_eq!(pic.canvas, (720, 576));
    assert_eq!(&pixels(&pic.images[0])[..4], &[255, 255, 255, 255]);
}

#[test]
fn readable_fallback_before_entry_point() {
    let mut sub = decoder(&[]);
    // Fresh decoder (no entry point, no CLUT): 4-bit region with normal state = 0.
    // 4x2 region filled with index 1 (would be ETSI default green/red if default CLUT were used).
    push(&mut sub, 0, [page(5, 0), region(2, true)].concat());
    let pic = sub.draw(0, (0, 0)).unwrap();
    // Single non-zero index becomes white text (never ETSI default red/green).
    assert_eq!(&pixels(&pic.images[0])[..4], &[255, 255, 255, 255]);
}

#[test]
fn tolerates_minor_damage_and_wide_region() {
    // Trailing zero bytes after END segment are ignored as padding.
    let mut sub = decoder(&[]);
    push(
        &mut sub,
        0,
        [
            page(5, 2),
            region(1, true),
            segment(128, 1, &[]),
            vec![0, 0, 0],
        ]
        .concat(),
    );
    assert_eq!(sub.draw(0, (0, 0)).unwrap().images.len(), 1);

    // DVB-D08. A region wider than 720 without a display definition selects a larger canvas.
    let mut sub = decoder(&[]);
    let wide = segment(
        17,
        1,
        &[
            3,
            8,
            0x05,
            0x00,
            0,
            2,
            1 << 2,
            7,
            16,
            0x14,
            0,
            9,
            0,
            0,
            0,
            0,
        ],
    );
    push(&mut sub, 0, [page(5, 2), wide].concat());
    let pic = sub.draw(0, (0, 0)).unwrap();
    assert_eq!(pic.images.len(), 1);
    assert_eq!(pic.canvas, (1920, 1080));

    // Truncated trailing CLUT entry keeps earlier valid entries; unknown pixel data byte is skipped.
    let mut sub = decoder(&[]);
    let cut_clut = segment(18, 1, &[7, 0, 1, 0x81, 16, 128, 128, 0, 2, 0x81, 16]);
    push(
        &mut sub,
        0,
        [
            page(5, 2),
            region(1, true),
            cut_clut,
            bitmap(&[0x30, 0x10, 0x40, 0xf0], &[], false),
        ]
        .concat(),
    );
    let pic = sub.draw(0, (0, 0)).unwrap();
    assert_eq!(pic.images.len(), 1);
    assert_eq!(&pixels(&pic.images[0])[..4], &[0, 0, 0, 255]);
}

/// DVB-D08. Without a display definition the size doesn't follow each page.
#[test]
fn canvas_without_a_display_definition() {
    let at = |x: u16| {
        let [a, b] = x.to_be_bytes();
        let page = segment(16, 1, &[5, 8, 3, 0, a, b, 0, 6]);
        [page, region(1, true)].concat()
    };
    let mut sub = decoder(&[]);
    for (i, (x, canvas)) in [
        (5, (720, 576)),
        (716, (720, 576)),
        (717, (1280, 720)),
        (5, (1280, 720)),
        (1500, (1920, 1080)),
        (717, (1920, 1080)),
    ]
    .into_iter()
    .enumerate()
    {
        push(&mut sub, i as i64, at(x));
        let pic = sub.draw(i as i64, (0, 0)).unwrap();
        assert_eq!((pic.canvas, pic.images[0].x), (canvas, x.into()));
    }
}

/// DVB-D09.
#[test]
fn rubbish_between_segments_is_damage() {
    let end = segment(128, 1, &[]);
    for (rubbish, damaged) in [
        (vec![], false),
        (vec![0; 9], false),
        (vec![255, 255], false),
        (vec![255, 7], true),
        (vec![7, 7], true),
        ([vec![0], region(1, true)].concat(), true),
    ] {
        let mut sub = decoder(&[]);
        push(&mut sub, 0, [page(5, 2), region(1, true)].concat());
        assert_eq!(sub.draw(0, (0, 0)).unwrap().images.len(), 1);
        push(&mut sub, 1, [region(1, false), rubbish.clone()].concat());
        assert_eq!(sub.draw(1, (0, 0)).is_err(), damaged, "{rubbish:?}");
        assert_eq!(sub.draw(2, (0, 0)).unwrap().images.is_empty(), damaged);
        // Behind the end marker nothing is missing.
        push(
            &mut sub,
            3,
            [page(5, 2), region(1, true), end.clone(), rubbish].concat(),
        );
        assert_eq!(sub.draw(3, (0, 0)).unwrap().images.len(), 1);
    }
}
