// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::CodecId::*;

#[test]
fn plain_text() {
    assert_eq!(
        clean(
            SubRip,
            r#"{\an8}<i>a < b</i><B>!</B> <font color="red"><u>x</u></font> <"#
        ),
        "a < b! x <"
    );
    assert_eq!(
        clean(
            Ass,
            r"1,0,Default,,0,0,0,,hi,{\i1}x\N{\p2}m 0 1{\p0}y\hz\n{"
        ),
        "hi,x\ny z\n{"
    );
    assert_eq!(
        clean(WebVtt, "<v A><b>&amp;lt;&lt;&gt;&nbsp;&lrm;&rlm;</b> <"),
        "&lt;<>\u{a0}\u{200e}\u{200f} <"
    );
}

#[test]
fn ass_packet_layout() {
    for ext in ["mkv", "ass"] {
        let options = crate::Options {
            input: format!("../crates/huitzil-container/tests/fixtures/subtitles/sample.{ext}"),
            ..Default::default()
        };
        let mut input =
            crate::input::open(&options, huitzil_transport_http::Interrupter::new()).unwrap();
        let packet = input.packet().unwrap().unwrap();
        let data = std::str::from_utf8(&packet.data).unwrap();
        let fields: Vec<_> = data.splitn(9, ',').collect();
        assert_eq!(fields.len(), 9);
        assert!(fields[0].parse::<u32>().is_ok());
        assert!(!clean(Ass, data).is_empty());
    }
}

#[test]
fn overlaps_and_expiry() {
    let mut cues = Cues::default();
    let mut report = Report::default();
    for (start, duration, text) in [(2., 1., "b"), (1., 3., "a"), (2., 0., "c")] {
        cues.push(start, duration, text.into());
    }
    assert_eq!(cues.update(0., None, &mut report), None);
    assert_eq!(cues.update(1., None, &mut report).as_deref(), Some("a"));
    assert_eq!(
        cues.update(2.1, None, &mut report).as_deref(),
        Some("a\nb\nc")
    );
    assert_eq!(cues.update(2.2, None, &mut report), None);
    assert_eq!(cues.update(3., None, &mut report).as_deref(), Some("a\nc"));
    assert_eq!(cues.update(5., None, &mut report).as_deref(), Some(""));
    assert_eq!(report.subtitles_shown, 3);
    assert!((report.subtitle_late_ms - 100.).abs() < 0.001);
}

#[test]
fn queue_limit_and_seek() {
    let mut cues = Cues::default();
    let mut report = Report::default();
    cues.push(0., 2., "x".repeat(LIMIT));
    assert_eq!(cues.update(0., None, &mut report), None);
    cues.push(1., 3., "a".into());
    assert_eq!(cues.update(2., Some(2.), &mut report).as_deref(), Some("a"));
    assert_eq!(report.subtitle_late_ms, 0.);
    cues.clear();
    assert_eq!(cues.update(2., Some(2.), &mut report).as_deref(), Some(""));
    assert_eq!(cues.bytes, 0);
}
