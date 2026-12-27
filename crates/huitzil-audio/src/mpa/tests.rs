// SPDX-License-Identifier: MPL-2.0
use super::*;

// crc is the first 12 frames of minimp3's l1-fl3.bit (CC0).
// ffmpeg -f lavfi -i SOURCE -t 0.42 -c:a ENCODER -b:a RATE
// tones: aevalsrc=0.5*sin(440*2*PI*t)|0.4*sin(673*2*PI*t):s=48000, mp2 192k
// noise: anoisesrc=seed=123:r=24000, libtwolame 64k
// References: ffmpeg -c:a mpNfloat -i FILE -f f32le - . Store the length,
// sum of squares and 768 evenly spaced samples, all little endian.
macro_rules! check {
    ($name:literal,$limit:expr) => {{
        let data = include_bytes!(concat!("../../tests/fixtures/mpa/", $name));
        let reference = include_bytes!(concat!("../../tests/fixtures/mpa/", $name, ".ref"));
        compare(data, reference, $limit);
    }};
}
fn compare(mut data: &[u8], reference: &[u8], limit: f32) {
    let channels = Header::parse(data).unwrap().channels;
    let mut decoder = Frames::default();
    let mut whole = vec![];
    decoder.decode(data, &mut whole).unwrap();
    decoder.reset();
    let mut out = vec![];
    let mut samples = vec![];
    while !data.is_empty() {
        let h = Header::parse(data).unwrap();
        let packet = &data[..h.len];
        assert_eq!(decoder.decode(packet, &mut out), Ok(h.format()));
        assert_eq!(out.len(), h.channels * h.samples);
        samples.extend_from_slice(&out);
        data = &data[h.len..];
    }
    assert_eq!(samples, whole);
    assert_eq!(
        samples.len(),
        u32::from_le_bytes(reference[..4].try_into().unwrap()) as usize
    );
    let expected = f64::from_le_bytes(reference[4..12].try_into().unwrap());
    let energy = samples.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
    let mut worst = 0f32;
    for (i, &bytes) in reference[12..].as_chunks::<4>().0.iter().enumerate() {
        worst = worst.max(
            (samples[(i / channels) * (samples.len() / channels) / (768 / channels) * channels
                + i % channels]
                - f32::from_le_bytes(bytes))
            .abs(),
        );
    }
    assert!(worst <= limit, "max {worst}, energy {energy} vs {expected}");
    assert!((energy - expected).abs() < expected.max(1.) * 1e-5);
}
#[test]
fn layers_one_two() {
    check!("crc.mp1", 3.3e-5);
    check!("tones.mp2", 3.3e-5);
    check!("noise.mp2", 3.3e-5);
}
// libmp3lame, -write_xing 0 -id3v2_version 0, same duration as above.
// joint and low use the two tones at 44100 (-q:a 3) and 22050 Hz (64k).
// burst: 997 Hz, amplitude 0.9 between 0.10 and 0.16 s, otherwise silent, 8000 Hz, 24k.
#[test]
fn layer_three() {
    check!("joint.mp3", 1e-5);
    check!("low.mp3", 1e-5);
    check!("burst.mp3", 1e-5);
    // First 24 frames of minimp3 vectors l3-test45.bit and l3-test46.bit (CC0).
    // Same reference layout, from minimp3 with MINIMP3_FLOAT_OUTPUT and MINIMP3_NO_SIMD.
    check!("intensity.mp3", 1e-5);
    check!("both.mp3", 1e-5);
    // Full minimp3 l3-si_block.bit (CC0), including mixed stop windows.
    check!("mixed.mp3", 1e-5);
}

fn packets(mut data: &[u8]) -> Vec<&[u8]> {
    let mut result = vec![];
    while !data.is_empty() {
        let h = Header::parse(data).unwrap();
        result.push(&data[..h.len]);
        data = &data[h.len..];
    }
    result
}

#[test]
fn framing() {
    let data = include_bytes!("../../tests/fixtures/mpa/tones.mp2");
    let mut decoder = Frames::default();
    let mut expected = vec![];
    let mut out = vec![];
    decoder.decode(data, &mut expected).unwrap();
    decoder.reset();
    let mut prefixed = vec![1, 255, 251, 144, 0, 1, 2, 3];
    prefixed.extend_from_slice(data);
    decoder.decode(&prefixed, &mut out).unwrap();
    assert_eq!(out, expected);
    decoder.reset();
    let mut free = b"junk".to_vec();
    for frame in packets(data) {
        let start = free.len();
        free.extend_from_slice(frame);
        free[start + 2] &= 15;
    }
    assert_eq!(
        decoder.decode(&free, &mut out),
        Ok(AudioFormat::new(48000, 2))
    );
    assert_eq!(out, expected);
    let mono = include_bytes!("../../tests/fixtures/mpa/noise.mp2");
    assert_eq!(
        decoder.decode(mono, &mut out),
        Ok(AudioFormat::new(24000, 1))
    );
    for bad in [&data[..3], &data[..80], &[255, 251, 252, 0], &[]] {
        assert_eq!(decoder.decode(bad, &mut out), Err(Error::Damaged));
        assert!(out.is_empty());
    }
}

fn recovery(data: &[u8]) {
    let frames = packets(data);
    let mut decoder = Frames::default();
    let mut clean = vec![];
    decoder.decode(data, &mut clean).unwrap();
    let stride = clean.len() / frames.len();
    for mutation in 0..5 {
        decoder.reset();
        let mut out = vec![];
        let mut last_difference = 0;
        for (i, frame) in frames.iter().enumerate() {
            let mut bytes = frame.to_vec();
            if i == 1 {
                let mid = bytes.len() / 2;
                match mutation {
                    0 => bytes[mid] ^= 0x81,
                    1 => bytes.truncate(mid),
                    2 => bytes[5..mid].fill(255),
                    3 => continue,
                    _ => decoder.reset(),
                }
            }
            match decoder.decode(&bytes, &mut out) {
                Ok(_) => assert!(out.iter().all(|x| x.is_finite())),
                Err(Error::Damaged) => assert!(out.is_empty()),
                Err(e) => panic!("{e}"),
            }
            if out != clean[i * stride..(i + 1) * stride] {
                last_difference = i
            }
        }
        assert!(
            last_difference <= 6 && last_difference + 1 < frames.len(),
            "mutation {mutation}, last difference at {last_difference}"
        );
    }
}
#[test]
fn damaged_mpeg() {
    for data in [
        &include_bytes!("../../tests/fixtures/mpa/crc.mp1")[..],
        include_bytes!("../../tests/fixtures/mpa/tones.mp2"),
        include_bytes!("../../tests/fixtures/mpa/noise.mp2"),
        include_bytes!("../../tests/fixtures/mpa/joint.mp3"),
        include_bytes!("../../tests/fixtures/mpa/low.mp3"),
        include_bytes!("../../tests/fixtures/mpa/burst.mp3"),
        include_bytes!("../../tests/fixtures/mpa/intensity.mp3"),
        include_bytes!("../../tests/fixtures/mpa/both.mp3"),
        include_bytes!("../../tests/fixtures/mpa/mixed.mp3"),
    ] {
        recovery(data)
    }
}
#[test]
fn reservoir() {
    let data = include_bytes!("../../tests/fixtures/mpa/joint.mp3");
    let frames = packets(data);
    let mut clean = vec![];
    let mut decoder = Frames::default();
    decoder.decode(data, &mut clean).unwrap();
    let mut out = vec![];
    for start in 1..frames.len() {
        decoder.reset();
        let mut last = None;
        for (i, frame) in frames.iter().enumerate().skip(start) {
            decoder.decode(frame, &mut out).unwrap();
            assert_eq!(out.len(), 2304);
            if i == start && (frame[4] != 0 || frame[5] & 128 != 0) {
                assert!(out.iter().all(|&v| v == 0.))
            }
            if out != clean[i * 2304..(i + 1) * 2304] {
                last = Some(i - start)
            }
        }
        assert!(last.is_none_or(|index| index < 5));
    }
}

// Byte ranges of the compressed packets in the two small container fixtures.
// tones.ts carries exactly the same bytes as tones.mp2, tested above.
#[test]
fn damaged_container_audio() {
    let mp4 = include_bytes!("../../tests/fixtures/mpa/tones.mp4");
    recovery(&mp4[44..44 + 12 * 576]);
    let mkv = include_bytes!("../../tests/fixtures/mpa/tones.mkv");
    let mut data = vec![];
    for start in (550..7198).step_by(391).chain([7591]) {
        data.extend_from_slice(&mkv[start..start + 384]);
    }
    recovery(&data);
}

#[test]
fn trailing_bytes() {
    let frames = packets(include_bytes!("../../tests/fixtures/mpa/joint.mp3"));
    let mut expected = vec![];
    let mut decoder = Frames::default();
    let format = decoder.decode(frames[0], &mut expected).unwrap();
    let mut broken = frames[1].to_vec();
    broken[4..36].fill(255);
    let mut out = vec![];
    for tail in [
        &b"TAG..."[..],
        &[0; 8],
        &frames[1][..20],
        &broken,
        include_bytes!("../../tests/fixtures/mpa/noise.mp2"),
    ] {
        decoder.reset();
        let packet = [frames[0], tail].concat();
        decoder
            .decode(&[&b"junk"[..], &packet].concat(), &mut out)
            .unwrap();
        assert_eq!(out, expected);
        decoder.reset();
        assert_eq!(decoder.decode(&packet, &mut out), Ok(format));
        assert_eq!(out, expected);
    }
    decoder.reset();
    decoder
        .decode(&[frames[0], &broken].concat(), &mut out)
        .unwrap();
    decoder.decode(frames[1], &mut out).unwrap();
    assert!(out.iter().all(|&v| v == 0.));
}

#[test]
fn packet_limit() {
    let frames = packets(include_bytes!("../../tests/fixtures/mpa/tones.mp2"));
    let mut decoder = Frames::default();
    let mut packet = frames[0].to_vec();
    packet.resize(65_536, 0);
    let mut out = vec![];
    decoder.decode(&packet, &mut out).unwrap();
    assert_eq!(out.len(), 2304);
    packet.push(0);
    assert_eq!(decoder.decode(&packet, &mut out), Err(Error::Damaged));
    assert!(out.is_empty());
    decoder.decode(frames[0], &mut out).unwrap();
}
