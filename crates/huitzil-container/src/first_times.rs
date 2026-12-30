// SPDX-License-Identifier: MPL-2.0
#[cfg(any(feature = "matroska", feature = "isobmff"))]
use huitzil_core::{ByteSource, IoError};
#[cfg(any(
    feature = "matroska",
    feature = "isobmff",
    feature = "mpegts",
    feature = "avi"
))]
use huitzil_core::{Track, TrackKind};

/// First presentation times in track order and the earliest audio or video time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstTimes {
    /// Track ticks, after removing audio lead-in. None means unknown.
    pub starts: Vec<Option<i64>>,
    /// Microseconds on the original packet clock.
    pub zero_us: Option<i64>,
}

#[cfg(any(
    feature = "matroska",
    feature = "isobmff",
    feature = "mpegts",
    feature = "avi"
))]
impl FirstTimes {
    pub(crate) fn new(tracks: &[Track], starts: Vec<Option<i64>>) -> Self {
        let zero_us = tracks
            .iter()
            .zip(&starts)
            .filter(|(t, _)| played(t))
            .filter_map(|(t, &start)| {
                let tb = t.time_base;
                Some(crate::sat_i64(
                    (i128::from(start?) * i128::from(tb.num) * 1_000_000)
                        .checked_div(i128::from(tb.den))?,
                ))
            })
            .min();
        Self { starts, zero_us }
    }
}

#[cfg(any(
    feature = "matroska",
    feature = "isobmff",
    feature = "mpegts",
    feature = "avi"
))]
fn played(t: &Track) -> bool {
    matches!(t.kind, TrackKind::Audio | TrackKind::Video)
}

/// Whether some picture or sound track has no time yet. Subtitles may begin much later.
#[cfg(any(feature = "matroska", feature = "isobmff"))]
pub(crate) fn incomplete(tracks: &[Track], starts: &[Option<i64>]) -> bool {
    let mut all = tracks.iter().zip(starts);
    all.any(|(t, start)| played(t) && start.is_none())
}

/// A separate cursor borrows the playback buffer. Never advance a forward-only source.
#[cfg(any(feature = "matroska", feature = "isobmff"))]
pub(crate) struct Head<'a, S> {
    pub source: &'a mut S,
    pub offset: u64,
    pub bytes: &'a [u8],
    pub end: u64,
}
#[cfg(any(feature = "matroska", feature = "isobmff"))]
impl<S: ByteSource> ByteSource for Head<'_, S> {
    fn read_at(&mut self, at: u64, out: &mut [u8]) -> Result<usize, IoError> {
        let n = self.end.saturating_sub(at).min(out.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        if let Some(data) = at
            .checked_sub(self.offset)
            .and_then(|i| self.bytes.get(usize::try_from(i).ok()?..))
            .filter(|s| !s.is_empty())
        {
            let n = n.min(data.len());
            out[..n].copy_from_slice(&data[..n]);
            return Ok(n);
        }
        if !self.source.seekable() {
            return Ok(0);
        }
        self.source.read_at(at, &mut out[..n])
    }
    fn size(&self) -> Option<u64> {
        Some(self.end)
    }
    fn seekable(&self) -> bool {
        true
    }
    fn aborted(&self) -> bool {
        self.source.aborted()
    }
}
