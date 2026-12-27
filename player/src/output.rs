// SPDX-License-Identifier: MPL-2.0
use crate::{
    Failure::{Open, Read},
    Result, Session,
    report::Report,
};
use huitzil_audio::AudioFormat;
use sdl3::audio::{AudioFormat as SdlFormat, AudioSpec, AudioStreamOwner};
use std::{collections::VecDeque, time::Instant};

// A queued jump only changes the clock once SDL reaches it.
struct Span {
    start: f64,
    frames: usize,
}

#[derive(Default)]
pub struct Output {
    stream: Option<AudioStreamOwner>,
    format: Option<AudioFormat>,
    pending: VecDeque<Span>,
    frames: usize,
    dry: Option<Instant>,
    wall_at: Option<Instant>,
    paused: bool,
    dummy: Option<Dummy>,
}

// SDL's dummy device sleeps for each buffer. Scheduler delays accumulate on busy
// machines, so also drain overdue frames through SDL's converter in silent mode.
// The clock still measures only bytes actually removed from the stream.
struct Dummy {
    anchor: Option<(Instant, f64)>,
    rate: f64,
    frame_bytes: usize,
}

impl Dummy {
    fn new(stream: &AudioStreamOwner) -> Result<Self> {
        let spec = stream.get_format().map_err(|_| Open)?.1.ok_or(Open)?;
        let bits = spec.format.ok_or(Open)? as usize & 0xff;
        Ok(Self {
            anchor: None,
            rate: spec.freq.ok_or(Open)? as f64,
            frame_bytes: spec.channels.ok_or(Open)? as usize * bits / 8,
        })
    }

    fn catch_up(&self, stream: &mut AudioStreamOwner, played: f64) -> Result<()> {
        let Some((when, base)) = self.anchor else {
            return Ok(());
        };
        let late = when.elapsed().as_secs_f64() - (played - base);
        if late > 0.012 {
            let mut buf = [0; 16384];
            let frames = (((late - 0.006) * self.rate) as usize).min(buf.len() / self.frame_bytes);
            std::io::Read::read(&mut **stream, &mut buf[..frames * self.frame_bytes])
                .map_err(|_| Read)?;
        }
        Ok(())
    }
}

/// The shortest block of at least 10 ms that lasts whole milliseconds. The dummy device cuts off the
/// rest and would run too fast.
fn whole_milliseconds(rate: u32) -> u64 {
    let rate = u64::from(rate);
    let lasts = (10..=1000).find(|ms| rate * ms % 1000 == 0);
    rate * lasts.unwrap_or(1000) / 1000
}

impl Output {
    pub fn configure(
        &mut self,
        audio: Option<&sdl3::AudioSubsystem>,
        format: AudioFormat,
    ) -> Result<()> {
        if self.format == Some(format) {
            return Ok(());
        }
        self.stream = None;
        if let Some(audio) = audio {
            let dummy = audio.current_audio_driver() == "dummy";
            if dummy {
                let frames = whole_milliseconds(format.sample_rate).to_string();
                sdl3::hint::set("SDL_AUDIO_DEVICE_SAMPLE_FRAMES", &frames);
            }
            let spec = AudioSpec::new(
                Some(format.sample_rate as i32),
                Some(format.channels.into()),
                Some(SdlFormat::f32_sys()),
            );
            let stream = audio
                .default_playback_device()
                .open_device_stream(Some(&spec))
                .map_err(|_| Open)?;
            if !self.paused {
                stream.resume().map_err(|_| Open)?;
            }
            if dummy {
                self.dummy = Some(Dummy::new(&stream)?);
            }
            self.stream = Some(stream);
        }
        self.format = Some(format);
        Ok(())
    }

    pub fn pause(&mut self, paused: bool) -> Result<()> {
        if paused != self.paused {
            if let Some(stream) = &self.stream {
                if paused {
                    stream.pause()
                } else {
                    stream.resume()
                }
                .map_err(|_| Read)?;
            }
            if let Some(dummy) = &mut self.dummy {
                dummy.anchor = None;
            }
            self.wall_at = (!paused && self.frames > 0).then(Instant::now);
            self.paused = paused;
        }
        Ok(())
    }
    pub fn clear(&mut self, r: &mut Report) -> Result<()> {
        self.end_dry(r);
        if let Some(stream) = &self.stream {
            stream.clear().map_err(|_| Read)?
        }
        if let Some(dummy) = &mut self.dummy {
            dummy.anchor = None;
        }
        self.wall_at = None;
        r.wall = 0.;
        self.frames = 0;
        self.pending.clear();
        #[cfg(test)]
        {
            r.submitted = None;
        }
        Ok(())
    }
    pub fn changing(&self, format: AudioFormat) -> bool {
        self.format.is_some_and(|f| f != format)
    }

    pub fn flush(&self) -> Result<()> {
        if let Some(stream) = &self.stream {
            stream.flush().map_err(|_| Read)?
        }
        Ok(())
    }

    pub fn update(&mut self, r: &mut Report) -> Result<f64> {
        let Some(format) = self.format else {
            return Ok(0.);
        };
        if let Some(previous) = self.wall_at {
            let now = Instant::now();
            r.wall += (now - previous).as_secs_f64();
            self.wall_at = Some(now);
        }
        let rate = f64::from(format.sample_rate);
        let queued = match &mut self.stream {
            None => 0,
            Some(stream) => {
                let bytes = 4 * format.channels as usize;
                let mut queued = stream.queued_bytes().map_err(|_| Read)? as usize / bytes;
                if let Some(dummy) = &mut self.dummy
                    && !self.paused
                    && queued > 0
                {
                    let played = r.played + self.frames.saturating_sub(queued) as f64 / rate;
                    dummy.anchor.get_or_insert_with(|| (Instant::now(), played));
                    dummy.catch_up(stream, played)?;
                    queued = stream.queued_bytes().map_err(|_| Read)? as usize / bytes;
                }
                queued
            }
        };
        let mut taken = self.frames.saturating_sub(queued);
        r.played += taken as f64 / rate;
        self.frames -= taken;
        while taken > 0 {
            let span = self.pending.front_mut().unwrap();
            let n = taken.min(span.frames);
            span.start += n as f64 / rate;
            span.frames -= n;
            taken -= n;
            r.position = span.start;
            if span.frames == 0 {
                self.pending.pop_front();
            }
        }
        Ok(self.frames as f64 / rate)
    }

    pub fn starved(&mut self, r: &mut Report) {
        if self.stream.is_some() && self.frames == 0 && r.first_ms.is_some() && self.dry.is_none() {
            if let Some(dummy) = &mut self.dummy {
                dummy.anchor = None;
            }
            self.wall_at = None;
            self.dry = Some(Instant::now());
            r.dry_count += 1;
        }
    }

    pub fn end_dry(&mut self, r: &mut Report) {
        if let Some(start) = self.dry.take() {
            r.dry_seconds += start.elapsed().as_secs_f64()
        }
    }

    pub fn put(
        &mut self,
        session: &Session,
        r: &mut Report,
        start: f64,
        samples: &[f32],
    ) -> Result<()> {
        if let Some(stream) = &self.stream {
            stream.put_data_f32(samples).map_err(|_| Read)?;
            let now = *self.wall_at.get_or_insert_with(Instant::now);
            if let Some(dummy) = &mut self.dummy {
                dummy.anchor.get_or_insert((now, r.played));
            }
            #[cfg(test)]
            if r.submitted.is_none() {
                r.submitted = Some(samples[0]);
            }
        }
        self.end_dry(r);
        let format = self.format.unwrap();
        let frames = samples.len() / format.channels as usize;
        self.frames += frames;
        self.pending.push_back(Span { start, frames });
        r.rate = format.sample_rate;
        r.channels = format.channels;
        r.first_ms
            .get_or_insert_with(|| session.start.elapsed().as_secs_f64() * 1000.);
        Ok(())
    }
}

// SDL requires one initialization thread for both the window and audio.
// The audio worker delivers bounded chunks, leaving this pump nonblocking.
#[derive(Default)]
pub struct Device {
    output: Output,
    audio: Option<sdl3::AudioSubsystem>,
    generation: u64,
}

impl Device {
    pub fn pump(&mut self, session: &Session, options: &crate::Options) -> Result<()> {
        let mut s = session.state.lock().unwrap();
        if s.track.is_none() || s.audio_done {
            return Ok(());
        }
        if self.generation != s.generation {
            self.output.clear(&mut s.report)?;
            self.generation = s.generation;
        }
        self.output.pause(s.paused)?;
        s.video.running = false;
        if s.paused {
            self.output.end_dry(&mut s.report);
            return Ok(());
        }
        if !options.fast && self.audio.is_none() {
            if options.hidden
                && !sdl3::hint::set_with_priority(
                    "SDL_AUDIO_DRIVER",
                    "dummy",
                    &sdl3::hint::Hint::Override,
                )
            {
                return Err(Open);
            }
            self.audio = Some(sdl3::init().and_then(|s| s.audio()).map_err(|_| Open)?);
        }
        if !options.fast
            && !s.video.finished()
            && !s.video.shown
            && !s.video.failing
            && (s.video.frames.is_empty() || !s.video.ready)
        {
            return Ok(());
        }
        while self.output.update(&mut s.report)? <= 0.2 {
            let Some((format, _, _)) = s.pcm.front() else {
                if s.decoded {
                    self.output.flush()?;
                    if self.output.frames == 0 {
                        self.output.end_dry(&mut s.report);
                        s.audio_done = true;
                        s.requested = None;
                        session.changed.notify_all();
                    }
                } else if s.requested.is_none() {
                    self.output.starved(&mut s.report)
                }
                break;
            };
            if self.output.changing(*format) && self.output.frames > 0 {
                self.output.flush()?;
                break;
            }
            let (format, time, samples) = s.pcm.pop_front().unwrap();
            session.changed.notify_all();
            self.output.configure(self.audio.as_ref(), format)?;
            self.output.put(session, &mut s.report, time, &samples)?;
            if s.requested.take().is_some()
                && let Some(skip) = s.report.skips.last_mut()
            {
                skip.sound = Some((time, skip.elapsed()));
            }
        }
        s.video.running = self.output.frames > 0;
        Ok(())
    }

    pub fn finish(&mut self, r: &mut Report) {
        self.output.end_dry(r)
    }
}
