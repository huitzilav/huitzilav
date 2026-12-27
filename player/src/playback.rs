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

struct Sound<'a> {
    session: &'a Session,
    audio: Option<sdl3::AudioSubsystem>,
    output: Output,
    next: Option<f64>,
    last_frames: usize,
}

impl Sound<'_> {
    fn drain(&mut self) -> Result<()> {
        self.output.flush()?;
        let mut state = self.session.state.lock().unwrap();
        while self.output.update(&mut state.report)? > 0. && state.done.is_none() {
            state = self.session.changed.wait_timeout(state, POLL).unwrap().0;
        }
        Ok(())
    }

    fn submit(&mut self, format: AudioFormat, start: f64, samples: &[f32]) -> Result<()> {
        if self.output.changing(format) {
            self.drain()?
        }
        self.output.configure(self.audio.as_ref(), format)?;
        let channels = format.channels as usize;
        let block = (format.sample_rate as usize / 20).max(1) * channels;
        let mut state = self.session.state.lock().unwrap();
        for (i, chunk) in samples.chunks(block).enumerate() {
            while self.output.update(&mut state.report)? > 0.2 && state.done.is_none() {
                state = self.session.changed.wait_timeout(state, POLL).unwrap().0;
            }
            if state.done.is_some() {
                return Ok(());
            }
            let time = start + (i * block / channels) as f64 / f64::from(format.sample_rate);
            self.output
                .put(self.session, &mut state.report, time, chunk)?;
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
        let pts = packet.pts.map(|t| seconds(track, t) + cut as f64 / rate);
        let start = match (self.next, pts) {
            (Some(expected), Some(actual)) if (expected - actual).abs() > 0.1 => {
                self.session.state.lock().unwrap().report.jumps += 1;
                actual
            }
            (Some(expected), _) => expected,
            (None, t) => t.unwrap_or_default(),
        };
        self.last_frames = pcm.len() / channels;
        self.next = Some(start + self.last_frames as f64 / rate);
        self.submit(format, start, pcm)
    }
}

pub fn run(session: &Session, options: &Options) -> Result<()> {
    let mut s = session.state.lock().unwrap();
    while s.track.is_none() && s.done.is_none() {
        s = session.changed.wait(s).unwrap()
    }
    let Some(track) = s.track.clone() else {
        return Ok(());
    };
    s.report.codec = format!("{:?}", track.codec.codec)
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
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
        last_frames: 0,
    };
    let mut pcm = vec![];
    loop {
        let mut state = session.state.lock().unwrap();
        sound.output.update(&mut state.report)?;
        if state.done.is_some() {
            sound.output.end_dry(&mut state.report);
            return Ok(());
        }
        if let Some(packet) = state.queue.pop() {
            session.changed.notify_all();
            drop(state);
            sound.packet(&mut decoder, &track, &packet, &mut pcm)?;
        } else if state.eof {
            drop(state);
            return sound.drain();
        } else {
            sound.output.starved(&mut state.report);
            drop(session.changed.wait_timeout(state, POLL).unwrap());
        }
    }
}
