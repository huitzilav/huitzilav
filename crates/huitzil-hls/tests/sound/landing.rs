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
