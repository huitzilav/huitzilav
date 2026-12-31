// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::first_times::incomplete;

/// How much of the first picture is looked at. What it says comes before the first slice.
const PICTURE_START: u64 = 16 * 1024;

/// The film for a second reader, up to `end`. A source that can't seek is read on for it, and the
/// bytes stay in the buffer for the packets (MKV-D59).
struct Ahead<'a, S> {
    film: &'a mut StreamReader<S>,
    end: u64,
}
impl<S: ByteSource> ByteSource for Ahead<'_, S> {
    fn read_at(&mut self, at: u64, out: &mut [u8]) -> Result<usize, IoError> {
        if !self.film.seekable() && at < self.end {
            while at >= self.film.buffered_to() && self.film.read_ahead()? {}
        }
        self.film.head(self.end).read_at(at, out)
    }
    fn size(&self) -> Option<u64> {
        Some(self.end)
    }
    fn seekable(&self) -> bool {
        true
    }
    fn aborted(&self) -> bool {
        self.film.aborted()
    }
}

impl<S: ByteSource, A: Allocator> MkvDemuxer<S, A> {
    /// MKV-D51. Inspect block headers in the first MiB of clusters once, until every picture
    /// and sound track has its time.
    /// Colour and brightness that the headers lack come from the film's first picture (MKV-D53).
    /// An interrupted probe leaves playback and the cached answer untouched.
    pub fn first_times(&mut self) -> Result<crate::FirstTimes, Error> {
        if let Some(t) = &self.first_times {
            return Ok(t.clone());
        }
        if !self.reader.seekable() {
            // Too late, the open didn't look at them and they may have passed.
            let unknown = vec![None; self.tracks.len()];
            return Ok(crate::FirstTimes::new(&self.tracks, unknown));
        }
        self.look_at_first_packets(self.first_cluster_offset)
    }

    /// `start` is in the first cluster or where that begins.
    pub(super) fn look_at_first_packets(&mut self, start: u64) -> Result<crate::FirstTimes, Error> {
        let end = self.first_cluster_offset.saturating_add(1 << 20);
        let film = &mut self.reader;
        let mut r = StreamReader::new(Ahead { film, end });
        r.seek_to(start);
        let mut starts = vec![None; self.tracks.len()];
        let mut timestamp = 0;
        while r.pos() < end && incomplete(&self.tracks, &starts) {
            let Some(Ok(h)) = r.read_element_header()? else {
                break;
            };
            match h.id {
                ID_CLUSTER => {
                    timestamp = 0;
                    continue;
                }
                ID_BLOCK_GROUP => continue,
                _ => {}
            }
            let Some(next) = h.end_offset() else { break };
            let len = next.saturating_sub(r.pos()).min(12) as usize;
            match h.id {
                ID_CLUSTER_TIMESTAMP if len <= 8 => {
                    let b = r.peek(len)?;
                    if b.len() < len {
                        break;
                    }
                    timestamp = parse_uint(&b[..len]).unwrap_or(0) as i64;
                }
                ID_SIMPLE_BLOCK | ID_BLOCK => {
                    let b = r.peek(len)?;
                    if let Ok((id, n)) = read_vint_uint(b)
                        && n + 3 <= len.min(b.len())
                        && let Some(i) = self.tracks.iter().position(|t| u64::from(t.id) == id)
                        && starts[i].is_none()
                        && let Some(st) = self.track_states.get(&(id as u32))
                    {
                        let rel = i16::from_be_bytes([b[n], b[n + 1]]);
                        // A keyframe that isn't laced.
                        let whole = h.id == ID_SIMPLE_BLOCK && b[n + 2] & 0x86 == 0x80;
                        let pts = timestamp
                            .saturating_add(rel.into())
                            .saturating_sub(st.delay_ticks);
                        let den =
                            u128::from(st.output_sample_rate) * u128::from(self.timestamp_scale);
                        let trim = (u128::from(st.priming_samples) * 1_000_000_000 + den / 2)
                            .checked_div(den)
                            .unwrap_or(0);
                        starts[i] = Some(pts.saturating_add(trim as i64));
                        let plain = whole && st.encodings.is_empty();
                        if plain && self.pending_keyframes.wants(&self.tracks[i]) {
                            let picture = r.peek((next - r.pos()).min(PICTURE_START) as usize)?;
                            if let Some(start) = picture.get(n + 3..) {
                                self.pending_keyframes.look(&mut self.tracks[i], start);
                            }
                        }
                    }
                }
                _ => {}
            }
            r.seek_to(next);
        }
        let times = crate::FirstTimes::new(&self.tracks, starts);
        self.first_times = Some(times.clone());
        Ok(times)
    }
}
