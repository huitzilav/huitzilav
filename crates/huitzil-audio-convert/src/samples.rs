// SPDX-License-Identifier: MPL-2.0

/// Samples in the form the decoder has them, in the byte order of the machine.
#[derive(Debug, Clone, Copy)]
pub enum Block<'a> {
    /// Unsigned, with silence at 128.
    U8(&'a [u8]),
    S16(&'a [i16]),
    /// Full range. 24-bit samples belong in the upper bits.
    S32(&'a [i32]),
    F32(&'a [f32]),
    F64(&'a [f64]),
}
#[derive(Debug, Clone, Copy)]
pub enum Input<'a> {
    /// One frame after the other.
    Interleaved(Block<'a>),
    /// One block per channel, all of the same length.
    Planar(&'a [Block<'a>]),
}

impl Block<'_> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::U8(s) => s.len(),
            Self::S16(s) => s.len(),
            Self::S32(s) => s.len(),
            Self::F32(s) => s.len(),
            Self::F64(s) => s.len(),
        }
    }
    /// Appends all samples as they are.
    pub(crate) fn append(&self, out: &mut Vec<f32>) {
        let start = out.len();
        if let Self::F32(s) = self {
            // Copying and checking apart is faster than both in one, and nearly all sound is fine.
            out.extend_from_slice(s);
            if !all_finite(s) {
                out[start..].iter_mut().for_each(|x| *x = finite(*x));
            }
        } else {
            out.resize(start + self.len(), 0.0);
            self.read(0, 1, 0, &mut out[start..]);
        }
    }
    /// CNV-D02. Reads one channel of so many from the frame `at` on.
    pub(crate) fn read(&self, channel: usize, channels: usize, at: usize, to: &mut [f32]) {
        let place = (channel, channels, at);
        match self {
            Self::U8(s) => read(s, place, to, |x| (f32::from(x) - 128.0) / 128.0),
            Self::S16(s) => read(s, place, to, |x| f32::from(x) / 32768.0),
            Self::S32(s) => read(s, place, to, |x| x as f32 / 2_147_483_648.0),
            Self::F32(s) => read(s, place, to, finite),
            Self::F64(s) => read(s, place, to, |x| finite(x as f32)),
        }
    }
}
impl Input<'_> {
    /// CNV-D01. Frames, if the samples fit that many channels.
    pub(crate) fn frames(&self, channels: usize) -> Option<usize> {
        match self {
            Self::Interleaved(block) => {
                let n = block.len();
                n.is_multiple_of(channels).then_some(n / channels)
            }
            Self::Planar(blocks) => {
                let n = blocks.first()?.len();
                (blocks.len() == channels && blocks.iter().all(|b| b.len() == n)).then_some(n)
            }
        }
    }
    /// Reads one channel of so many from the frame `at` on.
    pub(crate) fn read(&self, channel: usize, channels: usize, at: usize, to: &mut [f32]) {
        match self {
            Self::Interleaved(block) => block.read(channel, channels, at, to),
            Self::Planar(blocks) => blocks[channel].read(0, 1, at, to),
        }
    }
}

fn read<T: Copy>(
    from: &[T],
    (channel, channels, at): (usize, usize, usize),
    to: &mut [f32],
    float: impl Fn(T) -> f32,
) {
    let from = &from[at * channels..];
    if channels == 1 {
        // The compiler makes much more of this than of frames with one sample.
        for (to, &x) in to.iter_mut().zip(from) {
            *to = float(x);
        }
    } else {
        for (to, frame) in to.iter_mut().zip(from.chunks_exact(channels)) {
            *to = float(frame[channel]);
        }
    }
}
pub(crate) fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}
/// Zero times anything else isn't zero. Sixteen sums let the compiler work on many samples at once.
fn all_finite(samples: &[f32]) -> bool {
    let (blocks, rest) = samples.as_chunks::<16>();
    let mut sums = [0.0; 16];
    for block in blocks {
        for (sum, x) in sums.iter_mut().zip(block) {
            *sum += x * 0.0;
        }
    }
    sums.iter().all(|&s| s == 0.0) && rest.iter().all(|x| x.is_finite())
}
