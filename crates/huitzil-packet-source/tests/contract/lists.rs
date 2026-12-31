// SPDX-License-Identifier: MPL-2.0
use super::*;
fn quick(start_us: i64) -> Config {
    Config {
        list_wait_ms: 15,
        start_us,
        ..Config::new()
    }
}
#[test]
fn growth_and_end() {
    let mut script = Script::vod("fmp4");
    let first = script.growing(1);
    let last = script.growing(3);
    let mut ended = last.clone();
    ended.extend_from_slice(b"#EXT-X-ENDLIST\n");
    script.lists = [first.clone(), first, last.clone(), last, ended].into();
    let s = Session::new(script, quick(0));
    assert_eq!(s.info().unwrap().duration_us, i64::MIN);
    assert_eq!(s.drain().1, END);
    assert!(s.ctx.lock().reloads >= 5)
}
#[test]
fn past_list() {
    for growing in [true, false] {
        let mut script = Script::vod("fmp4");
        if growing {
            let list = script.growing(3);
            script.lists.push_back(list)
        }
        let s = Session::new(script, quick(10_000_000));
        assert!(s.info().unwrap().list_position_us >= 3_900_000);
        assert_eq!(s.drain().1, if growing { STALLED } else { END })
    }
}
#[test]
fn failures() {
    for (k, seq, code) in [(1, 0, -1), (2, 0, -123), (3, 1, -9999999999)] {
        let mut script = Script::vod("fmp4");
        script.fail = Some((k, seq, code));
        let s = Session::new(script, quick(0));
        if k == 3 {
            s.info().unwrap();
            let (packets, e) = s.drain();
            assert!(!packets.is_empty());
            assert_eq!(e, NETWORK)
        } else {
            assert_eq!(s.info().err(), Some(NETWORK))
        }
        assert_eq!(s.state().net_error, code);
        if k == 3 {
            s.ctx.lock().fail = None;
            s.seek(0, 0).unwrap();
            assert_eq!(s.drain().1, END)
        }
    }
}
#[test]
fn low_rate_adts() {
    let mut script = Script::vod("ts");
    for (name, data) in &mut script.files {
        if name.ends_with(".ts") {
            for i in 0..data.len() - 2 {
                if data[i..i + 3] == [0xff, 0xf1, 0x50] {
                    data[i + 2] = 0x58;
                }
            }
        }
    }
    let s = Session::new(script, quick(0));
    assert_eq!(s.info().err(), Some(UNSUPPORTED));
    assert_eq!(s.state().queued_bytes, 0);
}
#[test]
fn empty_tail() {
    for (ts, n) in [(true, 0), (true, 564), (false, 0), (false, 24)] {
        for (from, start, expected) in [
            (2, 0, END),
            (2, 4_500_000, EMPTY),
            (2, 10_000_000, EMPTY),
            (0, 0, EMPTY),
        ] {
            let mut script = if ts {
                Script::vod("ts")
            } else {
                Script::vod("fmp4")
            };
            for k in from..3 {
                let key = format!("seg{k}.{}", if ts { "ts" } else { "m4s" });
                script.files.get_mut(&key).unwrap().truncate(n)
            }
            let s = Session::new(script, quick(start));
            let code = match s.info() {
                Ok(_) => s.drain().1,
                Err(e) => e,
            };
            assert_eq!(code, expected, "{ts} {n} {from} {start}")
        }
    }
}
#[test]
fn changed_setup() {
    let mut script = Script::vod("fmp4");
    let mut init = script.files["init.mp4"].clone();
    let avcc = init.windows(4).position(|b| b == b"avcC").unwrap();
    init[avcc + 7] ^= 1;
    let avc = init.windows(4).position(|b| b == b"avc1").unwrap();
    init[avc + 28..avc + 30].copy_from_slice(&320u16.to_be_bytes());
    script.files.insert("other.mp4".into(), init);
    let list = String::from_utf8(script.files["index.m3u8"].clone())
        .unwrap()
        .replace(
            "seg0.m4s\n",
            "seg0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"other.mp4\"\n",
        );
    script.lists.push_back(list.into_bytes());
    let s = Session::new(script, quick(0));
    s.info().unwrap();
    let t = s.track(0);
    let mut changes = 0;
    loop {
        match s.read() {
            Ok(p) => {
                if p.new_extradata_size > 0 {
                    assert_eq!(p.new_extradata_size, t.extradata_size);
                    // SAFETY: both records live until the next read and have at least four bytes.
                    unsafe { assert_eq!(*p.new_extradata.add(3), *t.extradata.add(3) ^ 1) }
                    changes += 1
                }
                sample(p);
            }
            Err(END) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(changes, 1)
}
#[test]
fn low_rate() {
    let mut script = Script::vod("fmp4");
    let init = script.files.get_mut("init.mp4").unwrap();
    // The rest of the setup would say that there is no SBR.
    assert_eq!(init[0x43e..0x443], [0x12, 0x08, 0x56, 0xe5, 0]);
    init[0x43e..0x443].copy_from_slice(&[0x13, 0x08, 0, 0, 0]);
    let s = Session::new(script, quick(0));
    assert_eq!(s.info().err(), Some(UNSUPPORTED));
    assert_eq!(s.state().queued_bytes, 0)
}
// An explicit HE-AAC configuration (24 kHz core, 48 kHz output) decides the rate, not the sample entry.
// The second configuration has a reserved output rate.
#[test]
fn explicit_sbr_rate() {
    for (rates, expected) in [(0x09, Ok(48_000)), (0x0e, Err(UNSUPPORTED))] {
        let mut script = Script::vod("fmp4");
        let init = script.files.get_mut("init.mp4").unwrap();
        assert_eq!(init[0x43e..0x443], [0x12, 0x08, 0x56, 0xe5, 0]);
        init[0x43e..0x443].copy_from_slice(&[0x2b, rates, 0x88, 0, 0]);
        let s = Session::new(script, quick(0));
        assert_eq!(s.info().map(|_| s.track(1).sample_rate), expected);
    }
}
/// The same setup, but with SBR named after the plain part.
#[test]
fn sbr_named_after_the_plain_part() {
    for (last, expected) in [(0x98, 48_000), (0, 24_000)] {
        let mut script = Script::vod("fmp4");
        let init = script.files.get_mut("init.mp4").unwrap();
        init[0x43e..0x443].copy_from_slice(&[0x13, 0x08, 0x56, 0xe5, last]);
        let s = Session::new(script, quick(0));
        assert_eq!(s.info().map(|_| s.track(1).sample_rate), Ok(expected));
    }
}
#[test]
fn slow_reload() {
    let mut script = Script::vod("fmp4");
    let list = script.growing(1);
    let mut ended = list.clone();
    ended.extend_from_slice(b"#EXT-X-ENDLIST\n");
    script.lists = [list.clone(), list.clone(), list, ended].into();
    script.outage = 3;
    let s = Session::new(
        script,
        Config {
            list_wait_ms: 5,
            ..Config::new()
        },
    );
    s.info().unwrap();
    assert_eq!(s.drain().1, END);
}
#[test]
fn growing_empty_end() {
    let mut script = Script::vod("fmp4");
    script.files.get_mut("seg2.m4s").unwrap().clear();
    let list = script.growing(3);
    let mut ended = list.clone();
    ended.extend_from_slice(b"#EXT-X-ENDLIST\n");
    script.lists = [list.clone(), list, ended].into();
    let s = Session::new(script, quick(10_000_000));
    assert_eq!(s.info().err(), Some(EMPTY))
}
#[test]
fn failed_seek_recovers() {
    let s = Session::new(
        Script::vod("fmp4"),
        Config {
            queue_bytes: 1,
            ..Config::new()
        },
    );
    s.info().unwrap();
    s.ctx.lock().fail_open = Some((3, 2, -87));
    assert_eq!(s.seek(4_500_000, 0), Err(NETWORK));
    assert_eq!(s.state().net_error, -87);
    assert_eq!(s.read().err(), Some(NETWORK));
    s.ctx.lock().fail_open = None;
    assert!(s.seek(0, 0).is_ok());
    assert_eq!(s.drain().1, END)
}

#[test]
fn ac3_without_setup() {
    let mut script = Script::vod("ts");
    script.files.insert(
        "seg0.ts".into(),
        std::fs::read("../huitzil-container/tests/fixtures/ts/ts_hevc_ac3.ts").unwrap(),
    );
    let mut list = script.growing(1);
    list.extend_from_slice(b"#EXT-X-ENDLIST\n");
    script.lists.push_back(list);
    let s = Session::new(script, quick(0));
    s.info().unwrap();
    let t = s.track(1);
    assert_eq!((t.codec, t.packaging, t.extradata_size), (17, 0, 0));
    assert!(t.extradata.is_null());
    let (packets, end) = s.drain();
    assert_eq!(end, END);
    assert!(packets.iter().any(|p| p.0 == 1))
}

#[test]
fn audio_before_keyframe() {
    let mut script = Script::vod("fmp4");
    // Mark both opening fragments' first video samples as non-sync.
    // The audio passes two seconds before the third fragment's sync sample.
    for name in ["seg0.m4s", "seg1.m4s"] {
        let data = script.files.get_mut(name).unwrap();
        let trun = data.windows(4).position(|b| b == b"trun").unwrap();
        assert_ne!(data[trun + 7] & 4, 0);
        data[trun + 17] |= 1;
    }
    let s = Session::new(script, quick(0));
    let info = s.info().unwrap();
    assert!(info.list_position_us >= 3_900_000);
    let t = s.track(1);
    let (packets, end) = s.drain();
    assert_eq!(end, END);
    assert!(packets.iter().any(|p| p.0 == 0 && p.1 & 1 != 0));
    assert!(packets.iter().any(|p| p.0 == 1));
    for p in packets.iter().filter(|p| p.0 == 1) {
        assert!(
            (p.2 + p.4) * i64::from(t.tb_num) * 1_000_000 / i64::from(t.tb_den) > info.landed_us
        )
    }
}

#[test]
fn playlist_line_limit() {
    let mut script = Script::vod("fmp4");
    let mut list = b"#EXTM3U\n#".to_vec();
    list.extend(std::iter::repeat_n(b'a', 65536));
    list.push(b'\n');
    script.lists.push_back(list);
    let s = Session::new(script, quick(0));
    assert_eq!(s.info().err(), Some(UNSUPPORTED))
}

/// A server that converts from the middle numbers its first segment accordingly. That is no live channel.
#[test]
fn untyped_list_starts_at_its_first_segment() {
    let mut script = Script::vod("fmp4");
    let renumber = |list: Vec<u8>| {
        String::from_utf8(list)
            .unwrap()
            .replace("#EXT-X-PLAYLIST-TYPE:EVENT\n", "")
            .replace("SEQUENCE:0", "SEQUENCE:7")
            .into_bytes()
    };
    let all = script.growing(3);
    let mut ended = renumber(all.clone());
    ended.extend_from_slice(b"#EXT-X-ENDLIST\n");
    script.lists = [renumber(all), ended].into();
    let plain = Session::new(Script::vod("fmp4"), quick(0));
    plain.info().unwrap();
    let s = Session::new(script, quick(0));
    s.info().unwrap();
    assert_eq!(s.drain(), plain.drain());
}

/// PKS-D24. What the open read is where the film begins, so no segment and no list is asked for twice.
#[test]
fn opening_at_the_start_asks_once() {
    for kind in ["fmp4", "ts"] {
        let film = |first: u64, ended: bool, tag: &str| {
            let mut script = Script::film(kind);
            let list = snapshot(&script.files["index.m3u8"], 0, 8, ended);
            let list = String::from_utf8(list)
                .unwrap()
                .replace("SEQUENCE:100", &format!("SEQUENCE:{first}"))
                .replace("#EXT-X-TARGET", &format!("{tag}#EXT-X-TARGET"));
            script.lists = [list.into_bytes()].into();
            let s = Session::new(script, quick(0));
            s.info().unwrap();
            let packets = s.drain().0;
            let g = s.ctx.lock();
            assert_eq!(
                g.media,
                (first..first + 8).map(|k| (0, k)).collect::<Vec<_>>()
            );
            let last = g
                .requests
                .iter()
                .rposition(|r| !r.ends_with("m3u8"))
                .unwrap();
            let lists = g.requests[..last].iter().filter(|r| r.ends_with("m3u8"));
            assert_eq!(lists.count(), 1, "{kind} {first} {ended} {tag}");
            packets
        };
        let whole = film(0, true, "");
        for first in [0, 100] {
            for tag in [
                "",
                "#EXT-X-PLAYLIST-TYPE:EVENT\n",
                "#EXT-X-START:TIME-OFFSET=0\n",
            ] {
                assert_eq!(film(first, true, tag), whole);
                // The end of the last TS picture is known only when the list ends.
                let growing = film(first, false, tag);
                assert!(growing.len() + 2 >= whole.len());
                assert_eq!(growing, whole[..growing.len()]);
            }
        }
    }
}

#[test]
fn live_rejected_on_slide() {
    let mut script = Script::vod("fmp4");
    let first = script.growing(2);
    let next = String::from_utf8(script.growing(3))
        .unwrap()
        .replace("SEQUENCE:0", "SEQUENCE:1")
        .replace("#EXTINF:2.000000,\nseg0.m4s\n", "");
    script.lists = [first, next.into_bytes()].into();
    let s = Session::new(script, quick(0));
    s.info().unwrap();
    assert_eq!(s.drain().1, UNSUPPORTED);
}
