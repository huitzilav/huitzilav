// SPDX-License-Identifier: MPL-2.0
//! Turns decoded sound into what the output of an app wants: 32-bit floats for its speakers and its rate.
//!
//! It works behind any decoder, not only those of `huitzil-audio`.
//!
//! ```no_run
//! # fn play(samples: &[f32], time: std::time::Duration) {}
//! # fn sound(packets: Vec<(std::time::Duration, Vec<i16>)>) -> Result<(), huitzil_audio_convert::Error> {
//! use huitzil_audio_convert::{AudioFormat, Block, Converter, Input};
//! let mut converter = Converter::new(AudioFormat::new(48000, 2))?;
//! let from = AudioFormat::new(44100, 6);
//! let mut samples = Vec::new(); // reused for every packet
//! for (time, packet) in &packets {
//!     let input = Input::Interleaved(Block::S16(packet));
//!     let converted = converter.convert(from, input, &mut samples)?;
//!     play(&samples, time.saturating_sub(converted.early));
//! }
//! converter.finish(&mut samples)?; // the last few milliseconds
//! # Ok(()) }
//! ```
//!
//! Samples have full scale 1 and channels are in the order of WAVE files. A frame here means one sample per channel.
#![forbid(unsafe_code)]
use std::{fmt, time::Duration};
mod mix;
mod rate;
mod samples;
#[cfg(test)]
mod tests;
pub use huitzil_audio::AudioFormat;
use mix::STEP;
use rate::Rate;
pub use samples::{Block, Input};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A number of channels, a speaker, a rate or a gain that can't be converted.
    Unsupported,
    /// The samples or factors don't fit the format they came with.
    Mismatch,
    Allocation,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "unsupported audio format",
            Self::Mismatch => "audio samples don't fit their format",
            Self::Allocation => "audio buffer allocation failed",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Settings {
    /// How much of the bass channel goes to the left and right speaker if the target has none.
    pub bass: f32,
    /// Leave the factors as the standards have them, even if loud sound then goes beyond full scale. For apps with a
    /// limiter. Otherwise all factors are made smaller together, so that mixing can't do that.
    ///
    /// A change of rate still can with loud music, a little: the new samples lie between the old ones, where the sound
    /// may go higher. So limit or clamp before you turn the samples into integers.
    pub may_exceed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Converted {
    /// Can be zero, because a change of rate works in blocks.
    pub frames: usize,
    /// How much earlier than the first sample that went in with this call the first one that came out belongs.
    /// Zero if none came out.
    pub early: Duration,
}

pub struct Converter {
    to: AudioFormat,
    settings: Settings,
    /// The app's own table and the format it is for. The one in use is in `stage`.
    own: Option<(AudioFormat, Vec<f32>)>,
    stage: Option<Stage>,
}
impl Converter {
    /// A layout of 0 means the usual speakers for that many channels.
    ///
    /// Speakers without a centre need both left and right, so that every sound has a place to go.
    pub fn new(to: AudioFormat) -> Result<Self, Error> {
        Self::with_settings(to, Settings::default())
    }
    pub fn with_settings(to: AudioFormat, settings: Settings) -> Result<Self, Error> {
        let to = checked(to)?;
        if !settings.bass.is_finite() || !mix::front(to.layout) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            to,
            settings,
            own: None,
            stage: None,
        })
    }
    /// Replaces `out` with interleaved samples in the target format.
    ///
    /// If `from` isn't that of the last call, the rest of the old sound comes first. On an error `out` is empty and the
    /// converter is as it was before.
    pub fn convert(
        &mut self,
        from: AudioFormat,
        input: Input<'_>,
        out: &mut Vec<f32>,
    ) -> Result<Converted, Error> {
        out.clear();
        let from = checked(from)?;
        let frames = input.frames(from.channels.into()).ok_or(Error::Mismatch)?;
        if frames == 0 {
            return Ok(Converted::default());
        }
        // CNV-D13. Everything that can fail comes before the first change.
        let next = match &self.stage {
            Some(s) if s.from == from => None,
            _ => Some(Stage::new(from, self.to, self.table(from))?),
        };
        let old = self.stage.as_ref();
        let most = match &next {
            None => old.map_or(Some(0), |s| s.left(frames)),
            Some(n) => old
                .map_or(Some(0), |s| s.left(0))
                .and_then(|rest| n.left(frames)?.checked_add(rest)),
        };
        self.reserve(most, out)?;

        let early = old.map_or(Duration::ZERO, Stage::behind);
        if let Some(next) = next {
            if let Some(old) = &mut self.stage {
                old.finish(out);
            }
            self.stage = Some(next);
        }
        if let Some(stage) = &mut self.stage {
            stage.push(&input, frames, out);
        }
        Ok(self.converted(early, out))
    }
    /// Replaces `out` with what is still inside. Afterwards the converter is like new. Nothing goes in here, so
    /// [`early`](Converted::early) counts from the end of the sound.
    pub fn finish(&mut self, out: &mut Vec<f32>) -> Result<Converted, Error> {
        out.clear();
        self.reserve(self.stage.as_ref().map_or(Some(0), |s| s.left(0)), out)?;
        let Some(stage) = &mut self.stage else {
            return Ok(Converted::default());
        };
        let early = stage.behind();
        stage.finish(out);
        stage.reset();
        Ok(self.converted(early, out))
    }
    /// Forgets what is still inside. Call this after every seek or gap.
    pub fn reset(&mut self) {
        if let Some(stage) = &mut self.stage {
            stage.reset();
        }
    }
    /// The factors in use: one row per speaker out, with one factor per channel in. Empty before the first sound.
    pub fn matrix(&self) -> &[f32] {
        self.stage.as_ref().map_or(&[], |s| &s.table)
    }
    /// Uses the app's own table for sound in the format `from`, laid out as in [`matrix`](Self::matrix), for example with
    /// the factors that a Dolby track brings along. It counts from the next sound in that format on, replaces an earlier
    /// one then, and stays after a reset. Nothing keeps it from going beyond full scale.
    pub fn set_matrix(&mut self, from: AudioFormat, factors: &[f32]) -> Result<(), Error> {
        let from = checked(from)?;
        if factors.len() != usize::from(from.channels) * usize::from(self.to.channels)
            || !factors.iter().all(|f| f.is_finite())
        {
            return Err(Error::Mismatch);
        }
        self.own = Some((from, factors.to_vec()));
        // CNV-D13. Otherwise the rest of the present sound still needs its table.
        if let Some(stage) = self.stage.as_mut().filter(|s| s.from == from) {
            stage.table.copy_from_slice(factors);
        }
        Ok(())
    }
    fn table(&self, from: AudioFormat) -> Vec<f32> {
        match &self.own {
            Some((format, table)) if *format == from => table.clone(),
            _ => mix::table(from.layout, self.to.layout, self.settings),
        }
    }
    fn reserve(&self, frames: Option<usize>, out: &mut Vec<f32>) -> Result<(), Error> {
        frames
            .and_then(|n| n.checked_mul(self.to.channels.into()))
            .and_then(|n| out.try_reserve(n).ok())
            .ok_or(Error::Allocation)
    }
    fn converted(&self, early: Duration, out: &[f32]) -> Converted {
        let frames = out.len() / usize::from(self.to.channels);
        let early = if frames == 0 { Duration::ZERO } else { early };
        Converted { frames, early }
    }
}

/// CNV-D01, CNV-D03. The format with the speakers it really means.
fn checked(format: AudioFormat) -> Result<AudioFormat, Error> {
    if !(1..=8).contains(&format.channels) || !(1..=768_000).contains(&format.sample_rate) {
        return Err(Error::Unsupported);
    }
    let layout = mix::speakers(format).ok_or(Error::Unsupported)?;
    Ok(AudioFormat { layout, ..format })
}

/// The way from one format to the target.
struct Stage {
    from: AudioFormat,
    to: AudioFormat,
    table: Vec<f32>,
    /// `STEP` samples of each channel in.
    planes: Vec<f32>,
    rate: Option<Rate>,
    /// Frames in and out since the start.
    taken: u64,
    given: u64,
}
impl Stage {
    fn new(from: AudioFormat, to: AudioFormat, table: Vec<f32>) -> Result<Self, Error> {
        let rate = (from.sample_rate != to.sample_rate)
            .then(|| Rate::new(from, to))
            .transpose()?;
        Ok(Self {
            from,
            to,
            table,
            planes: vec![0.0; STEP * usize::from(from.channels)],
            rate,
            taken: 0,
            given: 0,
        })
    }
    fn reset(&mut self) {
        (self.taken, self.given) = (0, 0);
        if let Some(rate) = &mut self.rate {
            rate.reset();
        }
    }
    /// CNV-D11. Frames still to come if the sound ends after that many more.
    fn left(&self, more: usize) -> Option<usize> {
        let taken = u128::from(self.taken) + more as u128;
        let all = (taken * u128::from(self.to.sample_rate)).div_ceil(self.from.sample_rate.into());
        all.saturating_sub(self.given.into()).try_into().ok()
    }
    /// CNV-D11. How far what came out is behind what went in.
    fn behind(&self) -> Duration {
        behind(
            (self.taken, self.from.sample_rate),
            (self.given, self.to.sample_rate),
        )
    }
    fn push(&mut self, input: &Input<'_>, frames: usize, out: &mut Vec<f32>) {
        let before = out.len();
        self.taken += frames as u64;
        if let Input::Interleaved(block) = input
            && self.rate.is_none()
            && mix::straight(&self.table, self.from.channels.into())
        {
            block.append(out);
            self.given += frames as u64;
            return;
        }
        let mut at = 0;
        while at < frames {
            let n = STEP.min(frames - at);
            for (channel, plane) in self.planes.as_chunks_mut::<STEP>().0.iter_mut().enumerate() {
                input.read(channel, self.from.channels.into(), at, &mut plane[..n]);
            }
            at += n;
            match &mut self.rate {
                None => mix::emit(&self.table, &self.planes, STEP, 0..n, out),
                Some(rate) => rate.push(&self.table, &self.planes, n, out),
            }
        }
        self.given += ((out.len() - before) / usize::from(self.to.channels)) as u64;
    }
    fn finish(&mut self, out: &mut Vec<f32>) {
        let left = self.left(0).unwrap_or(0);
        if let Some(rate) = &mut self.rate {
            rate.finish(&self.table, left, out);
        }
    }
}

/// The difference between two places in time, each a number of samples at a rate.
fn behind(taken: (u64, u32), given: (u64, u32)) -> Duration {
    let (from, to) = (u128::from(taken.1), u128::from(given.1));
    // In units of 1 / (from * to) seconds.
    let units = (u128::from(taken.0) * to).saturating_sub(u128::from(given.0) * from);
    let second = from * to;
    let nanos = (units % second * 1_000_000_000 + second / 2) / second;
    Duration::from_secs((units / second) as u64) + Duration::from_nanos(nanos as u64)
}
