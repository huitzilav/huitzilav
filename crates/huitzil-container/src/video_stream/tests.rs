// SPDX-License-Identifier: MPL-2.0
use super::*;
fn pack(bits: &str) -> Vec<u8> {
    bits.as_bytes()
        .chunks(8)
        .map(|chunk| {
            chunk
                .iter()
                .enumerate()
                .fold(0, |v, (i, c)| v | ((c - b'0') << (7 - i)))
        })
        .collect()
}
#[test]
fn parameter_set_timing() {
    let clock = format!("{:032b}{:032b}", 1001, 24000);
    // Baseline, 1x1 macroblocks, progressive, no crop.
    let avc = pack(&format!(
        "01000010000000000001111011111011110100001{clock}1"
    ));
    let mut b = BitReader::new(&avc);
    assert_eq!(avc_sps(&mut b, &mut None), Some((16, 16)));
    assert_eq!(
        vui(&mut b, false, &mut Vui::default(), &[]),
        Some(Rational::new(12000, 1001))
    );
    // One HEVC layer, no reference pictures or scaling lists.
    let hevc = pack(&format!(
        "00000001{:096b}1101001001110111111111000010001000000001{clock}",
        0
    ));
    let mut b = BitReader::new(&hevc);
    assert_eq!(hevc_sps(&mut b), Some((1, 1)));
    assert_eq!(
        vui(&mut b, true, &mut Vui::default(), &[]),
        Some(Rational::new(24000, 1001))
    );
    let vps = pack(&format!(
        "{:012b}0001{:016b}{:096b}011100000011{clock}",
        0, 65535, 0
    ));
    assert_eq!(
        vps_rate(&mut BitReader::new(&vps)),
        Some(Rational::new(24000, 1001))
    );
    for n in 0..avc.len() - 1 {
        let mut b = BitReader::new(&avc[..n]);
        assert!(
            avc_sps(&mut b, &mut None)
                .and_then(|_| vui(&mut b, false, &mut Vui::default(), &[]))
                .is_none()
        );
    }
    for n in 0..hevc.len() {
        let mut b = BitReader::new(&hevc[..n]);
        assert!(
            hevc_sps(&mut b)
                .and_then(|_| vui(&mut b, true, &mut Vui::default(), &[]))
                .is_none()
        );
    }
    for n in 0..vps.len() {
        assert!(vps_rate(&mut BitReader::new(&vps[..n])).is_none());
    }
    assert_eq!(BitReader::new(&[0; 8]).ue(), None);
    assert_eq!(timing(&mut BitReader::new(&[128; 4]), false), None);
    assert_eq!(unescape(&[0, 0, 3, 1]), [0, 0, 1]);
}

#[test]
fn picture_fields() {
    assert_eq!(
        picture_timing(&[5, 1, 0, 1, 1, 0x30], 0),
        Some(FieldOrder::TopFirst)
    );
    assert_eq!(
        picture_timing(&[1, 2, 0, 0x40], 8),
        Some(FieldOrder::BottomFirst)
    );
    assert_eq!(picture_timing(&[1, 2, 0x30], 0), None);
    assert_eq!(picture_timing(&[255], 0), None);
    assert_eq!(pic_struct_delay(&mut BitReader::new(&[0x20])), Some(0));
    assert_eq!(pic_struct_delay(&mut BitReader::new(&[0])), None);
    let mut info = Vui::default();
    vui(&mut BitReader::new(&[0x82, 0]), true, &mut info, &[]);
    assert_eq!(info.order, Some(FieldOrder::Interlaced));
}

fn avc(flags: &str) -> Vec<u8> {
    pack(&format!(
        "01100111{}{}",
        "010000100000000000011110111110111101", flags
    ))
}

fn parse_avc(flags: &str) -> VideoParams {
    parse_sps(false, &avc(flags), &[], |_| None).unwrap()
}

#[test]
fn vui_fields() {
    for (id, (n, d)) in SAR.iter().enumerate() {
        let video = parse_avc(&format!("1{:08b}0000", id + 1));
        assert_eq!(video.sample_aspect_ratio, Some(Rational::new(*n, *d)));
        assert_eq!(video.color, None);
    }
    for id in [0, 17, 254] {
        assert_eq!(
            parse_avc(&format!("1{id:08b}0000")).sample_aspect_ratio,
            None
        );
    }
    for (w, h, expected) in [
        (0, 1, None),
        (1, 0, None),
        (8, 6, Some(Rational::new(4, 3))),
    ] {
        let v = parse_avc(&format!("111111111{w:016b}{h:016b}111101101110"));
        assert_eq!(v.sample_aspect_ratio, expected);
        assert_eq!(
            v.color,
            Some(ColorInfo {
                primaries: 2,
                transfer: 2,
                matrix: 2,
                full_range: Some(true)
            })
        );
    }
    // Force 00 00 03 00 inside the colour description.
    let mut escaped = avc("0011010100000000000000000000000000");
    let pos = escaped.windows(3).position(|w| w == [0, 0, 0]).unwrap();
    escaped.insert(pos + 2, 3);
    let video = parse_sps(false, &escaped, &[], |_| None).unwrap();
    assert_eq!(video.color.unwrap().matrix, 0);
    // HEVC with chroma locations, field sequence and default display window.
    let flags = pack("10001110101111100000000");
    let mut info = Vui::default();
    vui(&mut BitReader::new(&flags), true, &mut info, &[]);
    assert_eq!(info.order, Some(FieldOrder::Interlaced));
    let sps = avc("0011010100001001000100000000100100");
    for n in 0..=sps.len() {
        let v = parse_sps(false, &sps[..n], &[], |_| None);
        if n >= 6 {
            let v = v.unwrap();
            assert_eq!((v.width, v.height), (16, 16));
            if n >= 7 {
                assert_eq!(v.color.unwrap().full_range, Some(false));
            }
            if n >= 8 {
                assert_eq!(v.color.unwrap().primaries, 9);
            }
            if n >= 9 {
                assert_eq!(v.color.unwrap().transfer, 16);
            }
            if n >= 10 {
                assert_eq!(v.color.unwrap().matrix, 9);
            }
        }
    }
}

fn sei(hevc: bool) -> Vec<u8> {
    let mut nal = if hevc { vec![78, 1] } else { vec![6] };
    nal.extend([5, 1, 7, 144, 4, 3, 232, 1, 144, 137, 24]);
    nal.extend(1..=16);
    nal.extend([0, 0, 3, 1, 0, 0, 3, 0, 0, 50, 128]);
    nal
}

#[test]
fn prefix_messages() {
    for hevc in [false, true] {
        let nal = sei(hevc);
        for n in 0..=nal.len() {
            let mut video = parse_avc("00000");
            hdr::prefix(&mut video, hevc, &nal[..n]);
            assert_eq!(
                video.content_light.map(|l| l.max_cll),
                (n >= 10 + usize::from(hevc)).then_some(1000)
            );
            assert_eq!(video.mastering_display.is_some(), n >= nal.len() - 1);
            if let Some(m) = video.mastering_display {
                assert_eq!(m.primaries_xy[0], (258, 772));
                assert_eq!((m.max_luminance, m.min_luminance), (256, 50));
            }
        }
    }
}

#[cfg(any(feature = "matroska", feature = "isobmff"))]
#[test]
fn configuration_records() {
    use huitzil_core::CodecId;
    let sps = avc("100000001010000100001001000100000000100100");
    let mut avcc = vec![1, 66, 0, 30, 255, 225, 0, sps.len() as u8];
    avcc.extend(sps);
    let mut v = parse_avc("00000");
    v.width = 64;
    v.field_order = Some(FieldOrder::TopFirst);
    v.sample_aspect_ratio = Some(Rational::new(4, 3));
    v.color = Some(ColorInfo {
        primaries: 1,
        transfer: 2,
        matrix: 2,
        full_range: Some(true),
    });
    v.dolby_vision_config = Some(vec![5]);
    fill_config(&mut v, CodecId::H264, &avcc);
    assert_eq!(
        v.color,
        Some(ColorInfo {
            primaries: 1,
            transfer: 16,
            matrix: 9,
            full_range: Some(true)
        })
    );
    assert_eq!(v.width, 64);
    assert_eq!(v.field_order, Some(FieldOrder::TopFirst));
    assert_eq!(v.sample_aspect_ratio, Some(Rational::new(4, 3)));
    assert_eq!(v.dolby_vision_config, Some(vec![5]));
    let mut hvcc = vec![0; 23];
    hvcc[0] = 1;
    hvcc[22] = 4;
    let sps = pack(&format!(
        "00000001{:096b}1101001001110111111111000010001000000000",
        0
    ));
    let vps = pack(&format!(
        "{:012b}0001{:016b}{:096b}011100000011{:032b}{:032b}",
        0, 65535, 0, 1, 25
    ));
    for (kind, body) in [
        (33, sps),
        (34, vec![]),
        (32, vps),
        (39, sei(true)[2..].to_vec()),
    ] {
        hvcc.extend([kind, 0, 1, 0, body.len() as u8 + 2, kind << 1, 1]);
        hvcc.extend(body);
    }
    for n in 0..=hvcc.len() {
        let mut v = parse_avc("00000");
        fill_config(&mut v, CodecId::Hevc, &hvcc[..n]);
        assert_eq!(v.mastering_display.is_some(), n == hvcc.len());
    }
    let mut v = parse_avc("00000");
    hvcc[22] = 255;
    fill_config(&mut v, CodecId::Hevc, &hvcc);
    assert_eq!(v.frame_rate, Some(Rational::new(25, 1)));
    v.content_light.as_mut().unwrap().max_cll = 42;
    v.frame_rate = Some(Rational::new(24, 1));
    fill_config(&mut v, CodecId::Hevc, &hvcc);
    assert_eq!(v.content_light.unwrap().max_cll, 42);
    assert_eq!(v.frame_rate, Some(Rational::new(24, 1)));
    for i in 24..=27 {
        let mut bad = hvcc.clone();
        bad[i] = 255;
        let mut v = parse_avc("00000");
        fill_config(&mut v, CodecId::Hevc, &bad);
        assert_eq!(v.mastering_display, None);
    }
}

#[cfg(feature = "isobmff")]
#[test]
fn keyframe_stops_at_slice() {
    use huitzil_core::{CodecConfig, CodecId, NalFormat};
    for hevc in [false, true] {
        let mut codec = CodecConfig {
            codec: if hevc { CodecId::Hevc } else { CodecId::H264 },
            extradata: vec![],
            video: Some(parse_avc("00000")),
            audio: None,
            nal_format: Some(NalFormat::LengthPrefixed(1)),
        };
        let nal = sei(hevc);
        let mut packet = vec![2, if hevc { 38 } else { 5 }, 1, nal.len() as u8];
        packet.extend(nal);
        fill_keyframe_hdr(&mut codec, &packet);
        assert_eq!(codec.video.as_ref().unwrap().content_light, None);
        fill_keyframe_hdr(&mut codec, &packet[3..]);
        assert_eq!(codec.video.unwrap().content_light.unwrap().max_fall, 400);
    }
}

#[cfg(feature = "isobmff")]
#[test]
fn keyframe_hdr_sps() {
    use huitzil_core::{CodecConfig, CodecId, NalFormat};
    let mut v = parse_avc("00000");
    v.dolby_vision_config = Some(vec![1, 0, 16, 53, 64]);
    v.color = Some(ColorInfo {
        primaries: 1,
        transfer: 2,
        matrix: 2,
        full_range: None,
    });
    let mut codec = CodecConfig {
        codec: CodecId::H264,
        video: Some(v),
        extradata: vec![],
        audio: None,
        nal_format: Some(NalFormat::LengthPrefixed(4)),
    };
    let sps = avc("100000001010000100001001000100000000100100");
    let packet = [&(sps.len() as u32).to_be_bytes()[..], &sps].concat();
    for len in 0..packet.len() {
        fill_keyframe_hdr(&mut codec, &packet[..len]);
        assert_eq!(codec.video.as_ref().unwrap().color.unwrap().transfer, 2);
    }
    fill_keyframe_hdr(&mut codec, &[255; 4]);
    fill_keyframe_hdr(&mut codec, &packet);
    let video = codec.video.unwrap();
    assert_eq!(video.dolby_vision_config, Some(vec![1, 0, 16, 53, 64]));
    assert_eq!(
        video.color,
        Some(ColorInfo {
            primaries: 1,
            transfer: 16,
            matrix: 9,
            full_range: Some(false)
        })
    );
}
