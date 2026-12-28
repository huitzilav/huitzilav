// SPDX-License-Identifier: MPL-2.0
//! CC-D14. Compare all changes to a synthetic film's 25 Hz picture clock.
use huitzil_container::any::AnyDemuxer;
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, TrackKind};
use huitzil_subtitles::{
    CaptionChannel::*, Error, Image, Pixels, Subtitles, TextRenderer, TextStyle, caption_channels,
};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

struct Film(Vec<u8>);
impl ByteSource for Film {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn seekable(&self) -> bool {
        true
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let rest = self.0.get(offset as usize..).unwrap_or_default();
        let n = buf.len().min(rest.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

#[derive(Default, Clone)]
struct Reader(Arc<Mutex<String>>);
impl TextRenderer for Reader {
    fn draw(&mut self, script: &str, _: (u32, u32)) -> Result<Vec<Image>, Error> {
        let mut words = vec![];
        for line in script.lines().filter(|l| l.starts_with("Dialogue:")) {
            let word = line.rsplit_once('}').unwrap().1;
            if word == "Up" {
                assert!(line.contains(r"\i1") && line.contains(r"\1c&H0000FF&"));
            }
            if word == "Blue sky" || word == "Café sun" {
                assert!(line.contains(r"\an2\pos(500,"))
            }
            words.push(word);
        }
        *self.0.lock().unwrap() = words.join("/");
        Ok(vec![Image {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            forced: false,
            pixels: Pixels::Rgba(Arc::new(vec![255; 4])),
        }])
    }
}

#[test]
fn films_in_picture_order() {
    for file in [
        "captions.mkv",
        "captions.mp4",
        "captions.ts",
        "captions-hevc.mkv",
        "captions-mpeg2.ts",
        "captions.mov",
    ] {
        // A track of its own with CC1 only.
        let own = file == "captions.mov";
        let there: &[_] = if own { &[Cc1] } else { &[Cc1, Cc3] };
        for &channel in there {
            let format = file.rsplit_once('.').unwrap().1.replace("mov", "mp4");
            let bytes = std::fs::read(format!("../../test-media/open/{file}")).unwrap();
            let mut film =
                AnyDemuxer::open(&format, Film(bytes), HeapAllocator, Limits::default()).unwrap();
            let track = film.tracks()[usize::from(own)].clone();
            assert_eq!(track.kind == TrackKind::Subtitle, own);
            let reader = Reader::default();
            let mut sub = Subtitles::captions(
                &track,
                channel,
                Box::new(reader.clone()),
                TextStyle::default(),
            )
            .unwrap();
            let mut channels = BTreeSet::new();
            let mut changes = vec![];
            let mut first = own.then_some(0);
            while let Some(packet) = film.read_packet().unwrap() {
                if packet.track_id != track.id {
                    continue;
                }
                if let Some(pts) = packet.pts {
                    first.get_or_insert(
                        pts * 1_000_000 * i64::from(track.time_base.num)
                            / i64::from(track.time_base.den),
                    );
                }
                channels.extend(caption_channels(&track, &packet));
                sub.push(&packet).unwrap();
                while let Some(t) = sub.next_change() {
                    let picture = sub.draw(t, (1000, 600)).unwrap();
                    if picture.changed {
                        let text = if picture.images.is_empty() {
                            String::new()
                        } else {
                            reader.0.lock().unwrap().clone()
                        };
                        changes.push((t - first.unwrap(), text));
                    }
                }
            }
            assert_eq!(channels, there.iter().copied().collect(), "{file}");
            let expected = if own {
                // The film has five pairs in one picture. In a track each one has a picture of its own.
                let pair = 1001.0 / 1200.0;
                vec![
                    (13.0, "Blue sky/Café sun"),
                    (37.0, ""),
                    (37.0 + 4.0 * pair, "Up"),
                    (63.0, "Up"),
                    (63.0 + 2.0 * pair, "Up/Go"),
                    (88.0, ""),
                ]
            } else if channel == Cc1 {
                vec![
                    (13.0, "Blue sky/Café sun"),
                    (37.0, "Up"),
                    (63.0, "Up/Go"),
                    (88.0, ""),
                ]
            } else {
                vec![(10.0, "Gold"), (31.0, "")]
            };
            assert_eq!(changes.len(), expected.len(), "{file} {changes:?}");
            for ((time, text), (frame, words)) in changes.into_iter().zip(expected) {
                assert_eq!(text, words, "{file}");
                assert!(
                    (time as f64 - frame * 40_000.0).abs() <= 2.0,
                    "{file} {time} {frame}"
                );
            }
        }
    }
}
