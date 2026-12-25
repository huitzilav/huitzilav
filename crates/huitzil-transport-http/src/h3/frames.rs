// SPDX-License-Identifier: MPL-2.0
//! Frames that `h3` 0.0.9 doesn't handle or doesn't tell about.
use bytes::{Buf, Bytes};
use std::collections::VecDeque;

const DATA: u64 = 0;
const GOAWAY: u64 = 7;
/// What Kestrel announces its end with. No request has that number, so `h3` ends the connection.
const KESTREL: u64 = (1 << 62) - 1;
/// The type of a stream, not of a frame.
const CONTROL: u64 = 0;

/// Leaves empty DATA frames out of an answer. They mean nothing (RFC 9114, section 7.2.1), but `h3`
/// takes one for the end of the answer (hyperium/h3#372). This can go when it no longer does.
#[derive(Default)]
pub(super) struct Frames {
    /// The start of a frame that has only come in part: its type and length.
    head: Vec<u8>,
    /// So much of the frame is still to come.
    left: u64,
}
impl Frames {
    /// Passes on what has come, without copying it, except for a type and length in several parts.
    pub fn pass(&mut self, mut data: Bytes, out: &mut VecDeque<Bytes>) {
        while !data.is_empty() {
            if self.left == 0 && !self.begin(&mut data, out) {
                continue;
            }
            let n = usize::try_from(self.left).map_or(data.len(), |n| n.min(data.len()));
            if n > 0 {
                out.push_back(data.split_to(n));
                self.left -= n as u64;
            }
        }
    }

    /// The answer is over. What is left of a frame is for `h3` to judge.
    pub fn end(&mut self, out: &mut VecDeque<Bytes>) {
        if !self.head.is_empty() {
            out.push_back(std::mem::take(&mut self.head).into());
        }
    }

    /// Whether a frame has begun that is to be passed on.
    fn begin(&mut self, data: &mut Bytes, out: &mut VecDeque<Bytes>) -> bool {
        if self.head.is_empty()
            && let Some((kind, length, size)) = head(data)
        {
            if kind == DATA && length == 0 {
                data.advance(size);
                return false;
            }
            // Together with its type and length.
            self.left = length.saturating_add(size as u64);
            return true;
        }
        self.head.push(data.get_u8());
        let Some((kind, length, _)) = head(&self.head) else {
            return false;
        };
        let head = std::mem::take(&mut self.head);
        if kind != DATA || length != 0 {
            out.push_back(head.into());
        }
        self.left = length;
        length != 0
    }
}

/// Reads along on a stream that the server has opened. `h3` tells that there was a GOAWAY, but not
/// which requests the server leaves out.
#[derive(Default)]
pub(super) struct Goodbye {
    /// What has come of the stream's type, of a frame's type and length, or of a GOAWAY.
    part: Vec<u8>,
    /// So much of another frame is still to come.
    left: u64,
    /// Whether this is the control stream, once that is known.
    control: Option<bool>,
}
impl Goodbye {
    /// The number in the last GOAWAY that is complete with this. Puts right what Kestrel sends.
    pub fn pass(&mut self, bytes: &mut Bytes) -> Option<u64> {
        let all = bytes.clone();
        let mut data = &all[..];
        let mut number = None;
        while !data.is_empty() && self.control != Some(false) {
            if self.left > 0 {
                let n = usize::try_from(self.left).map_or(data.len(), |n| n.min(data.len()));
                data = &data[n..];
                self.left -= n as u64;
                continue;
            }
            self.part.push(data[0]);
            data = &data[1..];
            if self.control.is_none() {
                self.control = varint(&self.part).map(|(kind, _)| kind == CONTROL);
                if self.control.is_some() {
                    self.part.clear();
                }
                continue;
            }
            let Some((kind, length, size)) = head(&self.part) else {
                continue;
            };
            // `h3` ends the connection if there is anything else in it than one number.
            if kind == GOAWAY && length <= 8 {
                if ((self.part.len() - size) as u64) < length {
                    continue;
                }
                let last = varint(&self.part[size..]).map(|(n, _)| n);
                number = last.or(number);
                if last == Some(KESTREL) {
                    // RFC 9114, section 5.2, has 2^62-4, which only differs in the last byte.
                    let mut right = bytes.to_vec();
                    right[all.len() - data.len() - 1] = 0xfc;
                    *bytes = right.into();
                }
            } else {
                self.left = length;
            }
            self.part.clear();
        }
        number
    }
}

/// A frame's type and length, and how many bytes they take.
fn head(data: &[u8]) -> Option<(u64, u64, usize)> {
    let (kind, a) = varint(data)?;
    let (length, b) = varint(&data[a..])?;
    Some((kind, length, a + b))
}

/// RFC 9000, section 16.
fn varint(data: &[u8]) -> Option<(u64, usize)> {
    let first = *data.first()?;
    let size = 1 << (first >> 6);
    let rest = data.get(1..size)?;
    let start = u64::from(first & 0x3f);
    Some((rest.iter().fold(start, |n, &b| n << 8 | u64::from(b)), size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passed(parts: &[&[u8]]) -> Vec<u8> {
        let (mut frames, mut out) = (Frames::default(), VecDeque::new());
        for part in parts {
            frames.pass(Bytes::copy_from_slice(part), &mut out);
        }
        frames.end(&mut out);
        assert!(out.iter().all(|b| !b.is_empty()));
        out.into_iter().flatten().collect()
    }

    #[test]
    fn only_empty_data_frames_are_left_out() {
        // An empty DATA frame in all sizes of numbers, HEADERS, DATA, an empty reserved frame, a long
        // DATA frame that begins with what looks like an empty one, and a cut one.
        let mut long = vec![0, 0x40, 70, 0, 0];
        long.resize(73, 7);
        let frames: [(&[u8], bool); 9] = [
            (&[0, 0], false),
            (&[1, 2, 0, 0], true),
            (&[0x40, 0, 0x40, 0], false),
            (&[0, 3, 0, 0, 0], true),
            (&[0, 0xc0, 0, 0, 0, 0, 0, 0, 0], false),
            (&[0x21, 0], true),
            (&[0x80, 0, 0, 0, 0], false),
            (&long, true),
            (&[0, 0x80, 0], true),
        ];
        let all: Vec<u8> = frames.iter().flat_map(|f| f.0).copied().collect();
        let kept = frames.iter().filter(|f| f.1);
        let kept: Vec<u8> = kept.flat_map(|f| f.0).copied().collect();
        assert_eq!(passed(&[&all]), kept);
        for size in 1..12 {
            let parts: Vec<_> = all.chunks(size).collect();
            assert_eq!(passed(&parts), kept, "{size}");
        }
        for at in 0..all.len() {
            assert_eq!(passed(&[&all[..at], &all[at..]]), kept, "{at}");
        }
    }

    #[test]
    fn the_control_stream_tells_which_requests_are_left_out() {
        // Settings, a long unknown frame with what looks like a GOAWAY, one GOAWAY, then a smaller
        // number in more bytes.
        let mut stream = vec![0, 4, 2, 7, 1, 0x21, 0x40, 80];
        stream.extend([7, 1, 0].repeat(27));
        stream.truncate(8 + 80);
        let first = stream.len() + 4;
        stream.extend([7, 2, 0x41, 0, 0x40, 7, 0x40, 4, 0x80, 0, 0, 8, 7, 0]);
        for size in 1..stream.len() {
            let mut goodbye = Goodbye::default();
            let mut all = vec![];
            for part in stream.chunks(size) {
                all.extend(goodbye.pass(&mut Bytes::copy_from_slice(part)));
            }
            let both_at_once = (first - 1) / size == (first + 7) / size;
            let expected: &[u64] = if both_at_once { &[8] } else { &[256, 8] };
            assert_eq!(all, expected, "{size}");
        }
        stream[0] = 3;
        assert_eq!(Goodbye::default().pass(&mut stream.into()), None);
    }

    #[test]
    fn the_number_from_kestrel_is_put_right() {
        let stream = [&[0, 4, 0, 7, 8][..], &[0xff; 8], &[7, 1, 4]].concat();
        let mut right = stream.clone();
        right[12] = 0xfc;
        for size in 1..=stream.len() {
            let mut goodbye = Goodbye::default();
            let parts = stream.chunks(size).flat_map(|part| {
                let mut part = Bytes::copy_from_slice(part);
                goodbye.pass(&mut part);
                part
            });
            assert_eq!(parts.collect::<Vec<_>>(), right, "{size}");
        }
    }

    #[test]
    fn whole_frames_stay_in_one_piece() {
        let (mut frames, mut out) = (Frames::default(), VecDeque::new());
        let data = Bytes::from_static(&[0, 3, 1, 2, 3, 0, 0, 0, 1, 9]);
        frames.pass(data.clone(), &mut out);
        assert_eq!(out, [data.slice(..5), data.slice(7..)]);
        assert_eq!(out[0].as_ptr(), data.as_ptr());
    }
}
