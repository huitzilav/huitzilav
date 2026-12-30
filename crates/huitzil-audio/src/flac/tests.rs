// SPDX-License-Identifier: MPL-2.0
use super::*;

struct Writer(Vec<u8>, usize);
impl Writer {
    fn new(flags: u8, count: u8) -> Self {
        let mut h = vec![255, 249, 0x69, flags, 0xc2, 0x80, count - 1];
        h.push(crc::header(&h));
        Self(h, 0)
    }
    fn put(&mut self, n: usize, v: i64) {
        for bit in (0..n).rev() {
            if self.1 == 0 {
                self.0.push(0)
            }
            *self.0.last_mut().unwrap() |= (((v >> bit) & 1) as u8) << (7 - self.1);
            self.1 = (self.1 + 1) % 8;
        }
    }
    fn finish(mut self) -> Vec<u8> {
        self.0.extend(crc::frame(&self.0).to_be_bytes());
        self.0
    }
}
#[test]
fn mid_side() {
    let mut w = Writer::new(0xa8, 4);
    w.put(8, 0);
    w.put(16, 2);
    w.put(8, 2);
    for side in [1, 2, -1, -2] {
        w.put(17, side)
    }
    let mut out = vec![];
    Frames::default().decode(&w.finish(), &mut out).unwrap();
    assert_eq!(out, [3., 2., 3., 1., 2., 3., 1., 3.].map(|x| x / 32768.));
}

#[test]
fn reused_buffers_truncate_and_clear_on_error() {
    let mut d = Frames::default();
    let mut long = Writer::new(0xa8, 4);
    long.put(8, 0);
    long.put(16, 2);
    long.put(8, 2);
    for side in [1, 2, -1, -2] {
        long.put(17, side);
    }
    let mut short = Writer::new(0xa8, 2);
    short.put(8, 0);
    short.put(16, 4);
    short.put(8, 2);
    for side in [1, -1] {
        short.put(17, side);
    }
    let mut out = vec![];
    d.decode(&long.finish(), &mut out).unwrap();
    assert_eq!(out.len(), 8);
    d.decode(&short.finish(), &mut out).unwrap();
    assert_eq!(out, [5., 4., 4., 5.].map(|x| x / 32768.));
    assert!(d.decode(&[0xff, 0xf8, 0x00], &mut out).is_err());
    assert!(out.is_empty());
}

fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}
#[test]
fn appendix_d() {
    let mut d = Frames::default();
    let mut out = vec![];
    let mut first = bytes("fff869180000bf0358fd03128baa9a");
    first.extend([0, 1, 2]);
    d.decode(&first, &mut out).unwrap();
    assert_eq!(out, [25588., 10416.].map(|x| x / 32768.));
    let second = bytes(concat!(
        "fff86998000f9912086701623d1442998f5df70d6fe00c17caeb21000ee7a77a",
        "24a1590c1217b603097b784faa9a33d285e070ad5b1b4851b4010d99d2cd1a68f1e6b810",
        "fff869180102a402c382c40bc14a03ee48dd03b67c1330"
    ));
    let mut pcm = vec![];
    for frame in [&second[..68], &second[68..]] {
        d.decode(frame, &mut out).unwrap();
        for s in &out {
            pcm.extend(((*s * 32768.) as i16).to_le_bytes())
        }
    }
    assert_eq!(
        pcm,
        bytes(concat!(
            "8428b617794631295e3a2722d445d1280b3db723eb45df28",
            "723f1e259d464929b84170265747b8298f438127aec714df",
            "9fc441dd54c7e4dea5c440dd1ec633de82c390dc0bc402dd4ac13edb"
        ))
    );
    d.decode(
        &bytes("fff868020017e944004f6f313d1047d227cb6d090831452bdc2822228057a3"),
        &mut out,
    )
    .unwrap();
    assert_eq!(
        out,
        [
            0, 79, 111, 78, 8, -61, -90, -68, -13, 42, 67, 53, 13, -27, -46, -38, -12, 14, 24, 19,
            6, -4, -5, 0
        ]
        .map(|x| x as f32 / 128.)
    );
}
#[test]
fn settings_and_damage() {
    let mut info = [0; 34];
    info[10..14].copy_from_slice(&((48000u32 << 12) | (3 << 4)).to_be_bytes());
    let mut w = Writer::new(0, 17);
    w.0[2] = 0x60;
    w.0[7] = crc::header(&w.0[..7]);
    w.put(8, 0);
    w.put(4, -8);
    let frame = w.finish();
    let mut out = vec![];
    assert!(Frames::default().decode(&frame, &mut out).is_err());
    for prefix in ["", "664c614300000022", "0000000080000022"] {
        let settings = header::settings(&[bytes(prefix), info.to_vec()].concat()).unwrap();
        let mut d = Frames {
            settings,
            ..Default::default()
        };
        assert_eq!(d.decode(&frame, &mut out), Ok(AudioFormat::new(48000, 1)));
        assert_eq!(out, [-1.; 17]);
        for i in 0..frame.len() {
            assert!(d.decode(&frame[..i], &mut out).is_err());
            let mut bad = frame.clone();
            bad[i] ^= 1;
            if i == 7 {
                bad.truncate(bad.len() - 2);
                bad.extend(crc::frame(&bad).to_be_bytes())
            }
            assert!(d.decode(&bad, &mut out).is_err());
            assert!(out.is_empty());
        }
    }
}
#[test]
fn wide_side() {
    for flags in [0x8e, 0x9e, 0xae] {
        let mut w = Writer::new(flags, 3);
        let main = match flags {
            0x8e => i32::MAX as i64,
            0x9e => i32::MIN as i64,
            _ => -1,
        };
        for i in 0..2 {
            w.put(8, 0);
            if (i == 0) == (flags == 0x9e) {
                w.put(33, u32::MAX as i64)
            } else {
                w.put(32, main)
            }
        }
        let mut out = vec![];
        Frames::default().decode(&w.finish(), &mut out).unwrap();
        assert_eq!(out, [1., -1., 1., -1., 1., -1.]);
    }
}
#[test]
fn predictors_and_escape() {
    for kind in (8..=12).chain(32..=63) {
        let mut w = Writer::new(8, 33);
        w.put(8, kind * 2 + 1);
        w.put(2, 1); // two wasted bits
        let order = if kind < 32 { kind - 8 } else { kind - 31 };
        for _ in 0..order {
            w.put(14, 3)
        }
        if kind >= 32 {
            w.put(4, 1);
            w.put(5, 0);
            w.put(2, 1);
            for _ in 1..order {
                w.put(2, 0)
            }
        }
        w.put(2, 1);
        w.put(4, 0);
        w.put(5, 31);
        w.put(5, if order == 0 { 3 } else { 0 });
        if order == 0 {
            for _ in 0..33 {
                w.put(3, 3)
            }
        }
        let mut out = vec![];
        Frames::default().decode(&w.finish(), &mut out).unwrap();
        assert_eq!(out, [12. / 32768.; 33]);
    }
    let mut w = Writer::new(2, 2);
    w.put(8, 18);
    w.put(8, 127);
    w.put(6, 0);
    w.put(4, 0);
    w.put(3, 1); // predict 127, add 1
    assert_eq!(
        Frames::default().decode(&w.finish(), &mut vec![]),
        Err(Error::Damaged)
    );
}

// ffmpeg -f lavfi -i aevalsrc=EXPR:s=48000:d=0.035 -c:a flac -sample_fmt s16
// -frame_size 384 -ch_mode indep -strict experimental -fflags +bitexact N-16.ext
// EXPR joins 0.6*sin(2*PI*F*t) with | for F = 211 + 53*i, i from 0 to N-1.
// For 24 bits use s32, -bits_per_raw_sample 24 and 576. Stereo uses mid_side (16) and right_side (24).
// ffprobe -show_packets gives packet sizes and positions (skip MKV block headers).
// Hash every byte of ffmpeg -i FILE -f f32le - with the same fold as below.
fn check(file: &[u8], channels: u16, bits: u32, ranges: &[std::ops::Range<usize>], expected: u64) {
    let mut d = Frames::default();
    let mut out = vec![];
    let mut pcm = vec![];
    for r in ranges {
        let frame = &file[r.clone()];
        assert_eq!(
            d.decode(frame, &mut out),
            Ok(AudioFormat::new(48000, channels))
        );
        assert_eq!(header::parse(frame, (0, 0)).unwrap().depth, bits);
        pcm.extend_from_slice(&out);
        let storage = (out.as_ptr(), out.capacity(), d.samples.as_ptr());
        d.decode(frame, &mut out).unwrap();
        assert_eq!(storage, (out.as_ptr(), out.capacity(), d.samples.as_ptr()));
    }
    if file.starts_with(b"fLaC") {
        let mut raw = Vec::new();
        for &sample in &pcm {
            let value = (sample * (1 << (bits - 1)) as f32) as i32;
            raw.extend_from_slice(&value.to_le_bytes()[..bits as usize / 8]);
        }
        assert_eq!(md5(raw), file[26..42]);
    }
    assert_eq!(pcm.len(), 1680 * channels as usize);
    assert_eq!(
        pcm.iter()
            .flat_map(|s| s.to_le_bytes())
            .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b.into())),
        expected
    );
}
#[test]
fn tones() {
    check(
        include_bytes!("../../tests/fixtures/1-16.mp4"),
        1,
        16,
        &[44..278, 278..478, 478..706, 706..899, 899..1038],
        7535323108099527544,
    );
    check(
        include_bytes!("../../tests/fixtures/1-24.mkv"),
        1,
        24,
        &[501..1293, 1300..2091, 2101..2840],
        7637218496953046591,
    );
    check(
        include_bytes!("../../tests/fixtures/2-16.flac"),
        2,
        16,
        &[8256..8713, 8713..9139, 9139..9526, 9526..9920, 9920..10190],
        17096682988378337219,
    );
    check(
        include_bytes!("../../tests/fixtures/2-24.mp4"),
        2,
        24,
        &[44..1684, 1684..3127, 3127..4692],
        6999490196822101949,
    );
    check(
        include_bytes!("../../tests/fixtures/3-16.mkv"),
        3,
        16,
        &[558..1200, 1207..1819, 1826..2458, 2465..3073, 3083..3488],
        3987462468865747198,
    );
    check(
        include_bytes!("../../tests/fixtures/3-24.flac"),
        3,
        24,
        &[8297..10592, 10592..12972, 12972..15201],
        1005856395059097184,
    );
    check(
        include_bytes!("../../tests/fixtures/4-16.mp4"),
        4,
        16,
        &[44..877, 877..1688, 1688..2523, 2523..3331, 3331..3866],
        3091227235868300218,
    );
    check(
        include_bytes!("../../tests/fixtures/4-24.mkv"),
        4,
        24,
        &[560..3618, 3625..6758, 6768..9701],
        6996538018848719572,
    );
    check(
        include_bytes!("../../tests/fixtures/5-16.flac"),
        5,
        16,
        &[
            8298..9334,
            9334..10353,
            10353..11377,
            11377..12388,
            12388..13059,
        ],
        7385755120912273980,
    );
    check(
        include_bytes!("../../tests/fixtures/5-24.mp4"),
        5,
        24,
        &[44..3941, 3941..7903, 7903..11603],
        571377308367967950,
    );
    check(
        include_bytes!("../../tests/fixtures/6-16.mkv"),
        6,
        16,
        &[559..1795, 1802..3037, 3044..4263, 4270..5494, 5504..6299],
        14701294253170056592,
    );
    check(
        include_bytes!("../../tests/fixtures/6-24.flac"),
        6,
        24,
        &[8298..12958, 12958..17576, 17576..22076],
        3813276597096531164,
    );
    check(
        include_bytes!("../../tests/fixtures/7-16.mp4"),
        7,
        16,
        &[44..1498, 1498..2949, 2949..4360, 4360..5791, 5791..6724],
        6326490495183135680,
    );
    check(
        include_bytes!("../../tests/fixtures/7-24.mkv"),
        7,
        24,
        &[501..5955, 5962..11441, 11451..16650],
        17444564747036767710,
    );
    check(
        include_bytes!("../../tests/fixtures/8-16.flac"),
        8,
        16,
        &[
            8256..9921,
            9921..11555,
            11555..13179,
            13179..14828,
            14828..15861,
        ],
        18251561500758697407,
    );
    check(
        include_bytes!("../../tests/fixtures/8-24.mp4"),
        8,
        24,
        &[44..6356, 6356..12736, 12736..18661],
        14191035511466560868,
    );
}

// RFC 1321 §3, only for checking the digest in STREAMINFO.
fn md5(mut bytes: Vec<u8>) -> Vec<u8> {
    let bits = bytes.len() as u64 * 8;
    bytes.push(128);
    while bytes.len() % 64 != 56 {
        bytes.push(0)
    }
    bytes.extend(bits.to_le_bytes());
    let mut state = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in bytes.as_chunks::<64>().0 {
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, j, rot) = match i {
                0..16 => ((b & c) | (!b & d), i, [7, 12, 17, 22]),
                16..32 => ((d & b) | (!d & c), 5 * i + 1, [5, 9, 14, 20]),
                32..48 => (b ^ c ^ d, 3 * i + 5, [4, 11, 16, 23]),
                _ => (c ^ (b | !d), 7 * i, [6, 10, 15, 21]),
            };
            let word = u32::from_le_bytes(chunk.as_chunks::<4>().0[j % 16]);
            let k = (((i + 1) as f64).sin().abs() * 4294967296.) as u32;
            let v = a.wrapping_add(f).wrapping_add(word).wrapping_add(k);
            [a, b, c, d] = [d, b.wrapping_add(v.rotate_left(rot[i % 4])), b, c];
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v)
        }
    }
    state.into_iter().flat_map(u32::to_le_bytes).collect()
}

#[test]
fn header_codes() {
    let blocks = [
        0, 192, 576, 1152, 2304, 4608, 19, 65535, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768,
    ];
    let rates = [
        768000, 88200, 176400, 192000, 8000, 16000, 22050, 24000, 32000, 44100, 48000, 96000,
        37000, 12345, 123450, 0,
    ];
    for code in 0..=255u8 {
        let mut data = vec![255, 249, code, 0, 254, 191, 191, 191, 191, 191, 191];
        match code >> 4 {
            6 => data.push(18),
            7 => data.extend(65534u16.to_be_bytes()),
            _ => (),
        }
        match code & 15 {
            12 => data.push(37),
            13 | 14 => data.extend(12345u16.to_be_bytes()),
            _ => (),
        }
        data.push(crc::header(&data));
        let h = header::parse(&data, (768000, 15));
        let count = blocks[usize::from(code >> 4)];
        let rate = rates[usize::from(code & 15)];
        if count == 0 || rate == 0 {
            assert!(h.is_none())
        } else {
            let h = h.unwrap();
            assert_eq!(
                (h.count, h.format.sample_rate, h.len),
                (count, rate, data.len())
            );
        }
    }
    for (sync, number) in [
        (248, "fe808888888888"),
        (249, "c080"),
        (249, "80"),
        (249, "c200"),
    ] {
        let mut data = vec![255, sync, 0x19, 8];
        data.extend(bytes(number));
        data.push(crc::header(&data));
        assert!(header::parse(&data, (0, 0)).is_none());
    }
}

#[test]
fn residual_limits() {
    for (folded, expected) in [
        (0xffff_fffeu32, Some(i32::MAX)),
        (0xffff_fffd, Some(-i32::MAX)),
        (u32::MAX, None),
    ] {
        let mut w = Writer::new(14, 1);
        w.put(8, 16); // fixed order zero
        w.put(2, 1);
        w.put(4, 0);
        w.put(5, 30);
        w.put(4, 1);
        w.put(30, i64::from(folded));
        let mut out = vec![];
        let r = Frames::default().decode(&w.finish(), &mut out);
        assert_eq!(r.is_ok(), expected.is_some());
        assert_eq!(
            out.first().copied(),
            expected.map(|s| s as f32 / 2147483648.)
        );
    }
    let mut b = bits::Bits::new(&[0; 256]);
    assert_eq!(b.unary(), None);
}
