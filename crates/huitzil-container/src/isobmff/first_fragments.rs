// SPDX-License-Identifier: MPL-2.0
//! What an open learns from the first fragments of an MP4. The header of such a file has no table
//! of durations, so the frame rate comes from there, and so do the first times.
use super::{BoxHeader, Error, MoofData, OPEN_PROBE_SIZE, parse_box_header_slice, parse_moof};
use huitzil_core::{AllocError, ByteSource, IoError, Limits, Rational};

/// How far from the header a fragment may begin to be one of the first, and how many they are.
pub(super) const NEAR: usize = 1 << 20;
pub(super) const MOST: usize = 32;
/// More pictures than this don't make the rate any more exact.
const PICTURES: usize = 1000;

/// What was read behind the header. More bytes are only ever added at the end, so that the packets
/// are read from here too.
pub(super) struct Behind<'a, S> {
    pub source: &'a mut S,
    pub buf: &'a mut Vec<u8>,
    /// Where `buf` starts in the file.
    pub base: u64,
    /// Up to where bytes that have yet to arrive may be waited for.
    pub until: u64,
}

impl<S: ByteSource> Behind<'_, S> {
    /// Whether there are `need` bytes in the buffer.
    fn has(&mut self, need: usize) -> Result<bool, Error> {
        while self.buf.len() < need {
            let have = self.buf.len();
            let at = self.base.saturating_add(have as u64);
            if self.base.saturating_add(need as u64) > self.until {
                return Ok(false);
            }
            if self.source.aborted() {
                return Err(Error::Io(IoError::Aborted));
            }
            let len = (self.until - at).min(OPEN_PROBE_SIZE as u64) as usize;
            self.buf
                .try_reserve(len)
                .map_err(|_| AllocError::OutOfMemory { requested: len })?;
            self.buf.resize(have + len, 0);
            let read = self.source.read_at(at, &mut self.buf[have..]);
            let more = read.as_ref().map_or(0, |&n| n);
            self.buf.truncate(have + more);
            if read? == 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn header(&mut self, pos: usize) -> Result<Option<BoxHeader>, Error> {
        // A long size and the id of a `uuid` make it longer.
        for len in [8, 16, 24, 32] {
            if !self.has(pos.saturating_add(len))? {
                break;
            }
            if let Some(header) = parse_box_header_slice(self.buf, pos) {
                return Ok(Some(header));
            }
        }
        Ok(None)
    }

    /// MP4-D63. The durations in the first fragment of each of the `tracks`, which come with the
    /// duration of samples that don't say. What is looked at depends on the file alone, not on how
    /// much of it was there already.
    pub fn durations(
        &mut self,
        start: usize,
        mut tracks: Vec<(u32, u32)>,
        limits: &Limits,
    ) -> Result<Vec<(u32, Vec<u32>)>, Error> {
        let end = start.saturating_add(usize::try_from(limits.max_box_size).unwrap_or(usize::MAX));
        let mut found = Vec::new();
        let mut fragments = 0;
        let mut pos = start;
        while !tracks.is_empty()
            && fragments < MOST
            && pos < end.min(start.saturating_add(NEAR))
            && let Some(h) = self.header(pos)?
            && let Some(size) = h.total_size
            && (h.header_size..=(end - pos) as u64).contains(&size)
        {
            let next = pos + size as usize;
            if &h.box_type == b"moof" {
                if !self.has(next)? {
                    break;
                }
                fragments += 1;
                let payload = &self.buf[pos + h.header_size as usize..next];
                if let Ok(moof) = parse_moof(payload, limits) {
                    tracks.retain(|&(id, default)| {
                        let durations = durations(&moof, id, default);
                        let durations: Vec<_> = durations.take(PICTURES).collect();
                        let missing = durations.is_empty();
                        if !missing {
                            found.push((id, durations));
                        }
                        missing
                    });
                }
            }
            pos = next;
        }
        Ok(found)
    }
}

/// How long the samples of a track in this fragment take. `default` is for those that don't say.
fn durations(moof: &MoofData, track: u32, default: u32) -> impl Iterator<Item = u32> {
    let trafs = moof.trafs.iter().filter(move |t| t.tfhd.track_id == track);
    trafs.flat_map(move |traf| {
        let default = traf.tfhd.default_sample_duration.unwrap_or(default);
        let samples = traf.truns.iter().flat_map(|run| &run.samples);
        samples.map(move |s| s.duration.unwrap_or(default))
    })
}

/// An empty fragment of a track says neither when nor how fast it plays.
pub(super) fn has_samples(moof: &MoofData, track: u32) -> bool {
    durations(moof, track, 0).next().is_some()
}

/// MP4-D30. `named` is the rate in the picture header.
pub(super) fn rate(scale: u32, durations: &[u32], named: Option<Rational>) -> Option<Rational> {
    let (_, but_last) = durations.split_last()?;
    // The next fragment goes on behind the last picture, so its duration counts too. But where the
    // film ends it may be a guess.
    let usual = usual_rate(scale, durations, named).or_else(|| usual_rate(scale, but_last, named));
    if usual.is_some() || scale == 0 {
        return usual;
    }
    let mut sorted = durations.to_vec();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    // The clock may be too coarse for so few pictures, or their times too irregular. The header
    // is right then, unless it is about something else.
    let near = |r: &Rational| {
        let period = u128::from(scale) * u128::from(r.den);
        (u128::from(median) * u128::from(r.num)).abs_diff(period) <= period / 4
    };
    named.filter(near).or_else(|| {
        let same = sorted.iter().filter(|&&d| d == median).count();
        (same * 2 > sorted.len()).then(|| crate::reduced_rate(scale, median.into()))?
    })
}

/// A fragment is short and may begin anywhere in the film. So its first picture is as inexact as
/// the others, and what counts is how far the distances to a steady rate are apart.
fn usual_rate(scale: u32, durations: &[u32], named: Option<Rational>) -> Option<Rational> {
    let shortest = *durations.iter().filter(|&&d| d > 0).min()?;
    let same = durations.iter().all(|&d| d == shortest);
    // The same duration every time says nothing about how coarse the clock is.
    let tested = if same { &durations[..1] } else { durations };
    let limit = if same {
        1
    } else {
        let unit = (durations.iter()).fold(0, |unit, &d| crate::gcd_u64(unit, d.into()));
        // Rounded once for the time a picture is shown, and once more for its place in the file.
        // Pictures that are missing make a large unit too, but not because of the clock.
        (2 * unit).min(u64::from(shortest) / 2)
    };
    crate::best_rate(|num, den| {
        let step = i128::from(scale) * den as i128;
        let (mut distance, mut lowest, mut highest) = (0, 0, 0);
        for &d in tested {
            distance += i128::from(d) * num as i128 - step;
            lowest = distance.min(lowest);
            highest = distance.max(highest);
        }
        let apart = (highest - lowest) as u128;
        let named = named.is_some_and(|r| (r.num.into(), r.den.into()) == (num, den));
        (apart < u128::from(limit) * num).then_some(if named { 0 } else { apart })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pictures on a clock of milliseconds that is written with 16 ticks for each, beginning
    /// `phase` thousandths of a millisecond behind one of them.
    fn rounded(fps: Rational, phase: u64, count: u64) -> Vec<u32> {
        let ms = |n| {
            let us = n * 1_000_000 * u64::from(fps.den) / u64::from(fps.num);
            (us + phase + 500) / 1000
        };
        (0..count)
            .map(|n| 16 * (ms(n + 1) - ms(n)) as u32)
            .collect()
    }

    #[test]
    fn fragments_from_anywhere_in_a_film() {
        let rates = [(24000, 1001), (24, 1), (25, 1), (30000, 1001), (30, 1)];
        for (num, den) in rates {
            let fps = Rational::new(num, den);
            for phase in 0..1000 {
                // A second is always enough, and half a second if the picture header agrees.
                let second = rounded(fps, phase, u64::from(num / den) + 1);
                let half = &second[..second.len() / 2];
                let found = rate(16000, &second, None);
                assert_eq!(found, Some(fps), "{phase}");
                let found = rate(16000, half, Some(fps));
                assert_eq!(found, Some(fps), "{phase}");
                // A header that is wrong changes nothing.
                let wrong = Some(Rational::new(50, 1));
                let found = rate(16000, half, wrong);
                assert_eq!(found, rate(16000, half, None));
            }
        }
    }

    #[test]
    fn other_fragments() {
        let of = |scale, d: &[u32]| rate(scale, d, None);
        let film = Some(Rational::new(24000, 1001));
        assert_eq!(of(24000, &[1001; 12]), film);
        // Cut off to a microsecond, each time.
        assert_eq!(of(1_000_000, &[41708; 100]), film);
        assert_eq!(of(90000, &[3753, 3754, 3754, 3754, 3753, 9]), film);
        // Two fragments that follow each other, and the start of another film, all with B-frames.
        let of_ms = |d: &[u32]| of(16000, &d.iter().map(|d| d * 16).collect::<Vec<_>>());
        let first = [41, 42, 42, 41, 42, 42, 42, 41, 42, 42, 41, 42];
        assert_eq!(of_ms(&first), film);
        let next = [42, 42, 41, 42, 42, 41, 42, 42, 41, 42, 42, 42];
        assert_eq!(of_ms(&next), film);
        let start = [33, 34, 33, 34, 33, 33, 34, 33, 34, 33, 33, 34, 33, 33, 34];
        assert_eq!(of_ms(&start), Some(Rational::new(30000, 1001)));
        // One picture for two and for three fields.
        assert_eq!(of(60000, &[2002, 3003, 2002, 3003, 2002, 3003, 1]), film);
        // A picture is missing.
        let pal = Some(Rational::new(25, 1));
        assert_eq!(of(1000, &[40, 40, 80, 40, 40]), pal);
        assert_eq!(of(1000, &[40]), pal);
        assert_eq!(of(1000, &[40, 7]), pal);
        assert_eq!(of(1000, &[]), None);
        assert_eq!(of(1000, &[0, 0, 0]), None);
        assert_eq!(of(0, &[1, 2, 3]), None);
        let slow = Some(Rational::new(1, u32::MAX));
        assert_eq!(of(1, &[u32::MAX, 1, u32::MAX, 1, u32::MAX]), slow);
        // No duration is that of most pictures.
        assert_eq!(of(90000, &[2700, 3300, 2950, 3100, 2850]), None);
    }

    /// The picture header knows better if there is too little to go by, unless it can't be right.
    #[test]
    fn the_picture_header_helps() {
        let of = |scale, d: &[u32], num, den| rate(scale, d, Some(Rational::new(num, den)));
        let is = |num, den| Some(Rational::new(num, den));
        let jitter = [2700, 3300, 2950, 3100, 2850];
        assert_eq!(of(90000, &jitter, 30, 1), is(30, 1));
        assert_eq!(of(1000, &[39, 41, 40, 41, 39], 25, 1), is(25, 1));
        assert_eq!(of(90000, &[3690], 25, 1), is(25, 1));
        assert_eq!(of(1000, &[67; 8], 15, 1), is(15, 1));
        assert_eq!(of(1000, &[17], 60, 1), is(60, 1));
        assert_eq!(of(1000, &[41], 24000, 1001), is(24000, 1001));
        assert_eq!(of(16000, &[656], 24000, 1001), is(24000, 1001));
        let missing = [42, 42, 41, 83, 42, 42, 41, 42].map(|d| d * 16);
        assert_eq!(of(16000, &missing, 24000, 1001), is(24000, 1001));
        // It says 30 because it was made for a faster camera.
        assert_eq!(of(90000, &[9000; 8], 30, 1), is(10, 1));
        assert_eq!(of(24000, &[1001; 8], 25, 1), is(24000, 1001));
    }
}
