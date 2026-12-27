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
        worst = worst.max((samples[i * samples.len() / 768] - f32::from_le_bytes(bytes)).abs());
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
