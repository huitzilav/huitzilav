// SPDX-License-Identifier: MPL-2.0
//! Subtitles are drawn on a thread of their own and a little ahead, so that the film never waits for them.
use crate::{Failure, Result, Session, State, text::Letters};
use huitzil_core::{CodecId, Packet, Track, TrackKind};
use huitzil_subtitles::{CaptionChannel, Error, Image, Subtitles, TextStyle, caption_channels};
use std::{collections::VecDeque, time::Duration};

use CaptionChannel::*;
const CHANNELS: [CaptionChannel; 4] = [Cc1, Cc2, Cc3, Cc4];

pub fn name(c: CaptionChannel) -> &'static str {
    match c {
        Cc1 => "CC1",
        Cc2 => "CC2",
        Cc3 => "CC3",
        Cc4 => "CC4",
    }
}

#[derive(Clone, Copy)]
pub enum Choice {
    Track(u32),
    Caption(CaptionChannel),
}
impl std::str::FromStr for Choice {
    type Err = std::num::ParseIntError;
    fn from_str(id: &str) -> std::result::Result<Self, Self::Err> {
        if let Some(c) = CHANNELS
            .into_iter()
            .find(|&c| name(c).eq_ignore_ascii_case(id))
        {
            Ok(Self::Caption(c))
        } else {
            id.parse().map(Self::Track)
        }
    }
}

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
    /// A track, or behind them one of the four [`CHANNELS`], each with a place of its own.
    selected: Option<usize>,
    /// What the HLS playlist calls the captions.
    pub names: Vec<huitzil_hls::MediaRendition>,
    /// The size of the film on the screen.
    pub size: (u32, u32),
    /// Counts seeks and selections. What was drawn before the last one is of no use.
    change: u64,
    packets: VecDeque<Packet>,
    /// No more packets come.
    ended: bool,
    pictures: VecDeque<Shown>,
    clock: f64,
    /// The drawing thread has nothing to do until this time, or at all.
    idle: Option<Option<f64>>,
    delay: Option<f64>,
}

impl Lane {
    /// The id of the selected track.
    pub fn shown(&self) -> Option<u32> {
        self.tracks.get(self.selected?).map(|t| t.id)
    }

    /// The selected captions.
    pub fn channel(&self) -> Option<CaptionChannel> {
        CHANNELS
            .get(self.selected?.checked_sub(self.tracks.len())?)
            .copied()
    }
    /// Forget everything, for a seek or another track.
    pub fn clear(&mut self) {
        self.change += 1;
        self.packets.clear();
        self.ended = false;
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
                    SubRip | Ass | WebVtt | HdmvPgs | DvdSubtitle | DvbSubtitle | Cea608
                )
        })
        .cloned()
        .collect()
}

fn open(track: &Track, channel: Option<CaptionChannel>) -> std::result::Result<Subtitles, Error> {
    let own = (track.codec.codec == CodecId::Cea608).then_some(Cc1);
    if let Some(c) = channel.or(own) {
        return Subtitles::captions(track, c, Box::new(Letters::new()?), TextStyle::default());
    }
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
    let mut current: Option<(usize, Subtitles)> = None;
    let mut s = session.state.lock().unwrap();
    while s.done.is_none() {
        let lane = &s.subtitles;
        let selected = lane.selected;
        if lane.change != change {
            change = lane.change;
            if let Some(i) = selected
                && current.as_ref().is_none_or(|(slot, _)| *slot != i)
            {
                let channel = lane.channel();
                let Some(track) = lane.tracks.get(i).or(s.video.track.as_ref()).cloned() else {
                    current = None;
                    continue;
                };
                drop(s);
                current = open(&track, channel)
                    .inspect_err(|e| eprintln!("no subtitles: {e}"))
                    .ok()
                    .map(|subtitles| (i, subtitles));
                s = session.state.lock().unwrap();
            } else if let Some((_, subtitles)) = &mut current {
                subtitles.reset();
            }
            continue;
        }
        let lane = &mut s.subtitles;
        let Some((_, subtitles)) = current.as_mut().filter(|_| selected.is_some()) else {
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
        if lane.ended && lane.packets.is_empty() {
            subtitles.end()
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
    /// What comes after the selected one: tracks, captions found so far, nothing.
    pub fn next_subtitle(&self) -> Option<Choice> {
        let lane = &self.subtitles;
        let next = lane.selected.map_or(0, |i| i + 1);
        if let Some(t) = lane.tracks.get(next) {
            return Some(Choice::Track(t.id));
        }
        CHANNELS
            .into_iter()
            .skip(next - lane.tracks.len())
            .find(|c| self.report.captions.contains(c))
            .map(Choice::Caption)
    }

    pub fn select_subtitle(&mut self, id: Option<Choice>) -> Result<()> {
        let lane = &mut self.subtitles;
        lane.selected = match id {
            None => None,
            Some(Choice::Track(id)) => Some(
                lane.tracks
                    .iter()
                    .position(|t| t.id == id)
                    .ok_or(Failure::Unsupported(None))?,
            ),
            Some(Choice::Caption(c)) => {
                if !self.video.track.as_ref().is_some_and(|t| {
                    matches!(
                        t.codec.codec,
                        CodecId::H264 | CodecId::Hevc | CodecId::Mpeg2Video
                    )
                }) {
                    return Err(Failure::Unsupported(None));
                }
                Some(lane.tracks.len() + CHANNELS.iter().position(|&x| x == c).unwrap())
            }
        };
        lane.clear();
        self.report.subtitle_codec = lane.selected.map(|i| {
            lane.tracks
                .get(i)
                .map_or_else(|| "Cea608".into(), |t| format!("{:?}", t.codec.codec))
        });
        Ok(())
    }

    /// Look for captions in a packet of the film, and keep it if they are selected.
    pub fn caption_packet(&mut self, p: &Packet) {
        let track = self.video.track.as_ref().unwrap();
        let lane = &mut self.subtitles;
        for c in caption_channels(track, p) {
            if self.report.captions.insert(c)
                && let Some(r) = lane
                    .names
                    .iter()
                    .find(|r| r.instream_id.as_deref() == Some(name(c)))
            {
                eprintln!(
                    "{}: {:?} {:?}",
                    name(c),
                    r.name,
                    r.language.as_deref().unwrap_or_default()
                );
            }
        }
        if lane.channel().is_some() {
            lane.packets.push_back(p.clone());
            lane.idle = None;
        }
    }

    /// No more packets come, so all captions can be shown.
    pub fn end_captions(&mut self) {
        let lane = &mut self.subtitles;
        if lane.channel().is_some() {
            lane.ended = true;
            lane.idle = None;
        }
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
