// SPDX-License-Identifier: MPL-2.0
use super::*;

fn lane(times: &[(f64, usize)]) -> Lane {
    let image = Image {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        pixels: huitzil_subtitles::Pixels::Rgba(vec![0; 4].into()),
        forced: false,
    };
    Lane {
        pictures: times
            .iter()
            .map(|&(time, images)| Shown {
                time,
                canvas: (1, 1),
                images: vec![image.clone(); images],
            })
            .collect(),
        ..Lane::default()
    }
}

#[test]
fn shows_the_latest_picture() {
    let mut s = State {
        subtitles: lane(&[(1., 1), (2., 0), (3., 2), (3.5, 1), (5., 0)]),
        ..State::default()
    };
    assert!(s.update_subtitles(0.9).is_none());
    assert_eq!(s.update_subtitles(1.).unwrap().time, 1.);
    assert!(s.update_subtitles(1.9).is_none());
    assert!(s.update_subtitles(2.).unwrap().images.is_empty());
    assert_eq!(s.report.subtitle_late_ms, 0.);
    // Too late for the third, which counts as shown but isn't drawn any more.
    let shown = s.update_subtitles(3.6).unwrap();
    assert_eq!((shown.time, shown.images.len()), (3.5, 1));
    assert_eq!(s.report.subtitles_shown, 3);
    assert!((s.report.subtitle_late_ms - 600.).abs() < 0.001);
    s.subtitle_drawn(Duration::from_millis(5));
    assert!((s.report.subtitle_late_ms - 605.).abs() < 0.001);
}

/// What began before the target of a seek isn't late, and packet times start at the origin of the film.
#[test]
fn seeks() {
    let mut s = State {
        subtitles: lane(&[(12., 1), (13., 1)]),
        origin: Some(10.),
        generation: 1,
        target: 2.5,
        ..State::default()
    };
    assert_eq!(s.update_subtitles(2.5).unwrap().time, 12.);
    assert_eq!(s.report.subtitle_late_ms, 0.);
    assert_eq!(s.update_subtitles(3.1).unwrap().time, 13.);
    assert!((s.report.subtitle_late_ms - 100.).abs() < 0.001);
    s.subtitles.clear();
    let shown = s.update_subtitles(1.).unwrap();
    assert!(shown.images.is_empty(), "the screen is cleared at once");
    assert!(s.update_subtitles(1.).is_none());
}

/// Without a clock, frames wait until the pictures before them are drawn.
#[test]
fn readiness() {
    let mut l = lane(&[(1., 1)]);
    assert!(l.ready(9.), "nothing selected");
    l.selected = Some(0);
    assert!(!l.ready(0.));
    l.idle = Some(Some(4.));
    assert!(l.ready(3.9) && !l.ready(4.));
    l.idle = Some(None);
    assert!(l.ready(9.));
    l.idle = None;
    l.pictures.extend(lane(&[(2., 1)]).pictures);
    assert!(l.ready(9.), "no room for more");
}
