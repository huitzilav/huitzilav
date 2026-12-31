// SPDX-License-Identifier: MPL-2.0
use super::*;

fn first_sound(d: &mut Reader) -> i64 {
    let id = d.tracks()[1].id;
    loop {
        let p = d.read_packet().unwrap().unwrap();
        if p.track_id == id {
            return time(d, &p);
        }
    }
}

/// The sound `later` ticks after its place in the file. With 1600 some of its segments begin less
/// than one packet (1024 ticks, 64 ms) behind a picture, with 2100 more than that.
fn late_sound(later: u64, hint: Option<i64>) -> (Server, Reader) {
    let a = Server::default();
    a.0.borrow_mut().later = later;
    let (v, video) = (Server::default(), list("fmp4", "video"));
    let d = open(&v, &a, video, list("fmp4", "audio"), hint).unwrap();
    (a, d)
}

#[test]
fn sound_just_behind_the_picture_takes_one_request() {
    let media = |a: &Server| {
        let s = a.0.borrow();
        let media = |r: &&RequestKind| matches!(r, RequestKind::Media { .. });
        s.requests.iter().filter(media).count()
    };
    for (later, behind) in [(1600, 0..64_000), (2100, 64_000..100_000)] {
        let (a, mut d) = late_sound(later, None);
        for second in [9, 3, 6] {
            let target = d.start_us() + second * 1_000_000;
            let before = media(&a);
            d.seek(target).unwrap();
            assert_eq!(media(&a) - before, 1, "{later} {second}");
            let sound = first_sound(&mut d);
            assert!(behind.contains(&(sound - target)), "{later} {second}");
            let (a, mut d) = late_sound(later, Some(second * 1_000_000));
            assert_eq!(first_sound(&mut d), sound);
            assert_eq!(media(&a), 1, "{later} open {second}");
        }
    }
}

#[test]
fn sound_begins_soon_after_a_skip() {
    for later in (0..3000).step_by(200) {
        let (_, mut d) = late_sound(later, None);
        for second in 1..39 {
            let target = d.start_us() + second * 1_000_000;
            d.seek(target).unwrap();
            let behind = first_sound(&mut d) - target;
            assert!((0..100_000).contains(&behind), "{later} {second}: {behind}");
        }
    }
}

#[test]
fn sound_with_other_break_numbers_does_not_wait_for_ever() {
    for fmt in FORMATS {
        let mut audio = repeated(list(fmt, "audio"), 2);
        for s in &mut audio.segments {
            if s.discontinuity_sequence > 0 {
                s.discontinuity_sequence += 100;
            }
        }
        let video = repeated(list(fmt, "video"), 3);
        let mut d = open(&Server::default(), &Server::default(), video, audio, None).unwrap();
        let mut last = [0; 2];
        while let Some(p) = d.read_packet().unwrap() {
            let i = d.tracks().iter().position(|t| t.id == p.track_id).unwrap();
            last[i] = time(&d, &p);
            assert!(last[0] - last[1] < 10_000_000 || last[1] == 0, "{last:?}");
        }
        assert!((last[0] - last[1]).abs() < 1_000_000, "{fmt} {last:?}");
    }
}

#[test]
fn variant_without_picture_keeps_its_own_sound() {
    for fmt in FORMATS {
        let (v, a) = (Server::default(), Server::default());
        let mut d = open(&v, &a, list(fmt, "audio"), list(fmt, "audio"), None).unwrap();
        assert_eq!(d.tracks().len(), 1);
        assert!(d.read_packet().unwrap().is_some());
        assert!(v.0.borrow().requests.len() < 4);
        assert!(a.0.borrow().requests.is_empty());
    }
}

/// HLS-D42. Sound that starts later in its list than the picture has nothing earlier to look for.
#[test]
fn sound_that_starts_later_is_asked_for_once() {
    for fmt in FORMATS {
        for late in 0..3 {
            let mut lists = [(7, "video", 0), (9, "audio", late)].map(|(first, part, late)| {
                let mut l = list(fmt, part);
                l.segments.drain(..late);
                l.segments.truncate(5);
                (l.media_sequence, l.end_list) = (first, false);
                l
            });
            let [video, audio] = &mut lists;
            let (v, a) = (Server::default(), Server::default());
            let mut d = open(&v, &a, video.clone(), audio.clone(), Some(0)).unwrap();
            for _ in 0..4 {
                d.read_packet().unwrap().unwrap();
            }
            for s in [&v, &a] {
                let s = s.0.borrow();
                let mut asked = s.requests.clone();
                asked.retain(|r| matches!(r, RequestKind::Media { .. }));
                let mut once = asked.clone();
                once.dedup();
                assert_eq!(asked, once, "{fmt} {late}");
                assert_eq!(s.reloads, 0, "{fmt} {late}");
            }
        }
    }
}

/// HLS-D42. An empty first segment of the sound doesn't move the window.
#[test]
fn sound_behind_an_empty_segment_keeps_its_time() {
    for fmt in FORMATS {
        let whole = pair(fmt, None);
        let mut audio = list(fmt, "audio");
        audio.segments[0].byte_range = audio.segments[0].byte_range.map(|(at, _)| (at, 0));
        let v = list(fmt, "video");
        let d = open(&Server::default(), &Server::default(), v, audio, None).unwrap();
        assert_eq!(d.start_us(), whole.start_us());
        let near = d.window().oldest_us - whole.window().oldest_us;
        assert!(near.abs() < 50_000, "{fmt} {near}");
    }
}
