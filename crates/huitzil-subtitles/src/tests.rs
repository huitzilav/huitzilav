// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{CodecConfig, PacketBuf, TrackKind};

/// A track that counts in milliseconds.
pub fn track(codec: CodecId, extradata: &[u8]) -> Track {
    Track {
        id: 1,
        kind: TrackKind::Subtitle,
        time_base: Rational::new(1, 1000),
        codec: CodecConfig {
            codec,
            extradata: extradata.to_vec(),
            audio: None,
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

pub fn packet(ms: i64, duration_ms: i64, data: Vec<u8>) -> Packet {
    Packet {
        side_data: vec![],
        track_id: 1,
        pts: Some(ms),
        dts: Some(ms),
        duration: duration_ms,
        keyframe: true,
        pos: 0,
        data: PacketBuf::from_vec(data),
        trim_start_samples: 0,
        trim_end_samples: 0,
    }
}

pub fn draw(subtitles: &mut Subtitles, ms: i64) -> Picture<'_> {
    subtitles.draw(ms * 1000, (1280, 720)).unwrap()
}

/// Place, size and pixels of an image.
pub fn rgba(image: &Image) -> ([i64; 4], &[[u8; 4]]) {
    let Pixels::Rgba(pixels) = &image.pixels else {
        panic!("not RGBA")
    };
    assert_eq!(pixels.len(), (image.width * image.height * 4) as usize);
    let place = [
        image.x.into(),
        image.y.into(),
        image.width.into(),
        image.height.into(),
    ];
    (place, pixels.as_chunks().0)
}

/// One pixel per packet, whose bytes are x, red and the seconds after which it goes away.
struct Dots {
    seen: Arc<std::sync::atomic::AtomicUsize>,
    now: Option<(u8, u8, i64)>,
    kept: Vec<Image>,
}
impl Format for Dots {
    fn read(
        &mut self,
        data: &[u8],
        _: &[huitzil_core::SideData],
        start: i64,
        end: Option<i64>,
    ) -> Result<(), Error> {
        self.seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let &[x, red] = data else {
            return Err(Error::Damaged);
        };
        self.now = Some((x, red, end.unwrap_or(start + 1_000_000)));
        self.kept.clear();
        Ok(())
    }
    fn show(&mut self, time: i64, size: (u32, u32)) -> Result<Page, Error> {
        let Some((x, red, end)) = self.now.filter(|n| n.2 > time) else {
            return Ok(Page {
                since: self.now.map(|n| n.2),
                ..Page::default()
            });
        };
        if self.kept.is_empty() {
            self.kept.extend(Image::trimmed(
                x.into(),
                0,
                1,
                vec![[red, 0, 0, 255]],
                false,
            ));
        }
        Ok(Page {
            canvas: size,
            images: self.kept.clone(),
            since: None,
            until: Some(end),
        })
    }
    fn scales(&self) -> bool {
        true
    }
    fn reset(&mut self) {
        self.now = None;
    }
}

fn dots() -> (Subtitles, Arc<std::sync::atomic::AtomicUsize>) {
    let seen = Arc::<std::sync::atomic::AtomicUsize>::default();
    let format = Dots {
        seen: seen.clone(),
        now: None,
        kept: vec![],
    };
    let track = track(CodecId::HdmvPgs, &[]);
    (Subtitles::with(&track, Box::new(format)).unwrap(), seen)
}

/// IMG-D02. Nothing is decoded early, and what is shown changes exactly when it should.
#[test]
fn waits_until_due() {
    let (mut s, seen) = dots();
    s.push(&packet(3000, 500, vec![7, 70])).unwrap();
    s.push(&packet(1000, 0, vec![5, 50])).unwrap();
    assert_eq!(s.next_change(), Some(1_000_000));
    assert!(!draw(&mut s, 999).changed);
    assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 0);
    let first = draw(&mut s, 1000);
    assert!(first.changed);
    assert_eq!(first.canvas, (1280, 720));
    assert_eq!(
        rgba(&first.images[0]),
        ([5, 0, 1, 1], &[[50, 0, 0, 255]][..])
    );
    assert!(!draw(&mut s, 1001).changed);
    assert_eq!(s.next_change(), Some(2_000_000));
    let gone = draw(&mut s, 2000);
    assert!(gone.changed && gone.images.is_empty());
    assert!(!draw(&mut s, 2500).changed);
    assert_eq!(draw(&mut s, 3000).images[0].x, 7);
    // Another size on the screen.
    assert!(s.draw(3_100_000, (640, 360)).unwrap().changed);
    assert!(!s.draw(3_100_000, (640, 360)).unwrap().changed);
    assert!(draw(&mut s, 3500).changed);
    assert_eq!(s.next_change(), None);
}

/// IMG-D02. All packets that are due are read, but only the last one is shown.
#[test]
fn catches_up() {
    let (mut s, seen) = dots();
    for i in 0..5 {
        s.push(&packet(i * 100, 0, vec![i as u8, 9])).unwrap();
    }
    assert_eq!(draw(&mut s, 350).images[0].x, 3);
    assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 4);
}

/// IMG-D05. After damage the screen is empty, and the app hears about it.
#[test]
fn damage_and_reset_clear_the_screen() {
    let (mut s, _) = dots();
    s.push(&packet(0, 9000, vec![1, 1])).unwrap();
    s.push(&packet(1000, 0, vec![1])).unwrap();
    assert!(draw(&mut s, 0).changed);
    assert_eq!(s.draw(1_000_000, (1280, 720)).err(), Some(Error::Damaged));
    let after = draw(&mut s, 1001);
    assert!(after.changed && after.images.is_empty());
    assert!(!draw(&mut s, 1002).changed);

    s.push(&packet(2000, 9000, vec![1, 1])).unwrap();
    s.push(&packet(2500, 9000, vec![1, 1])).unwrap();
    assert!(draw(&mut s, 2000).changed);
    s.reset();
    assert_eq!(s.next_change(), None);
    let after = draw(&mut s, 0);
    assert!(after.changed && after.images.is_empty());
}

/// IMG-D01. One packet always fits, however large.
#[test]
fn limits_what_waits() {
    let (mut s, _) = dots();
    s.push(&packet(0, 0, vec![0; MAX_WAITING_BYTES + 1]))
        .unwrap();
    assert_eq!(s.push(&packet(1, 0, vec![1, 1])), Err(Error::Full));
    let _ = s.draw(0, (1, 1));
    s.push(&packet(1, 0, vec![1, 1])).unwrap();
    s.reset();
    for _ in 0..MAX_WAITING_PACKETS {
        s.push(&packet(1, 0, vec![1, 1])).unwrap();
    }
    assert_eq!(s.push(&packet(1, 0, vec![1, 1])), Err(Error::Full));
}

/// IMG-D03.
#[test]
fn trims_transparent_edges() {
    let (o, a, b) = ([0; 4], [1, 2, 3, 4], [5, 6, 7, 255]);
    let pixels = vec![
        o, o, o, o, //
        o, a, o, o, //
        o, o, b, o, //
        o, o, o, o,
    ];
    let image = Image::trimmed(10, 20, 4, pixels, true).unwrap();
    assert_eq!(rgba(&image), ([11, 21, 2, 2], &[a, o, o, b][..]));
    assert!(image.forced);
    assert!(Image::trimmed(0, 0, 2, vec![o; 6], false).is_none());
    let full = Image::trimmed(1, 2, 2, vec![a, b, b, a], false).unwrap();
    assert_eq!(rgba(&full), ([1, 2, 2, 2], &[a, b, b, a][..]));
}

/// IMG-D04. Values from the definitions of both matrices: black, white, red.
#[test]
fn colours() {
    use colour::from_ycbcr;
    for hd in [false, true] {
        assert_eq!(from_ycbcr(16, 128, 128, 255, hd), [0, 0, 0, 255]);
        assert_eq!(from_ycbcr(235, 128, 128, 255, hd), [255, 255, 255, 255]);
        assert_eq!(from_ycbcr(235, 128, 128, 51, hd), [51, 51, 51, 51]);
        assert_eq!(from_ycbcr(0, 128, 128, 255, hd), [0, 0, 0, 255]);
    }
    let near = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1);
    assert!(near(from_ycbcr(81, 90, 240, 255, false), [255, 0, 0, 255]));
    assert!(near(from_ycbcr(63, 102, 240, 255, true), [255, 0, 0, 255]));
}

#[test]
fn unsupported_tracks() {
    for codec in [CodecId::SubRip, CodecId::Ass, CodecId::H264] {
        assert_eq!(
            Subtitles::new(&track(codec, &[])).err(),
            Some(Error::Unsupported)
        );
    }
    let mut t = track(CodecId::HdmvPgs, &[]);
    t.time_base.den = 0;
    assert_eq!(Subtitles::new(&t).err(), Some(Error::Unsupported));
    let mut p = packet(0, 0, vec![]);
    p.pts = None;
    assert_eq!(dots().0.push(&p), Err(Error::Damaged));
}

/// IMG-D06. A film whose black bars were cut off, a DVD, and text.
#[test]
fn places_the_canvas() {
    let place = |canvas, w, h| {
        let images = &[];
        let changed = false;
        Picture {
            canvas,
            images,
            changed,
        }
        .place(w, h)
    };
    assert_eq!(
        place((1920, 1080), 3840.0, 1600.0),
        [0.0, -280.0, 3840.0, 2160.0]
    );
    assert_eq!(
        place((1920, 1080), 1280.0, 720.0),
        [0.0, 0.0, 1280.0, 720.0]
    );
    assert_eq!(place((720, 576), 1024.0, 576.0), [0.0, 0.0, 1024.0, 576.0]);
    assert_eq!(place((1000, 400), 1000.0, 400.0), [0.0, 0.0, 1000.0, 400.0]);
    assert_eq!(place((0, 0), 10.0, 10.0), [0.0, 0.0, 10.0, 10.0]);
}

#[test]
fn draw_replays_when_time_goes_back() {
    let (mut s, seen) = dots();
    s.push(&packet(1_000, 2_000, vec![1, 200])).unwrap();
    s.push(&packet(5_000, 2_000, vec![2, 100])).unwrap();
    // Simulate a late player clock after a seek: draw() first gets an old, later timestamp.
    assert!(s.draw(10_000_000, (1280, 720)).unwrap().images.is_empty());
    // When the clock catches up to the new position, the packets since reset are replayed.
    let pic = s.draw(2_000_000, (1280, 720)).unwrap();
    assert_eq!(pic.images.len(), 1);
    assert_eq!(pic.images[0].x, 1);
    assert!(pic.changed);
    // Small backward clock jitter even before the first draw time (still >= packet start)
    // must not replay or mark changed.
    let reads_before = seen.load(std::sync::atomic::Ordering::Relaxed);
    let jitter = s.draw(1_490_000, (1280, 720)).unwrap();
    assert!(!jitter.changed);
    assert_eq!(jitter.images[0].x, 1);
    assert!(!s.draw(2_500_000, (1280, 720)).unwrap().changed);
    let jitter2 = s.draw(2_450_000, (1280, 720)).unwrap();
    assert!(!jitter2.changed);
    assert_eq!(jitter2.images[0].x, 1);
    assert_eq!(
        seen.load(std::sync::atomic::Ordering::Relaxed),
        reads_before
    );
    let pic = s.draw(6_000_000, (1280, 720)).unwrap();
    assert_eq!(pic.images.len(), 1);
    assert_eq!(pic.images[0].x, 2);
    assert!(pic.changed);
}

#[test]
fn draw_replay_preserves_same_start_order() {
    // Three packets sharing the same start time (as in MPEG-TS split PGS/DVB sets):
    // Dots keeps the last packet read, so reversing them on replay would show x=1 instead of x=3.
    let (mut s, _) = dots();
    s.push(&packet(1_000, 2_000, vec![1, 10])).unwrap();
    s.push(&packet(1_000, 2_000, vec![2, 20])).unwrap();
    s.push(&packet(1_000, 2_000, vec![3, 30])).unwrap();
    assert!(s.draw(5_000_000, (1280, 720)).unwrap().images.is_empty());
    let pic = s.draw(1_500_000, (1280, 720)).unwrap();
    assert_eq!(pic.images.len(), 1);
    assert_eq!(pic.images[0].x, 3);
    assert!(pic.changed);
}

#[test]
fn draw_replays_after_damaged_packet_when_time_goes_back() {
    let (mut s, _) = dots();
    s.push(&packet(1_000, 2_000, vec![1, 200])).unwrap();
    // Damaged packet (len 1) at 5 s.
    s.push(&packet(5_000, 0, vec![1])).unwrap();
    assert_eq!(s.draw(1_500_000, (1280, 720)).unwrap().images[0].x, 1);
    assert_eq!(s.draw(6_000_000, (1280, 720)).err(), Some(Error::Damaged));
    // Stepping back before the damaged packet replays the earlier valid subtitle.
    let pic = s.draw(2_000_000, (1280, 720)).unwrap();
    assert_eq!(pic.images.len(), 1);
    assert_eq!(pic.images[0].x, 1);
    assert!(pic.changed);
}

/// IMG-D05, IMG-D07.
#[test]
fn damage_is_reported_once() {
    let (mut s, _) = dots();
    s.push(&packet(1000, 9000, vec![1, 200])).unwrap();
    s.push(&packet(2000, 0, vec![1])).unwrap();
    assert_eq!(s.draw(2_000_000, (9, 9)).err(), Some(Error::Damaged));
    for _ in 0..3 {
        assert_eq!(s.draw(1_990_000, (9, 9)).unwrap().images.len(), 1);
        let there = s.draw(2_010_000, (9, 9)).unwrap();
        assert!(there.changed && there.images.is_empty());
    }
}

/// IMG-D07. A packet that comes late takes its place before those that were shown already.
#[test]
fn late_packets_keep_their_order() {
    let (mut s, _) = dots();
    s.push(&packet(1000, 9000, vec![1, 1])).unwrap();
    s.push(&packet(3000, 9000, vec![3, 1])).unwrap();
    assert_eq!(draw(&mut s, 4000).images[0].x, 3);
    s.push(&packet(2000, 9000, vec![2, 1])).unwrap();
    assert_eq!(draw(&mut s, 4000).images[0].x, 3);
    assert_eq!(draw(&mut s, 2500).images[0].x, 2);
}
