// SPDX-License-Identifier: MPL-2.0
use crate::{
    Failure, Options, Result, Session,
    output::Output,
    reader::{codecs, seconds},
};
use huitzil_audio::{AudioDecoder, AudioFormat};
use huitzil_core::{Packet, Track};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(2);
/// How much sound in seconds a decoder needs ahead of a target to be right again.
pub const PREROLL: f64 = 0.1;

struct Sound<'a> {
    session: &'a Session,
    audio: Option<sdl3::AudioSubsystem>,
    output: Output,
    next: Option<f64>,
    generation: u64,
    target: Option<f64>,
    origin: f64,
    last_frames: usize,
    sync_video: bool,
}

impl Sound<'_> {
    fn ready(&mut self, limit: f64) -> Result<bool> {
        let mut state = self.session.state.lock().unwrap();
        loop {
            let queued = self.output.update(&mut state.report)?;
            if state.done.is_some() || self.generation != state.generation {
                return Ok(false);
            }
            self.output.pause(state.paused)?;
            let waiting = self.sync_video
                && !state.video.finished()
                && !state.video.shown
                && state.video.frames.is_empty();
            if !waiting && !state.paused && queued <= limit {
                return Ok(true);
            }
            state = self.session.changed.wait_timeout(state, POLL).unwrap().0;
        }
    }

    fn submit(&mut self, format: AudioFormat, start: f64, samples: &[f32]) -> Result<()> {
        if self.output.changing(format) {
            self.output.flush()?;
            if !self.ready(0.)? {
                return Ok(());
            }
        }
        self.output.configure(self.audio.as_ref(), format)?;
        let channels = format.channels as usize;
        let block = (format.sample_rate as usize / 20).max(1) * channels;
        for (i, chunk) in samples.chunks(block).enumerate() {
            if !self.ready(0.2)? {
                return Ok(());
            }
            let mut state = self.session.state.lock().unwrap();
            if state.generation != self.generation || state.done.is_some() {
                return Ok(());
            }
            let time = start + (i * block / channels) as f64 / f64::from(format.sample_rate);
            self.output
                .put(self.session, &mut state.report, time, chunk)?;
            if state.requested.take().is_some()
                && let Some(skip) = state.report.skips.last_mut()
            {
                skip.sound = Some((time, skip.elapsed()));
            }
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
                    if !self.ready(0.2)? {
                        return Ok(());
                    }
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

pub fn run(session: &Session, options: &Options) -> Result<()> {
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
    let audio = if options.fast {
        None
    } else {
        if options.hidden
            && !sdl3::hint::set_with_priority(
                "SDL_AUDIO_DRIVER",
                "dummy",
                &sdl3::hint::Hint::Override,
            )
        {
            return Err(Failure::Open);
        }
        Some(
            sdl3::init()
                .and_then(|s| s.audio())
                .map_err(|_| Failure::Open)?,
        )
    };
    let mut sound = Sound {
        session,
        audio,
        output: Output::default(),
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
        sound.output.update(&mut state.report)?;
        if state.done.is_some() {
            sound.output.end_dry(&mut state.report);
            return Ok(());
        }
        if sound.generation != state.generation {
            sound.output.clear(&mut state.report)?;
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
        sound.output.pause(state.paused)?;
        if state.paused || state.audio_done {
            sound.output.end_dry(&mut state.report);
            drop(session.changed.wait(state).unwrap());
            continue;
        }
        if let Some(packet) = state.queue.pop() {
            sound.origin = state.origin.unwrap_or_default();
            session.changed.notify_all();
            drop(state);
            sound.packet(&mut decoder, &track, &packet, &mut pcm)?;
        } else if state.eof {
            drop(state);
            sound.output.flush()?;
            if sound.ready(0.)? {
                let mut state = session.state.lock().unwrap();
                if state.generation == sound.generation {
                    state.audio_done = true;
                    state.requested = None;
                    session.changed.notify_all();
                }
            }
        } else {
            if sound.target.is_none() {
                sound.output.starved(&mut state.report);
            }
            drop(session.changed.wait_timeout(state, POLL).unwrap());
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
