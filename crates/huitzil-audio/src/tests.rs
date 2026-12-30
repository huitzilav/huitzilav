// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::*;

pub(crate) fn track(codec: CodecId) -> Track {
    Track {
        id: 1,
        kind: TrackKind::Audio,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec,
            extradata: vec![],
            audio: Some(AudioParams {
                sample_rate: 8000,
                channels: 2,
                bits_per_sample: None,
                profile: None,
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
fn packet(data: &[u8]) -> Packet {
    Packet {
        track_id: 1,
        pts: None,
        dts: None,
        duration: 1,
        keyframe: true,
        pos: 0,
        data: PacketBuf::from_vec(data.to_vec()),
        trim_start_samples: 0,
        trim_end_samples: 0,
        side_data: vec![],
    }
}
struct Mock(&'static str, u8);
impl Codec for Mock {
    fn name(&self) -> &str {
        self.0
    }
    fn supports(&self, _: &Track) -> bool {
        true
    }
    fn decoder(&self, t: &Track) -> Result<Box<dyn Decoder>, Error> {
        if t.codec.extradata.first().copied().unwrap_or(0) & self.1 == 0 {
            return Err(Error::Foreign(self.0.into()));
        }
        Ok(Box::new(Mock(self.0, self.1)))
    }
}
impl Decoder for Mock {
    fn reset(&mut self) {}
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        out.extend((0..8).map(|i| i as f32));
        match data[0] {
            0 => Err(Error::Damaged),
            5 => {
                out.clear();
                Ok(AudioFormat::new(8000, 2))
            }
            1 => Ok(AudioFormat::new(0, 2)),
            2 => Ok(AudioFormat::new(8000, 0)),
            3 => Ok(AudioFormat::new(8000, 3)),
            _ => Ok(AudioFormat::new(4000, 2)),
        }
    }
}
#[test]
fn selection_and_cuts() {
    let codecs = Codecs::empty().fall_back(Mock("b", 2)).prefer(Mock("a", 1));
    let mut t = track(CodecId::Aac);
    assert!(matches!(codecs.open(&t),Err(Error::Foreign(s)) if s=="a"));
    t.codec.extradata.push(2);
    let mut d = codecs.open(&t).unwrap();
    let mut out = vec![];
    for i in 0..4 {
        assert!(d.decode(&packet(&[i]), &mut out).is_err());
        assert!(out.is_empty())
    }
    let mut p = packet(&[4]);
    p.side_data.push(SideData {
        kind: SideDataKind::NewExtradata,
        id: 0,
        mapping_type: 0,
        data: vec![3],
    });
    p.trim_start_samples = 7;
    assert!(!d.decode(&p, &mut out).unwrap().format_changed);
    assert_eq!(d.codec_name(), "b");
    assert_eq!(d.format().sample_rate, 4000);
    assert!(out.is_empty());
    p.side_data[0].data[0] = 1;
    p.trim_start_samples = 0;
    p.trim_end_samples = 3;
    assert_eq!(
        d.decode(&p, &mut out).unwrap(),
        Decoded {
            frames: 0,
            cut_start: 3,
            format_changed: false
        }
    );
    assert_eq!(d.codec_name(), "a");
    p.trim_start_samples = 10;
    p.side_data[0].data[0] = 0;
    assert!(d.decode(&p, &mut out).is_err());
    assert!(d.decode(&packet(&[4]), &mut out).is_err());
    p.side_data[0].data[0] = 2;
    p.trim_start_samples = 0;
    p.trim_end_samples = 1;
    let first = d.decode(&p, &mut out).unwrap();
    assert_eq!((first.cut_start, first.format_changed), (2, true));
    assert_eq!(out, [4., 5.]);
    p.trim_start_samples = u32::MAX;
    d.decode(&p, &mut out).unwrap();
    d.reset();
    let next = d.decode(&packet(&[4]), &mut out).unwrap();
    assert_eq!((next.frames, next.format_changed), (4, false));
}
/// Refuses the first time after the settings have changed.
struct Hesitant(std::sync::atomic::AtomicU32);
impl Codec for Hesitant {
    fn name(&self) -> &str {
        "hesitant"
    }
    fn supports(&self, _: &Track) -> bool {
        true
    }
    fn decoder(&self, _: &Track) -> Result<Box<dyn Decoder>, Error> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
            return Err(Error::Allocation);
        }
        Ok(Box::new(Mock("h", 1)))
    }
}
#[test]
fn new_settings_are_tried_again() {
    let codecs = Codecs::empty().prefer(Hesitant(0.into()));
    let mut d = codecs.open(&track(CodecId::Aac)).unwrap();
    let mut out = vec![];
    let mut p = packet(&[4]);
    p.side_data.push(SideData {
        kind: SideDataKind::NewExtradata,
        id: 0,
        mapping_type: 0,
        data: vec![3],
    });
    assert_eq!(d.decode(&p, &mut out), Err(Error::Allocation));
    assert_eq!(d.decode(&packet(&[4]), &mut out).unwrap().frames, 4);
}
#[test]
fn a_packet_without_samples_uses_up_its_lead_in() {
    let mut t = track(CodecId::Aac);
    t.codec.extradata.push(1);
    let mut d = Codecs::empty().prefer(Mock("a", 1)).open(&t).unwrap();
    let mut out = vec![];
    let mut p = packet(&[5]);
    p.trim_start_samples = 3;
    let empty = d.decode(&p, &mut out).unwrap();
    assert_eq!((empty.frames, empty.cut_start), (0, 0));
    let next = d.decode(&packet(&[4]), &mut out).unwrap();
    assert_eq!((next.frames, next.cut_start), (4, 0));
}
#[test]
fn masks() {
    for (i, m) in [0, 4, 3, 7, 51, 55, 63, 1807, 1599, 0]
        .into_iter()
        .enumerate()
    {
        assert_eq!(AudioFormat::new(1, i as u16).layout, m)
    }
    assert!(!Codecs::default().supports(&track(CodecId::PcmBluray)));
}
#[cfg(feature = "pcm")]
#[test]
fn pcm_formats() {
    for big_endian in [false, true] {
        for (bits, float, mut bytes) in [
            (8, false, vec![64]),
            (16, false, vec![192, 0]),
            (24, false, vec![192, 0, 0]),
            (32, false, vec![192, 0, 0, 0]),
            (32, true, (-0.5f32).to_be_bytes().to_vec()),
            (64, true, (-0.5f64).to_be_bytes().to_vec()),
        ] {
            if !big_endian {
                bytes.reverse()
            }
            let mut d = AudioDecoder::new(&track(CodecId::Pcm {
                bits,
                float,
                big_endian,
            }))
            .unwrap();
            let mut out = vec![0.; 8];
            let storage = (out.as_ptr(), out.capacity());
            assert!(d.decode(&packet(&bytes), &mut out).is_err());
            assert!(out.is_empty());
            let p = packet(&bytes.repeat(3));
            for _ in 0..2 {
                d.decode(&p, &mut out).unwrap();
                assert_eq!(out, [-0.5, -0.5]);
                assert_eq!(storage, (out.as_ptr(), out.capacity()));
            }
        }
    }
    let mut out = vec![];
    // Signed 8-bit PCM (`PcmS8`): -64 -> -0.5, 64 -> +0.5
    {
        let mut d = AudioDecoder::new(&track(CodecId::PcmS8)).unwrap();
        d.decode(&packet(&[(-64i8) as u8, 64u8]), &mut out).unwrap();
        assert_eq!(out, [-0.5, 0.5]);
    }
    for bits in [32, 64] {
        let mut d = AudioDecoder::new(&track(CodecId::Pcm {
            bits,
            float: true,
            big_endian: false,
        }))
        .unwrap();
        let bytes = if bits == 32 {
            [f32::NAN, f32::INFINITY].map(f32::to_le_bytes).concat()
        } else {
            [f64::NEG_INFINITY, f64::MAX].map(f64::to_le_bytes).concat()
        };
        d.decode(&packet(&bytes), &mut out).unwrap();
        assert_eq!(out, [0., 0.]);
    }
    assert!(
        AudioDecoder::new(&track(CodecId::Pcm {
            bits: 12,
            float: false,
            big_endian: false
        }))
        .is_err()
    );
}
