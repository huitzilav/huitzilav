// SPDX-License-Identifier: MPL-2.0
use crate::{
    AudioFormat, Error,
    mix::{STEP, emit, mix},
};
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Resampler, SincInterpolationParameters, WindowFunction,
    audioadapter_buffers::direct::SequentialSlice,
};

/// CNV-D12, CNV-D14. Changes the rate in blocks of the library's size, so that the packets make no difference and no
/// buffer grows.
pub(crate) struct Rate {
    library: Box<dyn Resampler<f32> + Send>,
    /// Passes the channels on after the library, if they were mixed before.
    straight: Option<Vec<f32>>,
    channels: usize,
    /// The next block, one channel after the other, and how much of it is there.
    input: Vec<f32>,
    filled: usize,
    output: Vec<f32>,
    /// What is left of the library's delay at the start.
    skip: usize,
}
impl Rate {
    pub(crate) fn new(from: AudioFormat, to: AudioFormat) -> Result<Self, Error> {
        // CNV-D10. The library gets the fewer channels.
        let channels = usize::from(from.channels.min(to.channels));
        let straight = (to.channels < from.channels).then(|| {
            (0..channels * channels)
                .map(|i| f32::from(i % (channels + 1) == 0))
                .collect()
        });
        let library = library(from.sample_rate, to.sample_rate, channels)?;
        Ok(Self {
            input: vec![0.0; library.input_frames_max() * channels],
            output: vec![0.0; library.output_frames_max() * channels],
            filled: 0,
            skip: library.output_delay(),
            library,
            straight,
            channels,
        })
    }
    pub(crate) fn reset(&mut self) {
        self.library.reset();
        self.filled = 0;
        self.skip = self.library.output_delay();
    }
    /// Takes the first `frames` samples of each of the `planes`, which are `STEP` apart.
    pub(crate) fn push(
        &mut self,
        table: &[f32],
        planes: &[f32],
        frames: usize,
        out: &mut Vec<f32>,
    ) {
        let inputs = planes.len() / STEP;
        let stride = self.input.len() / self.channels;
        let mut at = 0;
        while at < frames {
            let n = (self.library.input_frames_next() - self.filled).min(frames - at);
            for (channel, plane) in self.input.chunks_exact_mut(stride).enumerate() {
                let to = &mut plane[self.filled..][..n];
                if self.straight.is_some() {
                    mix(&table[channel * inputs..][..inputs], planes, STEP, at, to);
                } else {
                    to.copy_from_slice(&planes[channel * STEP + at..][..n]);
                }
                for x in to {
                    *x = if x.abs() <= LOUDEST { *x } else { 0.0 };
                }
            }
            at += n;
            self.filled += n;
            if self.filled == self.library.input_frames_next() {
                self.block(table, usize::MAX, out);
            }
        }
    }
    /// CNV-D11. Feeds silence until `left` more frames are out.
    pub(crate) fn finish(&mut self, table: &[f32], mut left: usize, out: &mut Vec<f32>) {
        let stride = self.input.len() / self.channels;
        while left > 0 {
            let need = self.library.input_frames_next();
            for plane in self.input.chunks_exact_mut(stride) {
                plane[self.filled..need].fill(0.0);
            }
            left -= self.block(table, left, out);
        }
    }
    /// Runs the library on a full block, appends at most so many frames and says how many.
    fn block(&mut self, table: &[f32], most: usize, out: &mut Vec<f32>) -> usize {
        self.filled = 0;
        let size = self.input.len() / self.channels;
        let stride = self.output.len() / self.channels;
        let made = match (
            SequentialSlice::new(&self.input, self.channels, size),
            SequentialSlice::new_mut(&mut self.output, self.channels, stride),
        ) {
            (Ok(input), Ok(mut output)) => {
                self.library.process_into_buffer(&input, &mut output, None)
            }
            _ => unreachable!("the buffers have these sizes"),
        };
        // It only fails if a buffer is too small, and these are as large as it asked for.
        let (_, made) = made.expect("large enough buffers");
        let cut = self.skip.min(made);
        self.skip -= cut;
        let n = (made - cut).min(most);
        let table = self.straight.as_deref().unwrap_or(table);
        emit(table, &self.output, stride, cut..cut + n, out);
        n
    }
}

/// CNV-D02. Beyond this the library's sums could overflow, and then it panics.
const LOUDEST: f32 = 1e20;

/// CNV-D01. Rates further apart only come from damaged headers. Each frame would become hundreds.
const FURTHEST: u32 = 256;

/// CNV-D10. Something of the library for two rates and so many channels.
fn library(from: u32, to: u32, channels: usize) -> Result<Box<dyn Resampler<f32> + Send>, Error> {
    let low = from.min(to);
    if from.max(to) / low >= FURTHEST {
        return Err(Error::Unsupported);
    }
    let (from, to) = (from as usize, to as usize);
    // Its blocks last a multiple of one second divided by the greatest common factor.
    if common_factor(from, to) >= 20 {
        // Half a thousand samples at the lower rate, but at most 50 ms.
        let block = (low / 20).min(512) as usize * from / low as usize;
        let fft = Fft::new(from, to, block, channels, FixedSync::Both);
        return Ok(Box::new(fft.map_err(|_| Error::Unsupported)?));
    }
    // For a lower rate the filter has to be longer. Up to a sixteenth of the rate it is as good as for others.
    let length = 256 * from.div_ceil(to).min(16);
    let filter = SincInterpolationParameters::new(length, WindowFunction::BlackmanHarris2);
    // The side with more samples has the fixed size, which limits the buffers.
    let fixed = if from > to {
        FixedAsync::Input
    } else {
        FixedAsync::Output
    };
    let sinc = Async::new_sinc(to as f64 / from as f64, 1.0, &filter, STEP, channels, fixed);
    Ok(Box::new(sinc.map_err(|_| Error::Unsupported)?))
}
fn common_factor(a: usize, b: usize) -> usize {
    if b == 0 { a } else { common_factor(b, a % b) }
}
