// SPDX-License-Identifier: MPL-2.0
//! Takes datagrams from the socket, as many as are here.
use super::connect::ignore_udp_recv_error;
use bytes::BytesMut;
use std::io;
use std::net::UdpSocket;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// So many go to the driver together at most.
const MOST: usize = 64;
/// While data flows, it is worth to let so many gather.
const ENOUGH: usize = 24;
/// As long as this on any line, like HTTP/2 (HTTP-D65).
const GATHER: Duration = Duration::from_millis(1);
/// But never longer than this, nor than that part of a round trip.
const LONGEST: Duration = Duration::from_millis(4);
const SHARE: u32 = 32;
/// Some systems wake a thread only every 15 ms. After so many late ones in a row datagrams are
/// taken as they come for a while. It may only have been a busy moment.
const LATE: u8 = 3;
const RECOVERY: Duration = Duration::from_secs(30);
/// Until a connection has brought so much, its server sends twice as much in every round trip.
const YOUNG: u64 = 1 << 20;

pub(super) struct Batch {
    pub at: Instant,
    pub datagrams: Vec<BytesMut>,
}
pub(super) struct Datagrams {
    socket: Socket,
    blocking: bool,
    flow: Flow,
    received: u64,
}

impl Datagrams {
    pub fn new(udp: Arc<UdpSocket>, rtt: Duration) -> io::Result<Self> {
        let socket = Socket::new(udp)?;
        socket.udp.set_nonblocking(false)?;
        Ok(Self {
            socket,
            blocking: true,
            flow: Flow::new(rtt),
            received: 0,
        })
    }

    /// Empty when nothing came for a while. `eager`: somebody waits for the first bytes of an answer.
    pub fn next(&mut self, eager: bool) -> io::Result<Batch> {
        let mut datagrams = vec![];
        if !eager && let Some(pause) = self.flow.pause(Instant::now()) {
            self.sleep(pause);
            self.take(&mut datagrams)?;
        }
        let start = Instant::now();
        if datagrams.is_empty() {
            self.block(true)?;
            match self.socket.wait(&mut datagrams) {
                Err(e) if !ignore_udp_recv_error(&e) => return Err(e),
                Ok(true) => {
                    let waited = start.elapsed();
                    self.take_young(&mut datagrams)?;
                    self.take(&mut datagrams)?;
                    self.flow.took(waited, datagrams.len());
                }
                _ => self.flow.took(start.elapsed(), datagrams.len()),
            }
        } else {
            self.flow.took(start.elapsed(), datagrams.len());
        }
        let bytes = datagrams.iter().map(|d| d.len() as u64);
        self.received += bytes.sum::<u64>();
        Ok(Batch {
            at: Instant::now(),
            datagrams,
        })
    }

    /// A server takes a packet for lost when three later ones were acknowledged before it (RFC
    /// 9002, section 6.1.1). Then it ends its quick start for good, though the packet may only have
    /// been overtaken. So a burst is taken, and acknowledged, together.
    fn take_young(&mut self, out: &mut Vec<BytesMut>) -> io::Result<()> {
        let end = Instant::now() + self.flow.most;
        let mut before = usize::MAX;
        while self.received < YOUNG
            && out.len() != before
            && Instant::now() < end
            && !self.flow.rests(Instant::now())
        {
            before = out.len();
            self.sleep(GATHER);
            self.take(out)?;
        }
        Ok(())
    }

    fn sleep(&mut self, pause: Duration) {
        let start = Instant::now();
        thread::sleep(pause);
        self.flow.slept(start.elapsed(), Instant::now());
    }

    /// Takes what is here without waiting.
    fn take(&mut self, out: &mut Vec<BytesMut>) -> io::Result<()> {
        self.block(false)?;
        while out.len() < MOST {
            match self.socket.receive(out) {
                Ok(true) => {}
                Err(e) if !ignore_udp_recv_error(&e) => return Err(e),
                _ => break,
            }
        }
        Ok(())
    }

    fn block(&mut self, blocking: bool) -> io::Result<()> {
        if self.blocking != blocking {
            self.socket.udp.set_nonblocking(!blocking)?;
            self.blocking = blocking;
        }
        Ok(())
    }
}

/// When it is worth to let datagrams gather, and for how long.
struct Flow {
    /// The last datagrams were there without waiting.
    dense: bool,
    gather: Duration,
    most: Duration,
    /// So many of the last pauses took far too long.
    late: u8,
    /// No pauses before that.
    until: Option<Instant>,
}
impl Flow {
    fn new(rtt: Duration) -> Self {
        Self {
            dense: false,
            gather: GATHER,
            most: (rtt / SHARE).clamp(GATHER, LONGEST),
            late: 0,
            until: None,
        }
    }
    fn pause(&self, now: Instant) -> Option<Duration> {
        (self.dense && !self.rests(now)).then_some(self.gather)
    }
    fn rests(&self, now: Instant) -> bool {
        self.until.is_some_and(|t| now < t)
    }
    fn slept(&mut self, took: Duration, now: Instant) {
        self.late = if took > self.gather + 4 * GATHER {
            self.late + 1
        } else {
            0
        };
        if self.late == LATE {
            (self.late, self.until) = (0, Some(now + RECOVERY));
        }
    }
    fn took(&mut self, waited: Duration, count: usize) {
        self.dense = waited < GATHER;
        let better = self.gather.mul_f64(ENOUGH as f64 / count.max(1) as f64);
        self.gather = better.clamp(GATHER, self.most);
    }
}

/// The system can put several datagrams into one place, up to this size together.
const SLOT: usize = 64 << 10;

/// Apple's systems only hand over one at a time.
#[cfg(unix)]
const SLOTS: usize = if quinn_udp::BATCH_SIZE < 16 {
    quinn_udp::BATCH_SIZE
} else {
    16
};
#[cfg(unix)]
struct Socket {
    udp: Arc<UdpSocket>,
    state: quinn_udp::UdpSocketState,
    buf: Vec<[u8; SLOT]>,
}
#[cfg(unix)]
impl Socket {
    fn new(udp: Arc<UdpSocket>) -> io::Result<Self> {
        Ok(Self {
            state: quinn_udp::UdpSocketState::new((&*udp).into())?,
            buf: vec![[0; SLOT]; SLOTS],
            udp,
        })
    }
    /// Waits for a datagram, but leaves it there. False when there is none after all.
    fn wait(&mut self, _: &mut Vec<BytesMut>) -> io::Result<bool> {
        // `quinn-udp` can't wait for the first of many, nor does it expect a socket that was shut
        // down.
        let some = self.udp.peek(&mut [0])? > 0;
        if !some {
            // It may as well be an empty datagram.
            self.udp.recv(&mut [0])?;
        }
        Ok(some)
    }
    /// Returns whether there may be more.
    fn receive(&mut self, out: &mut Vec<BytesMut>) -> io::Result<bool> {
        let mut meta = [quinn_udp::RecvMeta::default(); SLOTS];
        let mut places: Vec<_> = self
            .buf
            .iter_mut()
            .map(|b| io::IoSliceMut::new(b))
            .collect();
        let udp = (&*self.udp).into();
        let n = self.state.recv(udp, &mut places, &mut meta)?;
        let mut all = BytesMut::with_capacity(meta[..n].iter().map(|m| m.len).sum());
        for (m, place) in meta[..n].iter().zip(&places) {
            all.extend_from_slice(&place[..m.len]);
            while !all.is_empty() {
                out.push(all.split_to(m.stride.clamp(1, all.len())));
            }
        }
        Ok(n == SLOTS)
    }
}

// Not quinn-udp: on Windows it needs `WSARecvMsg`, which an Xbox app may not have.
#[cfg(not(unix))]
struct Socket {
    udp: Arc<UdpSocket>,
    buf: Vec<u8>,
}
#[cfg(not(unix))]
impl Socket {
    fn new(udp: Arc<UdpSocket>) -> io::Result<Self> {
        let buf = vec![0; SLOT];
        Ok(Self { udp, buf })
    }
    fn wait(&mut self, out: &mut Vec<BytesMut>) -> io::Result<bool> {
        self.receive(out)
    }
    fn receive(&mut self, out: &mut Vec<BytesMut>) -> io::Result<bool> {
        let n = self.udp.recv(&mut self.buf)?;
        out.push(BytesMut::from(&self.buf[..n]));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn pair() -> (UdpSocket, Datagrams) {
        let [a, b] = [0, 1].map(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        let wait = Some(Duration::from_millis(50));
        b.set_read_timeout(wait).unwrap();
        (a, Datagrams::new(Arc::new(b), Duration::ZERO).unwrap())
    }

    #[test]
    fn all_that_are_here_in_order() {
        let (a, mut input) = pair();
        for gathers in [false, true] {
            input.flow.dense = true;
            let sizes = [1200, 1, 700, 1472].repeat(8);
            for (i, n) in sizes.iter().enumerate() {
                a.send(&vec![i as u8; *n]).unwrap();
            }
            let mut got = vec![];
            while got.len() < sizes.len() {
                let batch = input.next(!gathers).unwrap().datagrams;
                assert!(batch.len() > 1, "{} came alone", batch.len());
                got.extend(batch);
            }
            for (i, n) in sizes.iter().enumerate() {
                assert_eq!(got[i], vec![i as u8; *n]);
            }
        }
        assert!(input.next(false).unwrap().datagrams.is_empty());
    }

    /// On a busy machine some come too late or a pause takes too long, so this tries often enough.
    #[test]
    fn overtaken_datagrams_come_along_on_a_young_connection() {
        let (a, mut input) = pair();
        for (received, count) in [(0, 2), (YOUNG, 1)] {
            let mut found = 0;
            for _ in 0..400 {
                (input.received, input.flow) = (received, Flow::new(Duration::ZERO));
                a.send(&[1]).unwrap();
                let a = a.try_clone().unwrap();
                let late = thread::spawn(move || {
                    thread::sleep(Duration::from_micros(200));
                    a.send(&[2]).unwrap();
                });
                let first = input.next(true).unwrap().datagrams.len();
                late.join().unwrap();
                if first == 1 {
                    input.next(true).unwrap();
                }
                found += usize::from(first == count);
                if found == 10 {
                    break;
                }
            }
            assert_eq!(found, 10, "{count} at once after {received} bytes");
        }
    }

    /// Linux hands over several datagrams as one, if their sender or the network card joined them.
    #[cfg(target_os = "linux")]
    #[test]
    fn joined_datagrams_come_apart() {
        let (a, mut input) = pair();
        let sender = quinn_udp::UdpSocketState::new((&a).into()).unwrap();
        let data: Vec<u8> = (0..10_500u32).map(|i| (i / 7) as u8).collect();
        let joined = quinn_udp::Transmit {
            destination: input.socket.udp.local_addr().unwrap(),
            ecn: None,
            contents: &data,
            segment_size: Some(1200),
            src_ip: None,
        };
        sender.send((&a).into(), &joined).unwrap();
        let got = input.next(true).unwrap().datagrams;
        let sizes: Vec<_> = got.iter().map(|d| d.len()).collect();
        assert_eq!(sizes, [[1200; 8].as_slice(), &[900]].concat());
        assert_eq!(got.concat(), data);
    }

    #[cfg(unix)]
    #[test]
    fn a_shutdown_ends_the_wait() {
        let (_a, mut input) = pair();
        let udp = input.socket.udp.clone();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let start = Instant::now();
        let end = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let _ = socket2::SockRef::from(&*udp).shutdown(std::net::Shutdown::Both);
        });
        assert!(input.next(false).unwrap().datagrams.is_empty());
        assert!(start.elapsed() < Duration::from_secs(2));
        end.join().unwrap();
    }

    #[test]
    fn gathers_only_while_data_flows() {
        let now = Instant::now();
        let mut f = Flow::new(Duration::ZERO);
        assert_eq!(f.pause(now), None);
        for (waited, pause) in [(Duration::ZERO, Some(GATHER)), (GATHER, None)] {
            f.took(waited, 9);
            assert_eq!(f.pause(now), pause);
        }
    }

    #[test]
    fn little_gathers_longer_on_distant_lines() {
        for (rtt, most) in [(20, 1000), (64, 2000), (200, 4000)] {
            let mut f = Flow::new(Duration::from_millis(rtt));
            // Datagrams in a millisecond.
            for (rate, pause) in [(3, most), (12, most.min(2000)), (50, 1000)] {
                for _ in 0..5 {
                    let count = f.gather.as_micros() as usize * rate / 1000;
                    f.took(Duration::ZERO, count);
                }
                let got = f.pause(Instant::now()).unwrap().as_micros() as i64;
                assert!((got - pause).abs() < 100, "{rtt} ms, {rate}: {got} µs");
            }
        }
    }

    #[test]
    fn no_gathering_while_pauses_take_too_long() {
        let now = Instant::now();
        let mut f = Flow::new(Duration::ZERO);
        f.took(Duration::ZERO, 1);
        for ms in [15, 15, 1, 15, 15] {
            f.slept(ms * GATHER, now);
            assert!(f.pause(now).is_some());
        }
        f.slept(15 * GATHER, now);
        assert_eq!(f.pause(now), None);
        assert!(f.pause(now + RECOVERY).is_some());
    }
}
