// SPDX-License-Identifier: MPL-2.0
//! The start of the first answer on a connection.
use std::time::{Duration, Instant};

/// A server may send so much at once at first (RFC 9002, section 7.2: ten packets of 1200 bytes).
const BURST: usize = 12_000;
/// Anything smaller belongs to the handshake or is only a sign of life.
const DATA: usize = 1000;
const SHARE: u32 = 8;
/// Longer than 25 ms would be against RFC 9000, section 18.2, as nothing else is agreed on.
const LEAST: Duration = Duration::from_millis(2);
const MOST: Duration = Duration::from_millis(16);

/// Packets of a server's first burst often overtake others by some milliseconds. If they are
/// acknowledged before the others are here, the server takes those for lost (RFC 9002, section
/// 6.1.1) and ends its quick start for good. So nothing is sent before the burst is complete, or
/// part of a round trip has passed.
#[derive(Default)]
pub(super) struct FirstBurst {
    began: Option<Instant>,
    bytes: usize,
    over: bool,
}
impl FirstBurst {
    pub fn came(&mut self, at: Instant, datagram: usize) {
        if !self.over && datagram >= DATA {
            self.began.get_or_insert(at);
            self.bytes += datagram;
        }
    }

    /// Until when nothing is to be sent.
    pub fn wait(&mut self, now: Instant, rtt: Duration) -> Option<Instant> {
        let until = self.began? + (rtt / SHARE).clamp(LEAST, MOST);
        self.over |= self.bytes >= BURST || until <= now;
        (!self.over).then_some(until)
    }

    pub fn end(&mut self) {
        self.over = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_ten_packets_or_part_of_a_round_trip() {
        const fn ms(n: u64) -> Duration {
            Duration::from_millis(n)
        }
        let (start, rtt) = (Instant::now(), ms(80));
        let mut burst = FirstBurst::default();
        burst.came(start, 300);
        assert_eq!(burst.wait(start, rtt), None);
        for n in 1..10 {
            burst.came(start + ms(n), 1200);
            assert_eq!(burst.wait(start + ms(n), rtt), Some(start + ms(11)));
        }
        burst.came(start + ms(10), 1200);
        assert_eq!(burst.wait(start + ms(10), rtt), None);
        // Only once.
        burst.came(start + ms(100), 1200);
        assert_eq!(burst.wait(start + ms(100), rtt), None);

        for (rtt, most) in [(ms(1), ms(2)), (ms(80), ms(10)), (ms(600), ms(16))] {
            let mut burst = FirstBurst::default();
            burst.came(start, 1200);
            assert_eq!(burst.wait(start, rtt), Some(start + most));
            assert_eq!(burst.wait(start + most, rtt), None);
            assert_eq!(burst.wait(start, rtt), None);
        }
    }
}
