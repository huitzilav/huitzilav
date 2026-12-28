// SPDX-License-Identifier: MPL-2.0
use crate::{Session, State, reader::Queue, subtitles::Shown, video::Frame};
use huitzil_core::Track;
use std::{collections::VecDeque, time::Instant};

#[derive(Default)]
struct PictureClock {
    anchor: Option<Instant>,
    played: Option<f64>,
    block: f64,
    last: f64,
}
impl PictureClock {
    fn sample(&mut self, now: Instant, position: f64, played: f64, running: bool) -> f64 {
        if let Some(last) = self.played.replace(played)
            && played != last
        {
            self.block = played - last;
            self.anchor = Some(now);
        }
        let elapsed = if running {
            (now - *self.anchor.get_or_insert(now)).as_secs_f64()
        } else {
            self.anchor = None;
            0.
        };
        self.last = self.last.max(position + elapsed.min(self.block));
        self.last
    }
}

#[derive(Default)]
pub struct Video {
    pub ready: bool,
    pub running: bool,
    device: PictureClock,
    pub track: Option<Track>,
    pub queue: Queue,
    pub frames: VecDeque<Frame>,
    pub eof: bool,
    pub drained: bool,
    pub shown: bool,
    /// Decoding failed and no picture has come since.
    pub failing: bool,
    pub interval: f64,
    pub last_time: Option<f64>,
    pub clock: Option<Instant>,
}

impl Video {
    pub fn seek(&mut self) {
        self.frames.clear();
        self.queue = Queue::default();
        self.eof = false;
        self.drained = false;
        self.shown = false;
        self.failing = false;
        self.last_time = None;
        self.clock = None;
        self.device = PictureClock::default();
        self.running = false;
    }
    pub fn finished(&self) -> bool {
        self.track.is_none() || (self.drained && self.frames.is_empty())
    }
}

impl State {
    pub fn audio_finished(&self) -> bool {
        self.track.is_none() || self.audio_done
    }

    fn advance(&mut self, now: Instant) {
        if !self.audio_finished()
            || self.paused
            || (!self.video.shown && self.video.frames.is_empty())
        {
            self.video.clock = None;
        } else if let Some(last) = self.video.clock.replace(now) {
            self.report.position += (now - last).as_secs_f64();
        } else if !self.video.shown
            && let Some(frame) = self.video.frames.front()
        {
            self.report.position = frame.time;
        }
    }

    fn due(&self, clock: f64, fast: bool) -> bool {
        let Some(frame) = self.video.frames.front() else {
            return false;
        };
        if fast {
            return true;
        }
        if self.paused {
            return !self.video.shown && self.generation > 0;
        }
        if !self.audio_finished() && (self.report.first_ms.is_none() || self.requested.is_some()) {
            return false;
        }
        frame.time <= clock + 0.000_001
    }

    fn record(
        &mut self,
        time: f64,
        now: Instant,
        session: &Session,
        fast: bool,
        clock: f64,
    ) -> bool {
        let offset = if fast || self.paused {
            0.
        } else {
            time - clock
        };
        let interval = self
            .video
            .last_time
            .map(|t| time - t)
            .filter(|dt| *dt > 0. && *dt < 0.2)
            .unwrap_or(self.video.interval);
        self.video.last_time = Some(time);
        let stats = &mut self.report.video;
        if offset < -interval
            && self.video.shown
            && self
                .video
                .frames
                .front()
                .is_some_and(|next| next.time > time && next.time <= clock + 0.000_001)
        {
            stats.dropped += 1;
            return false;
        }
        stats
            .first_ms
            .get_or_insert_with(|| session.start.elapsed().as_secs_f64() * 1000.);
        stats.offsets.push(offset * 1000.);
        if offset < -interval / 2. {
            stats.late += 1
        }
        if let Some(prev) = stats.last.replace(now) {
            stats.longest = stats.longest.max((now - prev).as_secs_f64() * 1000.);
        }
        if !self.video.shown {
            self.video.shown = true;
            if let Some(skip) = self.report.skips.last_mut() {
                skip.picture_ms = Some(skip.elapsed());
                skip.picture_time = Some(time);
                if self.audio_finished() {
                    self.requested = None;
                }
            }
        }
        if (fast || self.paused) && self.track.is_none() {
            self.report.position = time
        }
        true
    }
}

pub fn next(session: &Session, fast: bool, size: (u32, u32)) -> (Option<Frame>, Option<Shown>) {
    let mut s = session.state.lock().unwrap();
    s.subtitles.size = size;
    let now = Instant::now();
    if !fast {
        s.advance(now)
    }
    let position = s.report.position;
    let played = s.report.played;
    let running = s.video.running && !s.paused;
    let clock = if fast || s.audio_finished() {
        position
    } else {
        s.video.device.sample(now, position, played, running)
    };
    let mut next = None;
    while s.due(clock, fast) && (!fast || s.subtitles_ready()) {
        let frame = s.video.frames.pop_front().unwrap();
        session.changed.notify_all();
        if s.record(frame.time, now, session, fast, clock) {
            next = Some(frame);
            break;
        }
    }
    let time = if fast || s.paused {
        s.report.position
    } else {
        clock
    };
    let shown = s.update_subtitles(time);
    (next, shown)
}

#[cfg(test)]
#[path = "../tests/support/timing.rs"]
mod tests;
