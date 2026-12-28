// SPDX-License-Identifier: MPL-2.0
//! Subtitles are drawn on a thread of their own and a little ahead, so that the film never waits for them.
use crate::{Failure, Result, Session, State, text::Letters};
use huitzil_core::{CodecId, Packet, Track, TrackKind};
use huitzil_subtitles::{Error, Image, Subtitles, TextStyle};
use std::{collections::VecDeque, time::Duration};

/// How many seconds before its time a picture is drawn, at most, and how many wait.
const AHEAD: f64 = 2.;
const PICTURES: usize = 2;

/// What the screen shows from a time on.
pub struct Shown {
    pub time: f64,
    pub canvas: (u32, u32),
    pub images: Vec<Image>,
}

/// What the threads share. All times are those of the packets, in seconds.
#[derive(Default)]
pub struct Lane {
    pub tracks: Vec<Track>,
    pub selected: Option<usize>,
    /// The size of the film on the screen.
    pub size: (u32, u32),
    /// Counts seeks and selections. What was drawn before the last one is of no use.
    change: u64,
    packets: VecDeque<Packet>,
    pictures: VecDeque<Shown>,
    clock: f64,
    /// The drawing thread has nothing to do until this time, or at all.
    idle: Option<Option<f64>>,
    delay: Option<f64>,
}

impl Lane {
    /// The id of the selected track.
    pub fn shown(&self) -> Option<u32> {
        self.selected.map(|i| self.tracks[i].id)
    }
    /// Forget everything, for a seek or another track.
    pub fn clear(&mut self) {
        self.change += 1;
        self.packets.clear();
        self.pictures.clear();
        self.idle = None;
        self.clock = f64::MIN;
        // An empty picture, in case something is on the screen.
        self.pictures.push_back(Shown {
            time: f64::MIN,
            canvas: (0, 0),
            images: vec![],
        });
    }

    /// Whether all pictures up to a time are there, or as many as can wait.
    fn ready(&self, time: f64) -> bool {
        self.selected.is_none()
            || self.pictures.len() >= PICTURES
            || self.idle.is_some_and(|next| next.is_none_or(|t| t > time))
    }
}

pub fn tracks(tracks: &[Track]) -> Vec<Track> {
    use CodecId::*;
    tracks
        .iter()
        .filter(|t| {
            t.kind == TrackKind::Subtitle
                && matches!(
                    t.codec.codec,
                    SubRip | Ass | WebVtt | HdmvPgs | DvdSubtitle | DvbSubtitle
                )
        })
        .cloned()
        .collect()
}

fn open(track: &Track) -> std::result::Result<Subtitles, Error> {
    match track.codec.codec {
        CodecId::SubRip | CodecId::Ass | CodecId::WebVtt => {
            Subtitles::text(track, Box::new(Letters::new()?), TextStyle::default())
        }
        _ => Subtitles::new(track),
    }
}

/// The drawing thread.
pub fn run(session: &Session) {
    let mut change = 0;
    let mut current: Option<(u32, Subtitles)> = None;
    let mut s = session.state.lock().unwrap();
    while s.done.is_none() {
        let lane = &mut s.subtitles;
        let track = lane.selected.map(|i| &lane.tracks[i]);
        if lane.change != change {
            change = lane.change;
            if let Some(track) = track
                && current.as_ref().is_none_or(|(id, _)| *id != track.id)
            {
                let track = track.clone();
                drop(s);
                current = open(&track)
                    .inspect_err(|e| eprintln!("no subtitles: {e}"))
                    .ok()
                    .map(|subtitles| (track.id, subtitles));
                s = session.state.lock().unwrap();
            } else if let Some((_, subtitles)) = &mut current {
                subtitles.reset();
            }
            continue;
        }
        let Some((_, subtitles)) = current.as_mut().filter(|_| track.is_some()) else {
            lane.packets.clear();
            lane.idle = Some(None);
            s = session.changed.wait(s).unwrap();
            continue;
        };
        while let Some(packet) = lane.packets.front()
            && subtitles.push(packet) != Err(Error::Full)
        {
            lane.packets.pop_front();
        }
        let next = subtitles.next_change().map(|us| us as f64 / 1e6);
        if let Some(time) = next.filter(|t| *t <= lane.clock + AHEAD)
            && lane.pictures.len() < PICTURES
        {
            let size = lane.size;
            lane.idle = None;
            drop(s);
            let shown = match subtitles.draw((time * 1e6).round() as i64, size) {
                Ok(picture) => picture.changed.then(|| Shown {
                    time,
                    canvas: picture.canvas,
                    images: picture.images.to_vec(),
                }),
                Err(e) => {
                    eprintln!("subtitle left out: {e}");
                    Some(Shown {
                        time,
                        canvas: (0, 0),
                        images: vec![],
                    })
                }
            };
            s = session.state.lock().unwrap();
            if s.subtitles.change == change {
                s.subtitles.pictures.extend(shown);
            }
            continue;
        }
        lane.idle = Some(next);
        session.changed.notify_all();
        s = session
            .changed
            .wait_timeout(s, Duration::from_millis(100))
            .unwrap()
            .0;
    }
}

impl State {
    pub fn select_subtitle(&mut self, id: Option<u32>) -> Result<()> {
        let lane = &mut self.subtitles;
        lane.selected = match id {
            None => None,
            Some(id) => Some(
                lane.tracks
                    .iter()
                    .position(|t| t.id == id)
                    .ok_or(Failure::Unsupported(None))?,
            ),
        };
        lane.clear();
        self.report.subtitle_codec = lane.selected.map(|i| lane.tracks[i].codec.codec);
        Ok(())
    }

    pub fn subtitle_packet(&mut self, p: &Packet) {
        let lane = &mut self.subtitles;
        if lane.shown() == Some(p.track_id) {
            lane.packets.push_back(p.clone());
            lane.idle = None;
        }
    }

    pub fn subtitle_drawn(&mut self, elapsed: Duration) {
        if let Some(delay) = self.subtitles.delay.take() {
            self.report.subtitle_late_ms = self
                .report
                .subtitle_late_ms
                .max(delay + elapsed.as_secs_f64() * 1000.);
        }
    }

    /// The picture to change to, if it is time.
    pub fn update_subtitles(&mut self, clock: f64) -> Option<Shown> {
        // Keep packet times absolute, as text can arrive before the first sound or picture.
        let origin = self.origin.unwrap_or_default();
        let time = clock + origin;
        let lane = &mut self.subtitles;
        lane.clock = lane.clock.max(time);
        lane.delay = None;
        if self.video.track.is_some() && !self.video.shown {
            return None;
        }
        let mut last = None;
        while lane.pictures.front().is_some_and(|p| p.time <= time) {
            last = lane.pictures.pop_front();
            if let Some(p) = last.as_ref().filter(|p| !p.images.is_empty()) {
                self.report.subtitles_shown += 1;
                if self.generation == 0 || p.time > self.target + origin {
                    let delay = (time - p.time) * 1000.;
                    lane.delay = Some(lane.delay.unwrap_or_default().max(delay));
                    self.report.subtitle_late_ms = self.report.subtitle_late_ms.max(delay);
                }
            }
        }
        last
    }

    /// Without a clock the next frame waits for its subtitles instead.
    pub fn subtitles_ready(&mut self) -> bool {
        let Some(frame) = self.video.frames.front() else {
            return true;
        };
        let time = frame.time + self.origin.unwrap_or_default();
        self.subtitles.clock = self.subtitles.clock.max(time);
        self.subtitles.ready(time)
    }
}

#[cfg(test)]
#[path = "../tests/support/subtitles.rs"]
mod tests;
