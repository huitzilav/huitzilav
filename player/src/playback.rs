// SPDX-License-Identifier: MPL-2.0
use crate::{
    Failure, Result, Session,
    reader::{codecs, seconds},
};
use huitzil_audio::{AudioDecoder, AudioFormat};
use huitzil_core::{Packet, Track};

/// How much sound in seconds a decoder needs ahead of a target to be right again.
pub const PREROLL: f64 = 0.1;

struct Sound<'a> {
    session: &'a Session,

    next: Option<f64>,
    generation: u64,
    target: Option<f64>,
    origin: f64,
    last_frames: usize,
    sync_video: bool,
}

impl Sound<'_> {
    fn submit(&mut self, format: AudioFormat, start: f64, samples: &[f32]) -> Result<()> {
        let channels = format.channels as usize;
        let block = (format.sample_rate as usize / 20).max(1) * channels;
        for (i, chunk) in samples.chunks(block).enumerate() {
            let mut s = self.session.state.lock().unwrap();
            while s.pcm.len() >= 4 && self.generation == s.generation && s.done.is_none() {
                s = self.session.changed.wait(s).unwrap()
            }
            if s.done.is_some() || s.generation != self.generation {
                return Ok(());
            }
            let time = start + (i * block / channels) as f64 / f64::from(format.sample_rate);
            s.pcm.push_back((format, time, chunk.to_vec()));
            self.session.changed.notify_all();
        }
        Ok(())
    }

    fn packet(
        &mut self,
        decoder: &mut AudioDecoder,
        track: &Track,
        packet: &Packet,
        pcm: &mut Vec<f32>,
    ) -> Result<()> {
        let time = packet.pts.map(|t| seconds(track, t) - self.origin);
        if let (Some(target), Some(time)) = (self.target, time)
            && time + seconds(track, packet.duration) < target - PREROLL
        {
            return Ok(());
        }
        let decoded = decoder.decode(packet, pcm);
        let format = decoder.format();
        let rate = f64::from(format.sample_rate);
        let channels = format.channels as usize;
        if rate == 0. || channels == 0 {
            return Err(Failure::Read);
        }
        let cut = match decoded {
            Ok(info) => info.cut_start,
            Err(_) => {
                self.session.state.lock().unwrap().report.damaged += 1;
                let duration = seconds(track, packet.duration);
                let frames = if duration > 0. {
                    (duration * rate).round() as usize
                } else {
                    self.last_frames.max(1)
                };
                let samples = frames
                    .checked_mul(channels)
                    .filter(|n| *n <= 16 * 1024 * 1024)
                    .ok_or(Failure::Read)?;
                pcm.resize(samples, 0.);
                0
            }
        };
        if pcm.is_empty() {
            return Ok(());
        }
        let pts = time.map(|t| t + cut as f64 / rate);
        let start = match (self.next, pts) {
            (Some(expected), Some(actual)) if (expected - actual).abs() > 0.1 => {
                self.session.state.lock().unwrap().report.jumps += 1;
                actual
            }
            // Ignore container timestamp rounding, but preserve short holes.
            (Some(expected), Some(actual)) if self.sync_video && actual - expected > 0.002 => {
                actual
            }
            (Some(expected), _) => expected,
            (None, t) => t.unwrap_or_default(),
        };
        if self.sync_video {
            let mut from = self
                .next
                .unwrap_or_default()
                .max(self.target.unwrap_or_default());
            if start - from > 0.001 {
                let silence = vec![0.; (format.sample_rate as usize / 20).max(1) * channels];
                let mut remaining = ((start - from) * rate).round() as usize;
                while remaining > 0 {
                    let s = self.session.state.lock().unwrap();
                    if self.generation != s.generation || s.done.is_some() {
                        return Ok(());
                    }
                    drop(s);
                    let frames = remaining.min(silence.len() / channels);
                    self.submit(format, from, &silence[..frames * channels])?;
                    remaining -= frames;
                    from += frames as f64 / rate;
                }
            }
        }
        self.last_frames = pcm.len() / channels;
        self.next = Some(start + self.last_frames as f64 / rate);
        let mut skip = 0;
        if let Some(target) = self.target {
            // Account for rounding at exact sample boundaries.
            skip = (((target - start) * rate - 1e-7).ceil() as usize).min(self.last_frames);
            if skip == self.last_frames {
                return Ok(());
            }
            self.target = None;
        }
        self.submit(format, start + skip as f64 / rate, &pcm[skip * channels..])
    }
}

pub fn run(session: &Session) -> Result<()> {
    let mut s = session.state.lock().unwrap();
    while !s.opened && s.done.is_none() {
        s = session.changed.wait(s).unwrap()
    }
    let Some(mut track) = s.track.clone() else {
        return Ok(());
    };
    let sync_video = s.video.track.is_some();
    s.report.codec = codec_name(&track);
    drop(s);
    let mut decoder = codecs()
        .open(&track)
        .map_err(|_| Failure::Unsupported(Some(track.codec.codec)))?;
    let mut sound = Sound {
        session,
        next: None,
        generation: 0,
        target: None,
        origin: 0.,
        last_frames: 0,
        sync_video,
    };
    let mut pcm = vec![];
    loop {
        let mut state = session.state.lock().unwrap();
        if state.done.is_some() {
            return Ok(());
        }
        if sound.generation != state.generation {
            sound.generation = state.generation;
            sound.target = Some(state.target);
            sound.next = None;
            sound.last_frames = 0;
            track = state.track.clone().unwrap();
            state.report.codec = codec_name(&track);
            decoder = codecs()
                .open(&track)
                .map_err(|_| Failure::Unsupported(Some(track.codec.codec)))?;
            decoder.reset();
        }

        if state.paused || state.decoded {
            drop(session.changed.wait(state).unwrap());
            continue;
        }
        if let Some(packet) = state.queue.pop() {
            sound.origin = state.origin.unwrap_or_default();
            session.changed.notify_all();
            drop(state);
            sound.packet(&mut decoder, &track, &packet, &mut pcm)?;
        } else if state.eof {
            state.decoded = true;
            session.changed.notify_all();
        } else {
            drop(session.changed.wait(state).unwrap());
        }
    }
}

fn codec_name(track: &Track) -> String {
    format!("{:?}", track.codec.codec)
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}
