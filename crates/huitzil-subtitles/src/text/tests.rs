// SPDX-License-Identifier: MPL-2.0
use crate::{Error, Image, Pixels, Subtitles, TextRenderer, TextStyle};
use huitzil_core::{
    CodecConfig, CodecId, Packet, PacketBuf, Rational, SideData, SideDataKind, Track, TrackKind,
};
use std::sync::{Arc, Mutex};

#[derive(Default, Clone)]
struct RecorderState {
    scripts: Vec<String>,
    sizes: Vec<(u32, u32)>,
    fail: bool,
}

struct FakeRenderer {
    state: Arc<Mutex<RecorderState>>,
}

fn fake_renderer() -> (Box<dyn TextRenderer>, Arc<Mutex<RecorderState>>) {
    let state = Arc::new(Mutex::new(RecorderState::default()));
    (
        Box::new(FakeRenderer {
            state: Arc::clone(&state),
        }),
        state,
    )
}

impl TextRenderer for FakeRenderer {
    fn draw(&mut self, script: &str, size: (u32, u32)) -> Result<Vec<Image>, Error> {
        let mut s = self.state.lock().unwrap();
        if s.fail {
            return Err(Error::Foreign("boom".into()));
        }
        s.scripts.push(script.to_owned());
        s.sizes.push(size);
        Ok(vec![Image {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            pixels: Pixels::Rgba(Arc::new(vec![255, 255, 255, 255])),
            forced: false,
        }])
    }
}

fn track(codec: CodecId) -> Track {
    Track {
        block_addition_mappings: Vec::new(),
        id: 1,
        kind: TrackKind::Subtitle,
        time_base: Rational { num: 1, den: 1000 },
        codec: CodecConfig {
            codec,
            extradata: Vec::new(),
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
    }
}

fn pkt(pts_ms: i64, dur_ms: i64, data: &[u8]) -> Packet {
    Packet {
        side_data: Vec::new(),
        track_id: 1,
        pts: Some(pts_ms),
        dts: Some(pts_ms),
        duration: dur_ms,
        keyframe: true,
        pos: 0,
        data: PacketBuf::from_vec(data.to_vec()),
        trim_start_samples: 0,
        trim_end_samples: 0,
    }
}

fn vtt_pkt(pts_ms: i64, dur_ms: i64, data: &[u8], settings: &str, id: &str) -> Packet {
    let mut p = pkt(pts_ms, dur_ms, data);
    let mut add = Vec::new();
    add.extend_from_slice(settings.as_bytes());
    add.push(b'\n');
    add.extend_from_slice(id.as_bytes());
    add.push(b'\n');
    p.side_data.push(SideData {
        kind: SideDataKind::BlockAdditional,
        id: 1,
        mapping_type: 0,
        data: add,
    });
    p
}

fn dialogue_lines(script: &str) -> Vec<String> {
    script
        .lines()
        .filter(|l| l.starts_with("Dialogue: "))
        .map(str::to_owned)
        .collect()
}

#[test]
fn unsupported_codec_rejected() {
    let (r, _) = fake_renderer();
    assert_eq!(
        Subtitles::text(&track(CodecId::HdmvPgs), r, TextStyle::default()).err(),
        Some(Error::Unsupported)
    );
}

#[test]
fn txt_d01_default_duration_and_overlap() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();

    // No duration -> stays 5 seconds (1_000_000 .. 6_000_000).
    subs.push(&pkt(1000, 0, b"First")).unwrap();
    // Overlaps: 2s .. 4s.
    subs.push(&pkt(2000, 2000, b"Second")).unwrap();
    // Negative duration ignored (0 duration in packet means None, so test via explicit 0ms? No, duration <= 0 means None).
    // Wait: duration = 0 -> end = None -> 5s.

    // At 1.5s: only "First", next change at 2.0s (next waiting packet).
    let pic = subs.draw(1_500_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert_eq!(subs.next_change(), Some(2_000_000));
    assert_eq!(
        dialogue_lines(rec.lock().unwrap().scripts.last().unwrap()),
        vec!["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,First"]
    );

    // At 2.5s: both in start order, earliest end is 4.0s.
    let pic = subs.draw(2_500_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert_eq!(subs.next_change(), Some(4_000_000));
    assert_eq!(
        dialogue_lines(rec.lock().unwrap().scripts.last().unwrap()),
        vec![
            "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,First",
            "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,Second",
        ]
    );

    // At 4.0s: "Second" ended, "First" remains until 6.0s.
    let pic = subs.draw(4_000_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert_eq!(subs.next_change(), Some(6_000_000));
    assert_eq!(
        dialogue_lines(rec.lock().unwrap().scripts.last().unwrap()),
        vec!["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,First"]
    );

    // At 6.0s: all ended.
    let pic = subs.draw(6_000_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert!(pic.images.is_empty());
    assert_eq!(subs.next_change(), None);
}

#[test]
fn txt_d02_limits_lines_and_bytes() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();

    // Push 70 overlapping lines: at most 64 stay active, oldest 6 dropped.
    for i in 0..70 {
        let msg = format!("line-{i}");
        subs.push(&pkt(i * 10, 10_000, msg.as_bytes())).unwrap();
    }
    subs.draw(1_000_000, (1280, 720)).unwrap();
    let lines = dialogue_lines(rec.lock().unwrap().scripts.last().unwrap());
    assert_eq!(lines.len(), super::MAX_ACTIVE_LINES);
    assert!(lines[0].ends_with(",,line-6"));
    assert!(lines[63].ends_with(",,line-69"));

    // Reset and test 16 KiB UTF-8 char-boundary truncation with multi-byte chars (3-byte '€').
    subs.reset();
    let big = "€".repeat(10_000); // 30,000 bytes
    subs.push(&pkt(0, 5000, big.as_bytes())).unwrap();
    subs.draw(0, (1280, 720)).unwrap();
    let scripts = rec.lock().unwrap();
    let last = scripts.scripts.last().unwrap();
    let lines = dialogue_lines(last);
    let text = lines[0].splitn(10, ',').nth(9).unwrap();
    assert!(text.len() <= super::MAX_LINE_BYTES);
    assert!(!text.contains('\u{FFFD}'));
    assert!(text.chars().all(|c| c == '€'));
    assert_eq!(text.len(), (super::MAX_LINE_BYTES / 3) * 3);
}

#[test]
fn txt_d03_caching_and_resize() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();

    // Empty draw does not call renderer.
    let pic = subs.draw(0, (1920, 1080)).unwrap();
    assert!(!pic.changed);
    assert_eq!(rec.lock().unwrap().scripts.len(), 0);

    // Zero size does not call renderer.
    subs.push(&pkt(1000, 3000, b"Hello")).unwrap();
    let pic = subs.draw(1_000_000, (0, 1080)).unwrap();
    assert!(pic.images.is_empty());
    assert_eq!(rec.lock().unwrap().scripts.len(), 0);

    // First valid draw calls renderer once.
    let pic = subs.draw(1_000_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert_eq!(pic.canvas, (1920, 1080));
    assert_eq!(rec.lock().unwrap().scripts.len(), 1);

    // Same time / advancing time before expiry does not call renderer.
    let pic = subs.draw(2_000_000, (1920, 1080)).unwrap();
    assert!(!pic.changed);
    assert_eq!(rec.lock().unwrap().scripts.len(), 1);

    // Size change triggers a new script with the new PlayResX/PlayResY.
    let pic = subs.draw(2_500_000, (1280, 720)).unwrap();
    assert!(pic.changed);
    assert_eq!(pic.canvas, (1280, 720));
    assert_eq!(rec.lock().unwrap().scripts.len(), 2);
    assert!(rec.lock().unwrap().scripts[1].contains("PlayResX: 1280\nPlayResY: 720\n"));

    // Renderer error propagates and clears page.
    rec.lock().unwrap().fail = true;
    assert_eq!(
        subs.draw(3_000_000, (640, 360)).err(),
        Some(Error::Foreign("boom".into()))
    );
}

#[test]
fn txt_d04_script_structure_and_style() {
    let style = TextStyle {
        font: "My,Font\nEvil".into(),
        size: 0.05,
        bold: true,
        color: [0x11, 0x22, 0x33, 0xFF],
        outline: 0.004,
        outline_color: [0, 0, 0, 255],
        shadow: 0.002,
        background: Some([0x10, 0x20, 0x30, 0x80]),
        margin: 0.05,
    };
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, style).unwrap();
    subs.push(&pkt(0, 1000, b"Test")).unwrap();
    subs.draw(0, (1000, 1000)).unwrap();

    let s = &rec.lock().unwrap().scripts[0];
    assert!(s.contains("[Script Info]\nScriptType: v4.00+\nPlayResX: 1000\nPlayResY: 1000\nWrapStyle: 0\nScaledBorderAndShadow: yes\n"));
    // Font sanitized, bold=-1, BorderStyle=3, Shadow=0.00, MarginL=50, MarginR=50, MarginV=50.
    // Primary: [0x11, 0x22, 0x33, 0xFF] -> &H00332211
    // Bg: [0x10, 0x20, 0x30, 0x80] -> alpha 255-128 = 127 = 0x7F -> &H7F302010
    assert!(s.contains(
        "Style: Default,My Font Evil,50,&H00332211,&H00332211,&H7F302010,&H7F302010,-1,0,0,0,100,100,0,0,3,4.00,0.00,2,50,50,50,1\n"
    ));
}

#[test]
fn txt_d05_escaping_and_no_injection() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    // Braces, backslashes before N/n/h, empty line, CRLF, NUL, attempted Dialogue injection.
    subs.push(&pkt(
        0,
        2000,
        b"{unclosed and {music}\r\n\r\nC:\\New\\n\\h\0\nDialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,Injected",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let scripts = rec.lock().unwrap();
    let lines = dialogue_lines(&scripts.scripts[0]);
    assert_eq!(lines.len(), 1);
    let expected = concat!(
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,",
        "(unclosed and (music)\\N\\h\\NC:\\\u{2060}New\\\u{2060}n\\\u{2060}h\u{FFFD}\\N",
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,Injected"
    );
    assert_eq!(lines[0], expected);
}

#[test]
fn txt_d06_explicit_override_values() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    subs.push(&pkt(
        0,
        2000,
        b"<b></b><font color=\"#ff0000\">red</font> normal",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    // Empty <b></b> emits nothing; closing </font> writes full default colour &HFFFFFF&, never {\c}.
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,{\\1c&H0000FF&}red{\\1c&HFFFFFF&} normal"
    );
}

#[test]
fn txt_d07_srt_tags_and_colors() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    // Interleaved end tags, upper/lower case, named + hex colors, unknown tags, a < b.
    subs.push(&pkt(
        0,
        2000,
        b"<B><I>both</b> only-i</I> <u>u</u> <s>s</s> <FONT COLOR=\"yellow\">y</font> <foo>a < b</foo>",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,\
         {\\b1\\i1}both{\\b0} only-i{\\i0} {\\u1}u{\\u0} {\\s1}s{\\s0} \
         {\\1c&H00FFFF&}y{\\1c&HFFFFFF&} <foo>a < b</foo>"
    );
}

#[test]
fn txt_d08_srt_override_blocks() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    subs.push(&pkt(
        0,
        2000,
        b"Hello {\\i1}world {\\an8}top {\\an1}ignored {\\unclosed",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,{\\an8}Hello world top ignored (\\\u{2060}unclosed"
    );
}

#[test]
fn txt_d09_vtt_side_data_and_ignored() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
    subs.push(&vtt_pkt(
        0,
        2000,
        b"Hello",
        "vertical:rl region:r1 align:left",
        "cue-id-ignored",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,{\\an1}Hello"
    );
}

#[test]
fn txt_d10_vtt_tags_ruby_and_timestamps() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
    subs.push(&pkt(
        0,
        2000,
        b"<v Speaker><b>bold</b> <i>it</i> <u>un</u> <lang ja><ruby>\xe6\xbc\xa2<rt>\xe3\x81\x8b\xe3\x82\x93</ruby></lang> <00:01.234>after <unknown>ok</unknown></v>",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines0 = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines0[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,\
         {\\b1}bold{\\b0} {\\i1}it{\\i0} {\\u1}un{\\u0} 漢(かん) {\\alpha&HFF&}after ok"
    );
    assert_eq!(subs.next_change(), Some(1_234_000));

    subs.draw(1_234_000, (1920, 1080)).unwrap();
    let lines1 = dialogue_lines(&rec.lock().unwrap().scripts[1]);
    assert_eq!(
        lines1[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,\
         {\\b1}bold{\\b0} {\\i1}it{\\i0} {\\u1}un{\\u0} 漢(かん) after ok"
    );
}

#[test]
fn vtt_inline_timestamps_reveal_words_in_sequence() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
    subs.push(&pkt(1000, 4000, b"One <00:01.000>two <00:00:02.500>three"))
        .unwrap();

    subs.draw(1_500_000, (1920, 1080)).unwrap();
    assert_eq!(
        dialogue_lines(&rec.lock().unwrap().scripts[0])[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,One {\\alpha&HFF&}two three"
    );
    assert_eq!(subs.next_change(), Some(2_000_000));

    subs.draw(2_000_000, (1920, 1080)).unwrap();
    assert_eq!(
        dialogue_lines(&rec.lock().unwrap().scripts[1])[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,One two {\\alpha&HFF&}three"
    );
    assert_eq!(subs.next_change(), Some(3_500_000));

    subs.draw(3_500_000, (1920, 1080)).unwrap();
    assert_eq!(
        dialogue_lines(&rec.lock().unwrap().scripts[2])[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,One two three"
    );
    assert_eq!(subs.next_change(), Some(5_000_000));
}

#[test]
fn txt_d11_vtt_default_color_classes() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
    subs.push(&pkt(
        0,
        2000,
        b"<c.yellow.bg_blue.magenta.bg_black>cascade</c> <c.lime>g</c> <c.cyan>c</c> <c.red>r</c> <c.blue>b</c> <c.white>w</c> <c.black>k</c>",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    // yellow overridden by magenta (&HFF00FF&), bg_blue overridden by bg_black (&H000000& = default outline, so no \3c needed!).
    assert!(lines[0].contains("{\\1c&HFF00FF&}cascade{\\1c&HFFFFFF&}"));
    assert!(lines[0].contains("{\\1c&H00FF00&}g{\\1c&HFFFFFF&}"));
    assert!(lines[0].contains("{\\1c&HFFFF00&}c{\\1c&HFFFFFF&}"));
    assert!(lines[0].contains("{\\1c&H0000FF&}r{\\1c&HFFFFFF&}"));
    assert!(lines[0].contains("{\\1c&HFF0000&}b{\\1c&HFFFFFF&}"));
    assert!(lines[0].contains("{\\1c&H000000&}k"));

    // Also test non-default bg_blue emits \3c and restores default outline colour.
    subs.reset();
    subs.push(&pkt(0, 2000, b"<c.yellow.bg_blue>hi</c> end"))
        .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines = dialogue_lines(rec.lock().unwrap().scripts.last().unwrap());
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,\
         {\\1c&H00FFFF&\\3c&HFF0000&}hi{\\1c&HFFFFFF&\\3c&H000000&} end"
    );
}

#[test]
fn txt_d12_vtt_char_references() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
    subs.push(&pkt(
        0,
        2000,
        b"a &amp; b &lt; c &gt; d&nbsp;e &#65; &#x42; &#0; &unknown; &bare",
    ))
    .unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,a & b < c > d\u{00A0}e A B \u{FFFD} &unknown; &bare"
    );
}

#[test]
fn txt_d13_vtt_cue_settings() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();

    // 1. line percentage (start) + position + size + align:left
    subs.push(&vtt_pkt(
        0,
        2000,
        b"TopLeft",
        "line:10% position:20%,line-left size:40% align:left",
        "",
    ))
    .unwrap();
    // 2. line percentage (center)
    subs.push(&vtt_pkt(
        100,
        2000,
        b"Middle",
        "line:50%,center align:center",
        "",
    ))
    .unwrap();
    // 3. line number (positive = from top, negative = from bottom)
    subs.push(&vtt_pkt(200, 2000, b"Line0", "line:0 align:right", ""))
        .unwrap();
    subs.push(&vtt_pkt(300, 2000, b"LineNeg2", "line:-2", ""))
        .unwrap();

    subs.draw(500_000, (1000, 1000)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(lines.len(), 4);
    // 1. x_start=20% (200), x_end=60% (mr=400), y=10% (100), align=7
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,200,400,100,,{\\an7}TopLeft"
    );
    // 2. middle: \an5\pos(500,500)
    assert_eq!(
        lines[1],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,{\\an5\\pos(500,500)}Middle"
    );
    // 3. line:0 right: \an9, mv=1 (clamped from 0 so it doesn't inherit Style MarginV)
    assert_eq!(
        lines[2],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,1,,{\\an9}Line0"
    );
    // 4. line:-2 center: \an2, mv = 1 * (53*1.2) + 50 = 64 + 50 = 114
    assert_eq!(
        lines[3],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,114,,{\\an2}LineNeg2"
    );
}

#[test]
fn txt_d14_plain_ass() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::Ass), r, TextStyle::default()).unwrap();

    // Drawing-only packet is skipped.
    subs.push(&pkt(
        0,
        2000,
        b"0,0,Default,,0,0,0,,{\\p1}m 0 0 l 100 0 100 100{\\p0}",
    ))
    .unwrap();
    // Fewer than 8 commas is skipped.
    subs.push(&pkt(100, 2000, b"too,few,commas")).unwrap();
    // Normal ASS packet with overrides, commas in text, \N, \n, \h, and inline drawing skipped.
    subs.push(&pkt(
        200,
        2000,
        b"1,0,Default,Bob,0,0,0,,{\\an8\\c&H00FF00&}Hello, world!\\NSecond\\nThird\\hword{\\p1}m 0 0{\\p0}!",
    ))
    .unwrap();

    subs.draw(500_000, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0],
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,Hello, world!\\NSecond\\NThird word!"
    );
}

#[test]
fn txt_d15_line_breaks_at_the_end() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    subs.push(&pkt(0, 100, b"<i>One\nTwo</i>\r\n<b> \n</b>\n"))
        .unwrap();
    subs.push(&pkt(200, 100, b"<i> </i>\n")).unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    assert!(subs.draw(200_000, (1920, 1080)).unwrap().images.is_empty());
    let scripts = &rec.lock().unwrap().scripts;
    assert_eq!(scripts.len(), 1);
    assert_eq!(
        dialogue_lines(&scripts[0]),
        ["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,{\\i1}One\\NTwo"]
    );
}

#[test]
fn text_style_defaults_and_reset() {
    let d = TextStyle::default();
    assert_eq!(d.font, "sans-serif");
    assert_eq!(d.size, 0.053);
    assert!(!d.bold);
    assert_eq!(d.color, [255, 255, 255, 255]);
    assert_eq!(d.outline, 0.0028);
    assert_eq!(d.outline_color, [0, 0, 0, 255]);
    assert_eq!(d.shadow, 0.0009);
    assert_eq!(d.background, None);
    assert_eq!(d.margin, 0.05);

    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, d).unwrap();
    subs.push(&pkt(0, 5000, b"Before reset")).unwrap();
    let pic = subs.draw(1_000_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert_eq!(pic.images.len(), 1);

    subs.reset();
    assert_eq!(subs.next_change(), None);
    let pic = subs.draw(2_000_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert!(pic.images.is_empty());

    subs.push(&pkt(3000, 2000, b"After reset")).unwrap();
    let pic = subs.draw(3_000_000, (1920, 1080)).unwrap();
    assert!(pic.changed);
    assert_eq!(rec.lock().unwrap().scripts.len(), 2);
}

#[test]
fn vtt_extreme_settings_stay_inside() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
    subs.push(&vtt_pkt(
        0,
        2000,
        b"ZeroPos",
        "position:0% size:0% line:100%,center",
        "",
    ))
    .unwrap();
    subs.push(&vtt_pkt(100, 2000, b"HugeLine", "line:999", ""))
        .unwrap();
    subs.push(&vtt_pkt(200, 2000, b"NegLine", "line:-999", ""))
        .unwrap();
    // Tiny canvas must never panic.
    subs.draw(500_000, (10, 10)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(lines.len(), 3);
}

#[test]
fn ass_zero_duration_dropped_and_bare_p_ends_drawing() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::Ass), r, TextStyle::default()).unwrap();

    // Duration 0 on ASS must yield no cue (not 5 s default).
    subs.push(&pkt(0, 0, b"0,0,Default,,0,0,0,,HiddenTemplate"))
        .unwrap();
    // Bare `\p` ends drawing mode just like `\p0`.
    subs.push(&pkt(
        100,
        2000,
        b"1,0,Default,,0,0,0,,{\\p1}m 0 0 l 10 10{\\p}Visible",
    ))
    .unwrap();
    subs.draw(500_000, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines,
        vec!["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,Visible"]
    );
}

#[test]
fn ass_codec_private_events_lifted() {
    let (r, rec) = fake_renderer();
    let mut t = track(CodecId::Ass);
    t.codec.extradata = b"[Script Info]\nTitle: Test\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,FromHeader\n"
        .to_vec();
    let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();

    assert!(subs.draw(500_000, (1920, 1080)).unwrap().images.is_empty());
    subs.draw(2_000_000, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines,
        vec!["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,FromHeader"]
    );
    assert!(
        subs.draw(4_000_000, (1920, 1080))
            .unwrap()
            .images
            .is_empty()
    );
}

#[test]
fn ass_codec_private_and_packet_duplicate_suppressed() {
    let (r, rec) = fake_renderer();
    let mut t = track(CodecId::Ass);
    t.codec.extradata = b"[Script Info]\nTitle: Test\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,SameLine\n"
        .to_vec();
    let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
    // Push the exact same dialogue line as a Matroska ASS packet (1.0s..3.5s).
    subs.push(&pkt(1000, 2500, b"1,0,Default,,0,0,0,,SameLine"))
        .unwrap();
    subs.draw(2_000_000, (1920, 1080)).unwrap();
    let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
    assert_eq!(
        lines,
        vec!["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,SameLine"]
    );
}

#[test]
fn srt_windows_code_page_recovery() {
    // CP1252 "café" (0xE9) with no language tag.
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    subs.push(&pkt(0, 2000, b"caf\xe9")).unwrap();
    subs.draw(500_000, (1920, 1080)).unwrap();
    assert_eq!(
        dialogue_lines(&rec.lock().unwrap().scripts[0]),
        vec!["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,café"]
    );

    // CP1251 "Привет" with language = "rus".
    let (r, rec) = fake_renderer();
    let mut t = track(CodecId::SubRip);
    t.language = Some("rus".into());
    let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
    subs.push(&pkt(0, 2000, &[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]))
        .unwrap();
    subs.draw(500_000, (1920, 1080)).unwrap();
    assert_eq!(
        dialogue_lines(&rec.lock().unwrap().scripts[0]),
        vec!["Dialogue: 0,0:00:00.00,9:59:59.99,Default,,0,0,0,,Привет"]
    );
}

#[test]
fn vtt_style_blocks_apply_custom_classes() {
    let (r, rec) = fake_renderer();
    let mut t = track(CodecId::WebVtt);
    t.codec.extradata = b"WEBVTT\n\nSTYLE\n::cue(.speaker) {\n  color: #ff8800;\n  font-weight: bold;\n  font-style: italic;\n}\n\n"
        .to_vec();
    let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
    subs.push(&pkt(0, 2000, b"<c.speaker>Alert</c>")).unwrap();
    subs.draw(500_000, (1920, 1080)).unwrap();
    let line = &dialogue_lines(&rec.lock().unwrap().scripts[0])[0];
    assert!(line.contains("\\b1"), "expected bold in {line}");
    assert!(line.contains("\\i1"), "expected italic in {line}");
    assert!(line.contains("\\1c&H0088FF&"), "expected orange in {line}");
    assert!(line.contains("Alert"));
}

/// IMG-D08. Lines in the header of the track aren't sent again after a seek.
#[test]
fn header_lines_survive_reset() {
    let (r, _) = fake_renderer();
    let mut t = track(CodecId::Ass);
    t.codec.extradata =
        b"[Events]\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,FromHeader\n".to_vec();
    let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
    for _ in 0..3 {
        assert_eq!(subs.next_change(), Some(1_000_000));
        assert_eq!(subs.draw(2_000_000, (1920, 1080)).unwrap().images.len(), 1);
        subs.push(&pkt(5000, 1000, b"0,0,Default,,0,0,0,,Pushed"))
            .unwrap();
        subs.reset();
        assert!(subs.draw(0, (1920, 1080)).unwrap().changed);
    }
    assert!(
        subs.draw(5_500_000, (1920, 1080))
            .unwrap()
            .images
            .is_empty()
    );
}

/// IMG-D07. The clock was ahead, and a line has come and gone since the time that it goes back to.
#[test]
fn late_clock_shows_what_was_there() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    for (start, duration, text) in [
        (0, 10_000, "AAA"),
        (5500, 10_000, "CCC"),
        (6000, 1000, "BBB"),
    ] {
        subs.push(&pkt(start, duration, text.as_bytes())).unwrap();
    }
    let mut shown = |ms: i64| {
        subs.draw(ms * 1000, (1920, 1080)).unwrap();
        let script = rec.lock().unwrap().scripts.last().unwrap().clone();
        ["AAA", "BBB", "CCC"].map(|t| script.contains(t))
    };
    assert_eq!(shown(8000), [true, false, true]);
    assert_eq!(shown(6500), [true, true, true]);
    assert_eq!(shown(7500), [true, false, true]);
    assert_eq!(shown(6990), [true, true, true]);
}

/// IMG-D07. The same for the words of one line.
#[test]
fn words_are_hidden_again_when_time_goes_back() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
    subs.push(&pkt(0, 9000, b"One <00:02.000>two")).unwrap();
    for (ms, hidden) in [(3000, false), (1500, true), (2500, false)] {
        subs.draw(ms * 1000, (1920, 1080)).unwrap();
        let script = rec.lock().unwrap().scripts.last().unwrap().clone();
        assert_eq!(script.contains(r"\alpha&HFF&"), hidden, "{ms}");
    }
}

/// IMG-D07. After any steps in time the lines are those that belong there.
#[test]
fn any_way_leads_to_the_same_lines() {
    let (r, rec) = fake_renderer();
    let mut subs = Subtitles::text(&track(CodecId::SubRip), r, TextStyle::default()).unwrap();
    let cues: Vec<(i64, i64)> = (0..500).map(|i| (i * 97, 1 + i * i % 1009)).collect();
    for (i, &(start, length)) in cues.iter().enumerate() {
        subs.push(&pkt(start, length, format!("<{i}>").as_bytes()))
            .unwrap();
    }
    let mut ms = 0;
    for i in 0..3000i64 {
        // Mostly small steps, in both directions.
        ms = (ms
            + if i % 50 == 0 {
                i * 37
            } else {
                i * i % 201 - 100
            })
        .rem_euclid(49_000);
        let images = !subs.draw(ms * 1000, (100, 100)).unwrap().images.is_empty();
        let expected: Vec<_> = (0..cues.len())
            .filter(|&i| cues[i].0 <= ms && ms < cues[i].0 + cues[i].1)
            .map(|i| format!("<{i}>"))
            .collect();
        assert_eq!(images, !expected.is_empty(), "{ms}");
        if images {
            let lines = dialogue_lines(rec.lock().unwrap().scripts.last().unwrap());
            let got: Vec<_> = lines
                .iter()
                .map(|l| l.split_once(",,0,0,0,,").unwrap().1)
                .collect();
            assert_eq!(got, expected, "{ms}");
        }
    }
}

#[test]
fn css_colours_need_ascii() {
    for colour in ["#€€", "#aé", "#€€aa", "#+1+2+3"] {
        let (r, rec) = fake_renderer();
        let mut t = track(CodecId::WebVtt);
        t.codec.extradata =
            format!("WEBVTT\n\nSTYLE\n::cue(.a) {{ color: {colour}; }}\n").into_bytes();
        let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
        subs.push(&pkt(0, 2000, b"<c.a>Word</c>")).unwrap();
        subs.draw(0, (1920, 1080)).unwrap();
        let lines = dialogue_lines(&rec.lock().unwrap().scripts[0]);
        assert!(lines[0].ends_with(",,Word"), "{colour}: {}", lines[0]);
    }
}

/// The words of one packet as they are drawn.
fn words(codec: CodecId, language: Option<&str>, data: &[u8]) -> String {
    let (r, rec) = fake_renderer();
    let mut t = track(codec);
    t.language = language.map(Into::into);
    let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
    subs.push(&pkt(0, 2000, data)).unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    let line = dialogue_lines(&rec.lock().unwrap().scripts[0]).remove(0);
    line.split_once("0,0,0,,").unwrap().1.to_owned()
}

/// TXT-D17.
#[test]
fn txt_d17_vietnamese_page() {
    assert_eq!(
        words(
            CodecId::SubRip,
            Some("vie"),
            b"\xdc\xdd\xde\xec\xfc\xfd\xfe\xd0\x80"
        ),
        "Ü\u{1af}\u{303}\u{301}ü\u{1b0}₫Đ€"
    );
}

/// TXT-D17. A damaged byte doesn't make UTF-8 an old code page.
#[test]
fn txt_d17_damaged_utf8_stays_utf8() {
    let damaged = ["Привет, ".as_bytes(), b"\xd0", "как дела".as_bytes()].concat();
    assert_eq!(
        words(CodecId::SubRip, Some("rus"), &damaged),
        "Привет, \u{fffd}как дела"
    );
    let ass = [b"0,0,Default,,0,0,0,,", &damaged[..]].concat();
    assert_eq!(words(CodecId::Ass, None, &ass), "Привет, \u{fffd}как дела");
}

/// TXT-D18.
#[test]
fn txt_d18_hidden_words_stay_hidden() {
    let (r, rec) = fake_renderer();
    let style = TextStyle {
        background: Some([0, 0, 0, 128]),
        ..TextStyle::default()
    };
    let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, style).unwrap();
    subs.push(&pkt(0, 9000, b"One <00:02.000>two <c.bg_red>three</c>"))
        .unwrap();
    subs.draw(1_000_000, (1920, 1080)).unwrap();
    subs.draw(2_000_000, (1920, 1080)).unwrap();
    let scripts = &rec.lock().unwrap().scripts;
    let hidden = &dialogue_lines(&scripts[0])[0];
    let (_, after) = hidden.split_once(r"\alpha&HFF&").unwrap();
    assert!(after.contains("two") && after.contains("three"));
    for visible in [r"\1a", r"\3a", r"\4a", r"\alpha"] {
        assert!(!after.contains(visible), "{hidden}");
    }
    let shown = &dialogue_lines(&scripts[1])[0];
    assert!(
        shown.contains(r"\3c&H0000FF&\3a&H00&") && !shown.contains("HFF&}"),
        "{shown}"
    );
}

/// TXT-D16. Refused are times that don't fit and those that aren't times.
#[test]
fn txt_d16_header_times() {
    for (start, end, there) in [
        ("0:00:01.00", "0:00:03.00", true),
        ("0:00:01.00", "9223372036854775807:00:00.00", false),
        ("0:00:01.00", "2562047788015:12:55.00", false),
        ("0:9223372036854775807:00.00", "1:00:00.00", false),
        ("0:00:61.00", "0:02:00.00", false),
        ("0:60:00.00", "2:00:00.00", false),
        ("-1:00:00.00", "0:00:03.00", false),
        ("0:00:01.-5", "0:00:03.00", false),
    ] {
        let (r, _) = fake_renderer();
        let mut t = track(CodecId::Ass);
        t.codec.extradata =
            format!("[Events]\nDialogue: 0,{start},{end},Default,,0,0,0,,Line\n").into_bytes();
        let subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
        assert_eq!(subs.next_change().is_some(), there, "{start} {end}");
    }
}

/// TXT-D16. Lines in the header get the same code page as the packets.
#[test]
fn txt_d16_header_code_page() {
    let (r, rec) = fake_renderer();
    let mut t = track(CodecId::Ass);
    t.language = Some("rus".into());
    t.codec.extradata =
        b"[Events]\nDialogue: 0,0:00:00.00,0:00:03.00,Default,,0,0,0,,\xcf\xf0\xe8\xe2\xe5\xf2\r\n"
            .to_vec();
    let mut subs = Subtitles::text(&t, r, TextStyle::default()).unwrap();
    subs.draw(0, (1920, 1080)).unwrap();
    assert!(rec.lock().unwrap().scripts[0].contains(",,Привет\n"));
}

/// SUB-D27. A word time counts from the start of its cue, so it moves with the cue.
#[test]
fn vtt_word_times_move_with_the_cue() {
    for shift in [0, 100_000] {
        let (r, _) = fake_renderer();
        let mut subs = Subtitles::text(&track(CodecId::WebVtt), r, TextStyle::default()).unwrap();
        subs.push(&pkt(1000 + shift, 4000, b"One <00:02.000>two"))
            .unwrap();
        subs.draw((1500 + shift) * 1000, (1920, 1080)).unwrap();
        assert_eq!(subs.next_change(), Some((3000 + shift) * 1000));
    }
}
