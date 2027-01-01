// SPDX-License-Identifier: MPL-2.0
//! FFmpeg writes all pictures of an fMP4 segment first and then all its sound. Here that is far behind, without large
//! pictures.
use std::{
    io::{Result, Write},
    ops::Range,
    sync::{Condvar, Mutex},
    time::Duration,
};

fn number(bytes: &[u8], at: usize) -> usize {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

/// Puts `gap` bytes that belong to nothing before the sound. Also says where the sound is then.
pub fn far_sound(segment: &[u8], gap: usize) -> (Vec<u8>, Range<usize>) {
    let find = |name: &[u8]| segment.windows(4).position(|w| w == name).unwrap();
    let last = segment.windows(4).rposition(|w| w == b"trun").unwrap();
    let (moof, mdat, offset) = (find(b"moof") - 4, find(b"mdat") - 4, last + 12);
    let sound = moof + number(segment, offset);
    let mut all = segment.to_vec();
    for at in [offset, mdat] {
        let moved = (number(segment, at) + gap) as u32;
        all[at..at + 4].copy_from_slice(&moved.to_be_bytes());
    }
    all.splice(sound..sound, std::iter::repeat_n(0xA5, gap));
    let end = all.len();
    (all, sound + gap..end)
}

/// Opens once, or by itself after a while.
#[derive(Default)]
pub struct Gate(Mutex<bool>, Condvar);
#[allow(dead_code)]
impl Gate {
    pub fn open(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
    /// Answers with a segment whose pictures trickle in. Its sound only comes once the gate is open.
    pub fn answer(&self, segment: &[u8], sound: &Range<usize>, out: &mut dyn Write) -> Result<()> {
        write!(
            out,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            segment.len()
        )?;
        let (now, later) = segment.split_at(sound.start - 1_000);
        // The second half is the gap.
        for piece in now[..30_000].chunks(300) {
            out.write_all(piece)?;
            std::thread::sleep(Duration::from_millis(10));
        }
        out.write_all(&now[30_000..])?;
        let open = self.0.lock().unwrap();
        let wait = Duration::from_secs(8);
        drop(self.1.wait_timeout_while(open, wait, |open| !*open));
        out.write_all(later)
    }
}
