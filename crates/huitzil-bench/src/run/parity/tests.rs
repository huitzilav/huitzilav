// SPDX-License-Identifier: MPL-2.0
use super::*;
#[test]
fn clocks_and_missing_packets() {
    let mut report = Report {
        limit: 1,
        ..Report::default()
    };
    let stream = |n| Stream {
        base: (1, n),
        packets: vec![Row {
            times: [Some(-i64::from(n)), None, None],
            ..Row::default()
        }],
        ..Stream::default()
    };
    report.track("mp4", Some(stream(90000)), Some(stream(48000)));
    report.track("mp4", None, Some(stream(1)));
    assert_eq!(
        (
            report.total,
            report.same,
            report.diffs,
            report.examples.len()
        ),
        (2, 1, 2, 1)
    );
}
#[test]
fn explained_does_not_mask_size() {
    let video = |pts, size| Stream {
        kind: "video".into(),
        base: (1, 25),
        packets: vec![Row {
            times: [pts, None, None],
            size,
            ..Row::default()
        }],
        ..Stream::default()
    };
    let mut report = Report::default();
    report.track("avi", Some(video(None, 2)), Some(video(Some(0), 3)));
    assert_eq!((report.same, report.diffs, report.explained), (0, 2, 1));
}
#[test]
fn trim_requires_an_exact_sample_delta() {
    let audio = |duration| Stream {
        kind: "audio".into(),
        base: (1, 48000),
        fields: [None, Some("48000".into()), None, None, None, None],
        packets: vec![Row {
            times: [None, None, Some(duration)],
            trim: [0, 24],
            ..Row::default()
        }],
        ..Stream::default()
    };
    let mut report = Report::default();
    for n in [1000, 1001] {
        report.track("ogg", Some(audio(1024)), Some(audio(n)));
    }
    assert_eq!((report.diffs, report.explained), (2, 1));
}
#[test]
fn clock_reasons_are_directional_and_bounded() {
    let stream = |kind: &str, base, times| Stream {
        kind: kind.into(),
        base,
        packets: vec![Row {
            times,
            ..Row::default()
        }],
        ..Stream::default()
    };
    for (format, kind, duration, expected) in [
        ("mkv", "video", 41, 2),
        ("mkv", "video", 40, 1),
        ("mkv", "audio", 40, 0),
        ("avi", "video", 40, 0),
        ("ts", "video", 41, 1),
    ] {
        let mut r = Report::default();
        r.track(
            format,
            Some(stream(kind, (1, 1000), [Some(0), None, Some(42)])),
            Some(stream(
                kind,
                (1, 90000),
                [Some(0), Some(0), Some(duration * 90)],
            )),
        );
        assert_eq!((r.diffs, r.explained, r.same), (2, expected, 0));
    }
    let mut r = Report::default();
    r.track(
        "mkv",
        Some(stream("audio", (1, 1000), [None, None, Some(1)])),
        Some(stream("audio", (1, 1000), [None, None, None])),
    );
    assert_eq!((r.diffs, r.explained, r.same), (1, 1, 0));
    assert!(r.summary.contains("ffprobe_unknown=1"));
}
#[test]
fn padding_does_not_excuse_changed_payload() {
    let mut l = Stream::default();
    l.fields[0] = Some("h264".into());
    l.extradata = vec![0, 0, 0, 1, 103, 3, 0, 0, 0, 1, 104, 2];
    let mut r = Stream::default();
    r.fields[0] = l.fields[0].clone();
    r.fields[5] = Some(digest(&[0, 0, 0, 1, 103, 3, 0, 0, 0, 0, 1, 104, 2]));
    assert_eq!(representation("ts", &l, &r), Some("annexb_padding"));
    l.extradata[5] = 4;
    assert_eq!(representation("ts", &l, &r), None);
}
#[test]
fn smoke() {
    if Command::new("ffprobe").arg("-version").output().is_err() {
        eprintln!("skipping parity smoke: ffprobe unavailable on PATH");
        return;
    }
    for f in ["avc.mp4", "tone.flac"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-media/open")
            .join(f);
        let (_, s) = crate::parse_args(&["parity".into(), path.to_str().unwrap().into()]).unwrap();
        let rec = compare(&s, &Common::collect(&s).unwrap()).unwrap();
        assert!(matches!(rec.get("packets"),Some(Value::Int(n)) if *n>0));
    }
}
#[test]
fn aac_requires_an_exact_anchor_and_bounded_delta() {
    let stream = |origin, pts| Stream {
        base: (1, 90000),
        fields: [
            Some("aac".into()),
            Some("44100".into()),
            None,
            None,
            None,
            None,
        ],
        packets: vec![
            Row {
                pes_start: true,
                times: [Some(origin), None, None],
                ..Row::default()
            },
            Row {
                times: [Some(pts), None, None],
                ..Row::default()
            },
        ],
        ..Stream::default()
    };
    for (origin, pts, expected) in [(0, 2090, 1), (0, 2091, 0), (1, 2090, 0)] {
        let mut report = Report::default();
        report.track("hls", Some(stream(0, 2089)), Some(stream(origin, pts)));
        assert_eq!(report.explained, expected);
    }
}

#[test]
fn compare_video_details() {
    use huitzil_core::*;
    let v = VideoParams {
        width: 160,
        height: 96,
        color: Some(ColorInfo {
            primaries: 9,
            transfer: 16,
            matrix: 9,
            full_range: Some(false),
        }),
        mastering_display: Some(MasteringDisplay {
            primaries_xy: [(1, 2), (3, 4), (5, 6)],
            white_point_xy: (7, 8),
            max_luminance: 9,
            min_luminance: 10,
        }),
        content_light: Some(ContentLightLevel {
            max_cll: 1000,
            max_fall: 400,
        }),
        dolby_vision_config: Some(vec![1, 0, 16, 53, 16]),
        frame_rate: Some(Rational::new(24, 1)),
        field_order: Some(FieldOrder::TopFirst),
        sample_aspect_ratio: Some(Rational::new(1, 1)),
        rotation_degrees: None,
        fourcc: None,
    };
    let mut m = Details::new();
    tracks::video(&mut m, &v);
    let mut r = probe_details(
        r#"{"color_primaries":"bt2020","color_transfer":"smpte2084","color_space":"bt2020nc","color_range":"tv","field_order":"tt","sample_aspect_ratio":"1:1","avg_frame_rate":"48/2","r_frame_rate":"24/1","dv_profile":8,"dv_level":6,"dv_bl_signal_compatibility_id":1,"rpu_present_flag":1,"el_present_flag":0,"bl_present_flag":1}"#,
        r#"{"green_x":"1/50000","green_y":"2/50000","blue_x":"3/50000","blue_y":"4/50000","red_x":"5/50000","red_y":"6/50000","white_point_x":"7/50000","white_point_y":"8/50000","max_luminance":"9/10000","min_luminance":"10/10000","max_content":1000,"max_average":400}"#,
    );
    assert_eq!(m, r);
    r.insert("color_transfer", "bt709".into());
    r.insert("language", "eng".into());
    let mut report = Report::default();
    report.track(
        "hls",
        Some(Stream {
            details: m,
            ..Stream::default()
        }),
        Some(Stream {
            details: r,
            ..Stream::default()
        }),
    );
    assert_eq!((report.diffs, report.explained), (2, 0));
}
#[test]
fn configuration_records() {
    for (codec, data, form, name) in [
        ("h264", &[1, 66, 64, 30][..], "avcC", "Constrained Baseline"),
        (
            "hevc",
            &[1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 30],
            "hvcC",
            "Main 10",
        ),
        ("h264", &[0, 0, 1, 103, 77, 0, 30], "Annex B", "Main"),
    ] {
        let mut m = Details::new();
        tracks::configuration(&mut m, codec, data, true);
        assert_eq!(m["extradata_form"], form);
        assert_eq!(m["profile"], name);
        assert_eq!(m["level"], "30");
    }
    let m = probe_details(
        r#"{"bits_per_sample":24,"start_time":"-0.125000","profile":"LC","field_order":"unknown"}"#,
        "",
    );
    assert_eq!(
        m,
        Details::from([
            ("bits_per_sample", "24".into()),
            ("start_time_us", "-125000".into()),
            ("profile", "LC".into())
        ])
    );
}

#[test]
fn hls_payload_resume() {
    if Command::new("ffprobe").arg("-version").output().is_err() {
        eprintln!("skipping HLS parity smoke: ffprobe unavailable on PATH");
        return;
    }
    for name in ["ts_vod", "fmp4_vod"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../huitzil-hls/tests/fixtures")
            .join(name)
            .join("index.m3u8");
        let (_, s) = crate::parse_args(&[
            "parity".into(),
            path.to_str().unwrap().into(),
            "--payload".into(),
            "--resume".into(),
            "3".into(),
            "--fail-on-diff".into(),
        ])
        .unwrap();
        assert!(s.fail_on_diff && s.payload);
        let rec = compare(&s, &Common::collect(&s).unwrap()).unwrap();
        assert_eq!(rec.get("packets"), Some(&Value::Int(350)));
        let Some(Value::Objects(rows)) = rec.get("resume") else {
            panic!()
        };
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.get("keyframe_found"), Some(&Value::Bool(true)));
        assert_eq!(row.get("start_deviation_us"), Some(&Value::Int(0)));
        assert_eq!(row.get("packets"), Some(&Value::Int(232)));
        for result in [&rec, row] {
            let Some(Value::Objects(tracks)) = result.get("tracks") else {
                panic!()
            };
            for t in tracks {
                let Some(Value::Nested(fields)) = t.get("differing") else {
                    panic!()
                };
                assert!(fields.get("payload_hash").is_none());
                assert_eq!(t.get("engine_packets"), t.get("ffprobe_packets"));
            }
            if name == "fmp4_vod" {
                assert_eq!(result.get("identical"), result.get("packets"))
            }
        }
    }
}

#[test]
fn tail_uses_primary_key_and_secondary_floor() {
    let stream = |kind: &str| Stream {
        kind: kind.into(),
        base: (1, 3),
        packets: (0..5)
            .map(|n| Row {
                key: n % 2 == 0,
                times: [Some(n), None, None],
                ..Row::default()
            })
            .collect(),
        ..Stream::default()
    };
    let refs = vec![stream("audio"), stream("video")];
    assert!(!resume::tail(refs.clone(), 333333).1);
    let (tail, found) = resume::tail(refs, 666666);
    assert!(found);
    assert_eq!(tail[0].packets.len(), 3);
    assert_eq!(tail[1].packets.len(), 3);
}

#[test]
fn paired_audio_track() {
    use huitzil_core::*;
    let track = Track {
        id: 1,
        kind: TrackKind::Audio,
        time_base: Rational::new(1, 48000),
        codec: CodecConfig {
            codec: CodecId::Eac3,
            extradata: vec![1, 2],
            audio: Some(AudioParams {
                profile: Some(AudioProfile::Eac3),
                sample_rate: 48000,
                channels: 6,
                bits_per_sample: Some(24),
            }),
            video: None,
            nal_format: None,
        },
        language: Some("eng".into()),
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
    };
    let l = engine(&track);
    let o = r#"{"codec_type":"audio","codec_name":"eac3","sample_rate":"48000","channels":6,"bits_per_sample":0,"bits_per_raw_sample":"24","profile":"E-AC-3","language":"eng"}"#;
    let mut report = Report::default();
    report.track(
        "hls",
        Some(l),
        Some(Stream {
            fields: META.map(|k| field(o, k).map(str::to_owned)),
            details: probe_details(o, ""),
            ..Stream::default()
        }),
    );
    assert_eq!((report.diffs, report.explained), (2, 0));
    let Some(Value::Objects(diffs)) = report.tracks[0].get("metadata_diffs") else {
        panic!()
    };
    assert!(
        diffs
            .iter()
            .all(|d| d.get("only") == Some(&Value::Str("engine".into())))
    );
}

#[test]
fn packet_hash_and_size_are_separate_differences() {
    let stream = |data: &[u8]| Stream {
        fields: [Some("aac".into()), None, None, None, None, None],
        packets: vec![Row {
            size: data.len(),
            data: data.to_vec(),
            hash: Some(digest(data)),
            ..Row::default()
        }],
        ..Stream::default()
    };
    for (byte, explained) in [(42, 2), (43, 0)] {
        let mut r = Report::default();
        r.track(
            "ts",
            Some(stream(&[byte])),
            Some(stream(&[255, 241, 80, 128, 1, 31, 252, 42])),
        );
        assert_eq!((r.same, r.diffs, r.explained), (0, 2, explained));
    }
}
