// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{AudioParams, CodecConfig, Rational, TrackKind};
use std::ops::Range;

struct BitWriter(Vec<u8>, usize);
impl BitWriter {
    fn new() -> Self {
        Self(Vec::new(), 0)
    }
    fn put(&mut self, n: usize, v: u64) {
        for bit in (0..n).rev() {
            if self.1 == 0 {
                self.0.push(0);
            }
            *self.0.last_mut().unwrap() |= (((v >> bit) & 1) as u8) << (7 - self.1);
            self.1 = (self.1 + 1) % 8;
        }
    }
    fn align(&mut self) {
        if self.1 != 0 {
            self.1 = 0;
        }
    }
    fn finish(self) -> Vec<u8> {
        self.0
    }
}

fn make_config(frame_length: u32, bit_depth: u8, channels: u8, sample_rate: u32) -> Vec<u8> {
    let mut cfg = Vec::with_capacity(24);
    cfg.extend_from_slice(&frame_length.to_be_bytes());
    cfg.push(0); // compatible_version
    cfg.push(bit_depth);
    cfg.push(40); // pb
    cfg.push(10); // mb
    cfg.push(14); // kb
    cfg.push(channels);
    cfg.extend_from_slice(&255u16.to_be_bytes()); // max_run
    cfg.extend_from_slice(&0u32.to_be_bytes()); // max_frame_bytes
    cfg.extend_from_slice(&0u32.to_be_bytes()); // avg_bit_rate
    cfg.extend_from_slice(&sample_rate.to_be_bytes());
    cfg
}

fn make_track(extradata: Vec<u8>, channels: u16, sample_rate: u32) -> Track {
    Track {
        id: 1,
        kind: TrackKind::Audio,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec: CodecId::Alac,
            extradata,
            audio: Some(AudioParams {
                profile: None,
                sample_rate,
                channels,
                bits_per_sample: None,
            }),
            video: None,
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
        block_addition_mappings: vec![],
    }
}

fn open_decoder(extradata: &[u8]) -> Box<dyn Decoder> {
    Alac.decoder(&make_track(extradata.to_vec(), 2, 48000))
        .unwrap()
}

fn fold_hash(samples: &[f32]) -> u64 {
    samples
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)))
}

// Fixtures in tests/fixtures/alac/ were generated with ffmpeg:
//   Tone:    ffmpeg -f lavfi -i aevalsrc=EXPR:s=48000:d=DUR:c=LAYOUT -c:a alac -sample_fmt FMT -fflags +bitexact FILE
//            EXPR joins 0.6*sin(2*PI*F*t) with | for F = 211 + 53*i, i in 0..N.
//            FMT is s16p (16-bit) or s32p (24-bit). DUR is 0.095 (4560 frames = 4096 + 464) or 0.025 (1200 frames).
//   Noise:   anoisesrc=d=0.025:r=48000:a=0.9:s=42 (mono 24-bit, escape) and two independent anoisesrc merged (stereo 16-bit, escape).
//   Silence: anullsrc=r=48000:cl=stereo:d=0.095.
// Expected hashes are the byte fold of `ffmpeg -i FILE -f f32le -`.
fn check_fixture(
    file: &[u8],
    channels: u16,
    frames: usize,
    extra: Range<usize>,
    packets: &[(usize, usize)],
    expected_hash: u64,
) {
    let mut dec = open_decoder(&file[extra]);
    let mut out = Vec::new();
    let mut pcm = Vec::new();
    let expected_format = AudioFormat {
        sample_rate: 48000,
        channels,
        layout: CHANNEL_LAYOUTS[usize::from(channels)],
    };
    for &(start, end) in packets {
        let pkt = &file[start..end];
        assert_eq!(dec.decode(pkt, &mut out), Ok(expected_format));
        pcm.extend_from_slice(&out);
        let ptr_cap = (out.as_ptr(), out.capacity());
        assert_eq!(dec.decode(pkt, &mut out), Ok(expected_format));
        assert_eq!((out.as_ptr(), out.capacity()), ptr_cap);
    }
    assert_eq!(pcm.len(), frames * usize::from(channels));
    assert_eq!(fold_hash(&pcm), expected_hash);
}

#[test]
fn tones() {
    type Case = (
        &'static [u8],
        u16,
        usize,
        Range<usize>,
        &'static [(usize, usize)],
        u64,
    );
    let cases: &[Case] = &[
        (
            include_bytes!("../../tests/fixtures/alac/1-16.mp4"),
            1,
            4560,
            2573..2609,
            &[(44, 1788), (1788, 2116)],
            16764716530659270797,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/1-24.mov"),
            1,
            4560,
            7183..7231,
            &[(36, 5861), (5861, 6658)],
            5802140549883059085,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/2-16.mkv"),
            2,
            4560,
            348..372,
            &[(483, 4664), (4674, 5353)],
            12899542106184633100,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/2-24.mp4"),
            2,
            4560,
            14516..14552,
            &[(44, 12447), (12447, 14059)],
            3529369024880099140,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/3-16.mov"),
            3,
            1200,
            2906..2954,
            &[(36, 2361)],
            9621857981563309480,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/3-24.mkv"),
            3,
            1200,
            348..372,
            &[(486, 6375)],
            8212465351903330545,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/4-16.mp4"),
            4,
            1200,
            3669..3705,
            &[(44, 3212)],
            3249032744928046430,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/4-24.mov"),
            4,
            1200,
            8509..8557,
            &[(36, 7964)],
            7835203992553477821,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/5-16.mkv"),
            5,
            1200,
            348..372,
            &[(486, 4452)],
            7979667057243636372,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/5-24.mp4"),
            5,
            1200,
            10400..10436,
            &[(44, 9943)],
            4110387367706480555,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/6-16.mov"),
            6,
            1200,
            5461..5509,
            &[(36, 4916)],
            6045387530272771179,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/6-24.mkv"),
            6,
            1200,
            348..372,
            &[(486, 12528)],
            16760516743192195420,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/7-16.mp4"),
            7,
            1200,
            6305..6341,
            &[(44, 5848)],
            820757644687281034,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/7-24.mov"),
            7,
            1200,
            14758..14806,
            &[(36, 14213)],
            4206529385546614514,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/8-16.mkv"),
            8,
            1200,
            348..372,
            &[(486, 7107)],
            7601827192349542618,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/8-24.mp4"),
            8,
            1200,
            16705..16741,
            &[(44, 16248)],
            2600512196750908677,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/noise-16.mp4"),
            2,
            1200,
            5309..5345,
            &[(44, 4852)],
            607370668641290152,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/noise-24.mov"),
            1,
            1200,
            4169..4217,
            &[(36, 3644)],
            11750824961861509125,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/silence-16.mkv"),
            2,
            4560,
            348..372,
            &[(481, 513), (521, 557)],
            0,
        ),
    ];

    for &(file, ch, frames, ref extra, pkts, hash) in cases {
        check_fixture(file, ch, frames, extra.clone(), pkts, hash);
    }
}

#[test]
fn channel_masks() {
    let expected = [0x4, 0x3, 0x7, 0x107, 0x37, 0x3f, 0x13f, 0xff];
    for (i, &mask) in expected.iter().enumerate() {
        let ch = (i + 1) as u8;
        let cfg = make_config(1, 16, ch, 48000);
        let mut dec = open_decoder(&cfg);
        // Uncompressed frame with `ch` SCE elements of 1 sample each.
        let mut w = BitWriter::new();
        for c in 0..ch {
            w.put(3, ID_SCE);
            w.put(4, u64::from(c));
            w.put(12, 0);
            w.put(4, 1); // escape=1, partial=0, shift=0
            w.put(16, 0);
        }
        w.put(3, ID_END);
        let mut out = Vec::new();
        let fmt = dec.decode(&w.finish(), &mut out).unwrap();
        assert_eq!(fmt.layout, mask);
        assert_eq!(fmt.channels, u16::from(ch));
        assert_eq!(out.len(), usize::from(ch));
    }
}

#[test]
fn settings_and_damage() {
    let bare = make_config(4096, 16, 2, 44100);
    assert!(Settings::parse(&bare).is_some());

    // Wrapped in `alac` atom + trailing `chan` box.
    let mut with_alac = Vec::new();
    with_alac.extend_from_slice(&36u32.to_be_bytes());
    with_alac.extend_from_slice(b"alac");
    with_alac.extend_from_slice(&0u32.to_be_bytes());
    with_alac.extend_from_slice(&bare);
    with_alac.extend_from_slice(&24u32.to_be_bytes());
    with_alac.extend_from_slice(b"chan");
    with_alac.extend_from_slice(&[0u8; 16]);
    assert_eq!(Settings::parse(&with_alac), Settings::parse(&bare));

    // Wrapped in `frma` + `alac` + terminator.
    let mut with_frma = Vec::new();
    with_frma.extend_from_slice(&12u32.to_be_bytes());
    with_frma.extend_from_slice(b"frma");
    with_frma.extend_from_slice(b"alac");
    with_frma.extend_from_slice(&with_alac);
    with_frma.extend_from_slice(&8u32.to_be_bytes());
    with_frma.extend_from_slice(&0u32.to_be_bytes());
    assert_eq!(Settings::parse(&with_frma), Settings::parse(&bare));

    // Invalid settings must give Error::Unsupported.
    assert!(Settings::parse(&bare[..23]).is_none());
    for (idx, val) in [
        (4, 1),  // version != 0
        (5, 8),  // bit_depth 8
        (5, 25), // bit_depth 25
        (8, 0),  // kb == 0
        (8, 32), // kb > 31
        (9, 0),  // channels == 0
        (9, 9),  // channels > 8
    ] {
        let mut bad = bare.clone();
        bad[idx] = val;
        assert_eq!(
            Alac.decoder(&make_track(bad, 2, 44100)).err(),
            Some(Error::Unsupported)
        );
    }
    for frame_len in [0u32, 65_537] {
        let bad = make_config(frame_len, 16, 2, 44100);
        assert_eq!(
            Alac.decoder(&make_track(bad, 2, 44100)).err(),
            Some(Error::Unsupported)
        );
    }
    assert_eq!(
        Alac.decoder(&make_track(make_config(4096, 16, 2, 0), 2, 0))
            .err(),
        Some(Error::Unsupported)
    );

    // Mutate, truncate, and overwrite packets from fixtures; verify no panics and next good packet is exact.
    let samples: &[(&[u8], Range<usize>, Range<usize>)] = &[
        (
            include_bytes!("../../tests/fixtures/alac/1-16.mp4"),
            2573..2609,
            1788..2116,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/2-16.mkv"),
            348..372,
            4674..5353,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/6-16.mov"),
            5461..5509,
            36..4916,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/noise-24.mov"),
            4169..4217,
            36..3644,
        ),
        (
            include_bytes!("../../tests/fixtures/alac/silence-16.mkv"),
            348..372,
            481..513,
        ),
    ];
    for &(file, ref extra, ref pkt_range) in samples {
        let mut dec = open_decoder(&file[extra.clone()]);
        let good = &file[pkt_range.clone()];
        let mut expected = Vec::new();
        dec.decode(good, &mut expected).unwrap();
        let mut out = Vec::new();

        // Truncations.
        for cut in [0, 1, 2, 4, 8, good.len() / 2, good.len() - 1] {
            if dec.decode(&good[..cut], &mut out).is_err() {
                assert!(out.is_empty());
            }
        }
        // Single-byte flips and overwrites across the packet.
        let step = (good.len() / 32).max(1);
        for i in (0..good.len()).step_by(step) {
            for val in [good[i] ^ 0xff, 0x00, 0xff] {
                let mut bad = good.to_vec();
                bad[i] = val;
                if dec.decode(&bad, &mut out).is_err() {
                    assert!(out.is_empty());
                }
            }
        }
        // Next good packet must still decode identically.
        dec.decode(good, &mut out).unwrap();
        assert_eq!(out, expected);
    }
}

/// Writes an escaped adaptive-Golomb residual (9 ones + `chan_bits` raw unsigned value).
fn write_escaped_residuals(w: &mut BitWriter, vals: &[i32], chan_bits: usize) {
    // Use pb=0, mb=0 (or mb=0x2000 so no zero-run triggers, and 9 ones escapes any k).
    // With mb_init = 255 (max u8), (mb << 2) = 1020 >= 512 so zero-run never triggers if pb = 0!
    for &v in vals {
        let u = if v > 0 {
            (v as u32) * 2
        } else if v < 0 {
            ((-v) as u32) * 2 - 1
        } else {
            0
        };
        w.put(9, 0x1ff);
        w.put(chan_bits, u64::from(u));
    }
}

#[test]
fn synthetic_modes() {
    // 1. 20-bit escape + compressed stereo with mixing.
    {
        let mut cfg = make_config(4, 20, 2, 48000);
        cfg[6] = 0; // pb = 0 so mb stays constant
        cfg[7] = 255; // mb = 255 so zero-run never triggers
        let mut dec = open_decoder(&cfg);
        let mut out = Vec::new();

        // Escape 20-bit stereo: L = [0, 1, -1, 524287], R = [0, -1, 1, -524288]
        let mut w = BitWriter::new();
        w.put(3, ID_CPE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 1); // escape=1
        let l_vals = [0i32, 1, -1, 524287];
        let r_vals = [0i32, -1, 1, -524288];
        for i in 0..4 {
            w.put(20, (l_vals[i] as u32 & 0xf_ffff) as u64);
            w.put(20, (r_vals[i] as u32 & 0xf_ffff) as u64);
        }
        w.put(3, ID_END);
        dec.decode(&w.finish(), &mut out).unwrap();
        let scale = 1.0 / 524288.0;
        let expected: Vec<f32> = (0..4)
            .flat_map(|i| [l_vals[i] as f32 * scale, r_vals[i] as f32 * scale])
            .collect();
        assert_eq!(out, expected);

        // Compressed 20-bit stereo with mix_bits=2, mix_res=1, order=0.
        // u = [10, 20, -10, 0], v = [4, -4, 8, -8]
        // l = u + v - ((1*v) >> 2), r = l - v
        let u = [10i32, 20, -10, 0];
        let v = [4i32, -4, 8, -8];
        let mut w = BitWriter::new();
        w.put(3, ID_CPE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 0); // compressed
        w.put(8, 2); // mix_bits
        w.put(8, 1); // mix_res
        // Predictor U: mode=0, den_shift=9, pb_factor=0, order=0
        w.put(8, 9);
        w.put(8, 0);
        // Predictor V: mode=0, den_shift=9, pb_factor=0, order=0
        w.put(8, 9);
        w.put(8, 0);
        write_escaped_residuals(&mut w, &u, 21);
        write_escaped_residuals(&mut w, &v, 21);
        w.put(3, ID_END);
        dec.decode(&w.finish(), &mut out).unwrap();
        let expected: Vec<f32> = (0..4)
            .flat_map(|i| {
                let l = u[i] + v[i] - (v[i] >> 2);
                let r = l - v[i];
                [l as f32 * scale, r as f32 * scale]
            })
            .collect();
        assert_eq!(out, expected);
    }

    // 2. 32-bit escape + compressed stereo with bytes_shifted=2 and mixing.
    {
        let mut cfg = make_config(4, 32, 2, 48000);
        cfg[6] = 0;
        cfg[7] = 255;
        let mut dec = open_decoder(&cfg);
        let mut out = Vec::new();
        let scale = 1.0 / (1i64 << 31) as f32;

        // 32-bit escape
        let mut w = BitWriter::new();
        w.put(3, ID_CPE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 1);
        let l_vals = [i32::MIN, -1, 0, i32::MAX];
        let r_vals = [i32::MAX, 1, -2, i32::MIN];
        for i in 0..4 {
            w.put(32, l_vals[i] as u32 as u64);
            w.put(32, r_vals[i] as u32 as u64);
        }
        w.put(3, ID_END);
        dec.decode(&w.finish(), &mut out).unwrap();
        let expected: Vec<f32> = (0..4)
            .flat_map(|i| [l_vals[i] as f32 * scale, r_vals[i] as f32 * scale])
            .collect();
        assert_eq!(out, expected);

        // 32-bit compressed with bytes_shifted=2 (16-bit low words), chan_bits = 32 - 16 + 1 = 17.
        let u = [100i32, -200, 300, -400];
        let v = [10i32, -20, 30, -40];
        let shifts = [
            0x1234u16, 0x5678, 0x9abc, 0xdef0, 0x0001, 0xffff, 0x4321, 0x8765,
        ];
        let mut w = BitWriter::new();
        w.put(3, ID_CPE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 2 << 1); // bytes_shifted = 2, escape = 0
        w.put(8, 1); // mix_bits = 1
        w.put(8, 1); // mix_res = 1
        w.put(8, 9);
        w.put(8, 0);
        w.put(8, 9);
        w.put(8, 0);
        for &s in &shifts {
            w.put(16, u64::from(s));
        }
        write_escaped_residuals(&mut w, &u, 17);
        write_escaped_residuals(&mut w, &v, 17);
        w.put(3, ID_END);
        dec.decode(&w.finish(), &mut out).unwrap();
        let expected: Vec<f32> = (0..4)
            .flat_map(|i| {
                let l = u[i] + v[i] - (v[i] >> 1);
                let r = l - v[i];
                let fl = (l.wrapping_shl(16) | i32::from(shifts[i * 2])) as f32 * scale;
                let fr = (r.wrapping_shl(16) | i32::from(shifts[i * 2 + 1])) as f32 * scale;
                [fl, fr]
            })
            .collect();
        assert_eq!(out, expected);
    }

    // 3. Second predictor mode (mode = 15) across orders 0, 4, 5, 6, 8, 10, 31.
    for order in [0usize, 4, 5, 6, 8, 10, 31] {
        let mut cfg = make_config(16, 16, 1, 48000);
        cfg[6] = 0;
        cfg[7] = 255;
        let mut dec = open_decoder(&cfg);
        let mut out = Vec::new();
        let residuals = [10, 5, -3, 7, -2, 4, 0, -6, 8, -1, 3, -5, 2, -4, 6, -8];

        let mut w = BitWriter::new();
        w.put(3, ID_SCE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 0);
        w.put(8, 0);
        w.put(8, 0);
        w.put(8, (15 << 4) | 9); // mode = 15, den_shift = 9
        w.put(8, order as u64); // pb_factor = 0, num = order
        for k in 0..order {
            w.put(16, ((k as i16 + 1) * 16) as u16 as u64);
        }
        write_escaped_residuals(&mut w, &residuals, 16);
        w.put(3, ID_END);
        dec.decode(&w.finish(), &mut out).unwrap();
        assert_eq!(out.len(), 16);
        assert!(out.iter().all(|x| x.is_finite()));
    }

    // 4. Other element orders (CPE + SCE for 3ch, plus DSE and FIL skipping).
    {
        let cfg = make_config(2, 16, 3, 48000);
        let mut dec = open_decoder(&cfg);
        let mut out = Vec::new();
        let mut w = BitWriter::new();
        // FIL with count=15 + extra=0 -> skips 14 bytes
        w.put(3, ID_FIL);
        w.put(4, 15);
        w.put(8, 0);
        for _ in 0..14 {
            w.put(8, 0xaa);
        }
        // DSE with align=1 and count=2
        w.put(3, ID_DSE);
        w.put(4, 0);
        w.put(1, 1);
        w.put(8, 2);
        w.align();
        w.put(16, 0xbeef);
        // CPE (channels 0=C, 1=L in ALAC order -> WAVE slots 2, 0)
        w.put(3, ID_CPE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 1); // escape
        w.put(16, 100);
        w.put(16, 200);
        w.put(16, 101);
        w.put(16, 201);
        // LFE element as 3rd channel (channel 2=R -> WAVE slot 1)
        w.put(3, ID_LFE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 1); // escape
        w.put(16, 300);
        w.put(16, 301);
        w.put(3, ID_END);

        let fmt = dec.decode(&w.finish(), &mut out).unwrap();
        assert_eq!(fmt.layout, 0x7);
        let s = 1.0 / 32768.0;
        // WAVE order: [L, R, C] = [200, 300, 100], [201, 301, 101]
        assert_eq!(
            out,
            [
                200.0 * s,
                300.0 * s,
                100.0 * s,
                201.0 * s,
                301.0 * s,
                101.0 * s
            ]
        );
    }

    // 5. Damaged packet edge cases must return Err(Error::Damaged) and empty out.
    {
        let cfg = make_config(4, 32, 2, 48000);
        let mut dec = open_decoder(&cfg);
        let mut out = vec![1.0];

        // 32-bit CPE compressed with bytes_shifted=0 (chan_bits=33 invalid)
        let mut w = BitWriter::new();
        w.put(3, ID_CPE);
        w.put(4, 0);
        w.put(12, 0);
        w.put(4, 0);
        assert_eq!(dec.decode(&w.finish(), &mut out), Err(Error::Damaged));
        assert!(out.is_empty());

        // Early ID_END with 0 channels decoded
        let mut w = BitWriter::new();
        w.put(3, ID_END);
        assert_eq!(dec.decode(&w.finish(), &mut out), Err(Error::Damaged));
        assert!(out.is_empty());

        // Unsupported ID_CCE
        let mut w = BitWriter::new();
        w.put(3, 2);
        assert_eq!(dec.decode(&w.finish(), &mut out), Err(Error::Damaged));
        assert!(out.is_empty());
    }
}
