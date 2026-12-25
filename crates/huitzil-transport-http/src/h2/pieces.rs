// SPDX-License-Identifier: MPL-2.0
//! `h2` hands over complete DATA frames only. Go's server puts 32 KiB into one, which takes two
//! round trips on a new connection, or three if another answer gets in between. This passes on
//! what has arrived of a frame as a frame of its own. Every piece costs processor time, and later
//! the rest of a frame follows at once, so this ends soon after the start and after every pause.
use crate::gather::{PAUSE, WAITED};
use std::io::{self, BufRead};
use std::time::Duration;
use tokio::io::ReadBuf;

const HEADER: usize = 9;
const DATA: u8 = 0;
const END_STREAM: u8 = 1;
const PADDED: u8 = 8;
/// For so many bytes after a pause, frames go on in pieces and nothing gathers, except while plenty
/// is in hand (HTTP-D90).
const FRESH: usize = WAITED;

/// RFC 9113, section 4.1. What `h2` gets are complete frames again, and each stream and the flow
/// control count the same bytes as before.
pub(crate) struct Pieces {
    header: [u8; HEADER],
    /// How much of the header is here.
    read: usize,
    /// How much of it still has to go out.
    outgoing: usize,
    /// What is still to come of the frame, and of the piece that goes out now.
    left: usize,
    piece: usize,
    flags: u8,
    /// How much still comes in pieces.
    fresh: usize,
    /// What the input has at hand.
    pub ready: usize,
}

impl Pieces {
    pub fn new(ready: usize) -> Self {
        Self {
            header: [0; HEADER],
            read: 0,
            outgoing: 0,
            left: 0,
            piece: 0,
            flags: 0,
            fresh: FRESH,
            ready,
        }
    }

    /// Nothing at all had arrived for so long before what comes now.
    pub fn paused(&mut self, pause: Duration) {
        if pause >= PAUSE {
            self.fresh = FRESH;
        }
    }

    /// Leaves `out` as it is when nothing can go out before more arrives.
    pub fn read(&mut self, input: &mut impl BufRead, out: &mut ReadBuf<'_>) -> io::Result<()> {
        while out.remaining() > 0 {
            let room = out.remaining();
            if self.outgoing > 0 {
                let k = self.outgoing.min(room);
                let from = HEADER - self.outgoing;
                out.put_slice(&self.header[from..from + k]);
                self.outgoing -= k;
                continue;
            }
            if self.ready == 0 {
                break;
            }
            if self.piece > 0 {
                let data = input.fill_buf()?;
                let k = self.piece.min(room).min(self.ready).min(data.len());
                if k == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                out.put_slice(&data[..k]);
                input.consume(k);
                self.piece -= k;
                self.left -= k;
                self.ready -= k;
                self.fresh = self.fresh.saturating_sub(k);
            } else if self.left > 0 {
                self.begin(self.left.min(self.ready));
            } else {
                let end = HEADER.min(self.read + self.ready);
                input.read_exact(&mut self.header[self.read..end])?;
                self.ready -= end - self.read;
                self.read = end;
                if end == HEADER {
                    self.frame();
                }
            }
        }
        Ok(())
    }

    /// A new header is complete.
    fn frame(&mut self) {
        let [a, b, c, kind, flags, ..] = self.header;
        self.read = 0;
        self.left = u32::from_be_bytes([0, a, b, c]) as usize;
        self.flags = flags;
        // The others go out as they are, also while they are still arriving.
        if kind != DATA || flags & PADDED != 0 || self.left == 0 || self.fresh == 0 {
            self.begin(self.left);
        }
    }

    fn begin(&mut self, piece: usize) {
        self.header[..3].copy_from_slice(&(piece as u32).to_be_bytes()[1..]);
        // The stream ends with the last piece.
        self.header[4] = if piece < self.left {
            self.flags & !END_STREAM
        } else {
            self.flags
        };
        (self.outgoing, self.piece) = (HEADER, piece);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let mut f = (payload.len() as u32).to_be_bytes()[1..].to_vec();
        f.extend([kind, flags]);
        f.extend(stream.to_be_bytes());
        f.extend(payload);
        f
    }

    /// Splits complete frames: kind, flags, stream and payload.
    fn frames(mut data: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let mut found = vec![];
        while !data.is_empty() {
            let len = u32::from_be_bytes([0, data[0], data[1], data[2]]) as usize;
            let stream = u32::from_be_bytes(data[5..9].try_into().unwrap());
            found.push((data[3], data[4], stream, data[9..9 + len].to_vec()));
            data = &data[9 + len..];
        }
        found
    }

    /// What goes out when `input` arrives in parts of these sizes and is taken in reads of `room`.
    fn pass(input: &[u8], sizes: &[usize], room: usize) -> Vec<Vec<u8>> {
        let mut p = Pieces::new(0);
        let (mut at, mut sizes) = (0, sizes.iter().cycle());
        let mut steps = vec![];
        while at < input.len() {
            let mut part = &input[at..input.len().min(at + sizes.next().unwrap())];
            at += part.len();
            let mut out = vec![];
            loop {
                let mut buf = vec![0; room];
                let mut buf = ReadBuf::new(&mut buf);
                p.ready = part.len();
                p.read(&mut part, &mut buf).unwrap();
                if buf.filled().is_empty() {
                    break;
                }
                out.extend(buf.filled());
            }
            assert!(part.is_empty(), "nothing stays behind");
            steps.push(out);
        }
        steps
    }

    #[test]
    fn passes_on_what_has_arrived() {
        let film: Vec<u8> = (0..32_768u32).map(|i| i as u8).collect();
        let input = frame(DATA, END_STREAM, 3, &film);
        let steps = pass(&input, &[14_000, usize::MAX >> 1], 8192);
        let first = frames(&steps[0]);
        assert_eq!(first, [(DATA, 0, 3, film[..13_991].to_vec())]);
        let rest = frames(&steps[1]);
        assert_eq!(rest, [(DATA, END_STREAM, 3, film[13_991..].to_vec())]);
    }

    #[test]
    fn complete_frames_stay_as_they_are() {
        let mut input = frame(4, 0, 0, &[7; 18]);
        input.extend(frame(DATA, END_STREAM, 1, &[1; 3000]));
        input.extend(frame(DATA, END_STREAM, 5, &[]));
        input.extend(frame(DATA, PADDED, 7, &[4, 1, 1, 0, 0, 0, 0]));
        input.extend(frame(6, 1, 0, &[9; 8]));
        assert_eq!(pass(&input, &[usize::MAX >> 1], 1 << 16), [input]);
    }

    /// The sizes of the frames that come out of whole frames of 32 KiB, which arrive in two parts.
    fn sizes(p: &mut Pieces, frames_in: usize) -> Vec<usize> {
        let input = frame(DATA, 0, 1, &[3; 32_768]);
        let mut out = vec![];
        for _ in 0..frames_in {
            for mut part in [&input[..16_384], &input[16_384..]] {
                p.ready = part.len();
                let mut buf = vec![0; 1 << 16];
                let mut buf = ReadBuf::new(&mut buf);
                p.read(&mut part, &mut buf).unwrap();
                assert!(part.is_empty(), "nothing stays behind");
                out.extend(buf.filled());
            }
        }
        frames(&out).iter().map(|f| f.3.len()).collect()
    }

    #[test]
    fn in_pieces_only_after_a_pause() {
        let mut p = Pieces::new(0);
        let pieces = [[16_375, 16_393]; FRESH / 32_768].concat();
        assert_eq!(sizes(&mut p, pieces.len() / 2), pieces);
        assert_eq!(sizes(&mut p, 3), [32_768; 3]);
        p.paused(PAUSE / 2);
        assert_eq!(sizes(&mut p, 1), [32_768]);
        p.paused(PAUSE);
        assert_eq!(sizes(&mut p, pieces.len() / 2), pieces);
        assert_eq!(sizes(&mut p, 1), [32_768]);
    }

    /// Whatever the sizes, every stream gets the same bytes and one end, and all other frames
    /// arrive unchanged and in order.
    #[test]
    fn any_sizes() {
        let mut seed = 5u32;
        let mut draw = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % n
        };
        for _ in 0..400 {
            let mut input = vec![];
            for _ in 0..1 + draw(12) {
                let kind = [DATA, DATA, DATA, 1, 4, 8][draw(6) as usize];
                let flags = [0, END_STREAM, 4, PADDED, PADDED | END_STREAM][draw(5) as usize];
                let payload: Vec<u8> = (0..draw(700)).map(|i| (i * 7) as u8).collect();
                input.extend(frame(kind, flags, 1 + draw(3), &payload));
            }
            let sizes: Vec<_> = (0..5).map(|_| 1 + draw(400) as usize).collect();
            let out = pass(&input, &sizes, 1 + draw(64) as usize).concat();
            let mut whole = vec![];
            let mut open = None;
            for (kind, flags, stream, payload) in frames(&out) {
                let cut = kind == DATA && flags & PADDED == 0;
                match (&mut open, whole.last_mut()) {
                    (Some(left), Some((_, f, id, data))) => {
                        let data: &mut Vec<u8> = data;
                        assert!(cut && *id == stream);
                        data.extend(&payload);
                        *f = flags;
                        *left -= payload.len();
                    }
                    _ => {
                        let left = frames(&input)[whole.len()].3.len() - payload.len();
                        open = Some(left);
                        whole.push((kind, flags, stream, payload));
                    }
                }
                if open == Some(0) {
                    open = None;
                }
            }
            assert_eq!(whole, frames(&input));
        }
    }
}
