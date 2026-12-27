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
            let spec = AudioSpec::new(
                Some(format.sample_rate as i32),
                Some(format.channels.into()),
                Some(SdlFormat::f32_sys()),
            );
            let stream = audio
                .default_playback_device()
                .open_device_stream(Some(&spec))
                .map_err(|_| Open)?;
            stream.resume().map_err(|_| Open)?;
            self.stream = Some(stream);
        }
        self.format = Some(format);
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
        let rate = f64::from(format.sample_rate);
        let queued = match &self.stream {
            None => 0,
            Some(stream) => {
                stream.queued_bytes().map_err(|_| Read)? as usize / (4 * format.channels as usize)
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
            stream.put_data_f32(samples).map_err(|_| Read)?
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
