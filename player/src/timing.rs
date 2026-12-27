// SPDX-License-Identifier: MPL-2.0
use crate::{Session, State, reader::Queue, video::Frame};
use huitzil_core::Track;
use std::{collections::VecDeque, time::Instant};

#[derive(Default)]
pub struct Video {
    pub ready: bool,
    pub track: Option<Track>,
    pub queue: Queue,
    pub frames: VecDeque<Frame>,
    pub eof: bool,
    pub drained: bool,
    pub shown: bool,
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
        self.last_time = None;
        self.clock = None;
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

    fn due(&mut self, now: Instant, fast: bool) -> bool {
        if !fast {
            self.advance(now)
        }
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
        frame.time <= self.report.position + 0.000_001
    }

    fn record(&mut self, time: f64, now: Instant, session: &Session, fast: bool) -> bool {
        let offset = if fast || self.paused {
            0.
        } else {
            time - self.report.position
        };
        let interval = self
            .video
            .last_time
            .map(|t| time - t)
            .filter(|dt| *dt > 0. && *dt < 0.2)
            .unwrap_or(self.video.interval);
        self.video.last_time = Some(time);
        let stats = &mut self.report.video;
        if offset < -interval && self.video.shown {
            stats.dropped += 1;
            return false;
        }
        stats
            .first_ms
            .get_or_insert_with(|| session.start.elapsed().as_secs_f64() * 1000.);
        stats.offsets.push(offset * 1000.);
        if offset < -0.001 {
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
        if (fast || self.paused) && self.audio_finished() {
            self.report.position = time
        }
        true
    }
}

pub fn next(session: &Session, fast: bool) -> Option<Frame> {
    let mut s = session.state.lock().unwrap();
    let now = Instant::now();
    while s.due(now, fast) {
        let frame = s.video.frames.pop_front()?;
        session.changed.notify_all();
        if s.record(frame.time, now, session, fast) {
            return Some(frame);
        }
    }
    None
}
