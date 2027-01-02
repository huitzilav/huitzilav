// SPDX-License-Identifier: MPL-2.0
//! The thread that owns the connection, `h3` and all callbacks.
use super::burst::FirstBurst;
use super::connect::{Parts, Wire, flush_tx, pump_endpoint, send_datagram};
use super::datagrams::Batch;
use super::nap::{LATE, Nap, TICK, nap};
use super::quic::{QuicConn, QuicInner, QuicOpenStreams};
use super::stream::{ActiveStream, map_h3_conn_err};
use super::{Answered, Command, MAX_STREAMS, Pending, START, Shared};
use crate::flow::Flow;
use crate::h2::{Echo, StreamError};
use crate::http::StatsInner;
use ::h3::ConnectionState;
use ::h3::client::{self, SendRequest};
use ::h3::error::Code;
use ::h3::quic::ConnectionErrorIncoming;
use bytes::{Bytes, BytesMut};
use quinn_proto::{ConnectionHandle, DatagramEvent, Endpoint, VarInt};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, atomic::Ordering::Relaxed};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

/// `quinn-proto` doesn't tell which packet an acknowledgement was for, only the average it leads
/// to.
struct Pinged {
    sent: Instant,
    /// The average before.
    rtt: Duration,
    /// Somebody else than `Flow` waits for the answer.
    wanted: bool,
}
impl Pinged {
    /// RFC 9002, section 5.3: an eighth of the average is new.
    fn echo(&mut self, average: Duration, at: Instant) -> Option<Echo> {
        if average == self.rtt {
            return None;
        }
        let took = (8 * average).saturating_sub(7 * self.rtt);
        self.rtt = average;
        // Otherwise it was for a packet that left before the ping.
        (at.checked_sub(took)? >= self.sent).then_some(Echo { at, took })
    }
}

/// Servers and routers forget a silent connection, many after 30 s.
const SILENCE: Duration = Duration::from_secs(20);
/// Web servers keep an HTTP/2 connection that nobody uses for minutes, so this one
/// stays for as long.
const REST: Duration = Duration::from_secs(300);

/// When a connection has to give a sign of life. `heard` is when the server last did, `used` when
/// an answer was last under way.
fn sign_of_life(heard: Instant, used: Instant) -> Option<Instant> {
    let next = heard + SILENCE;
    (next < used + REST).then_some(next)
}

/// The connection as `h3` has it, and what opens requests on it.
type Http3 = (
    client::Connection<QuicConn, Bytes>,
    SendRequest<QuicOpenStreams, Bytes>,
);

pub(super) struct Driver<'a, W> {
    shared: &'a Shared,
    quic: Rc<RefCell<QuicInner>>,
    endpoint: Endpoint,
    ch: ConnectionHandle,
    udp: W,
    remote: SocketAddr,
    stats: Arc<StatsInner>,
    batches: Receiver<Batch>,
    /// Time never goes back for the connection.
    now: Instant,
    out: Vec<u8>,
    window: u32,
    flow: Flow,
    pinged: Option<Pinged>,
    /// When the last datagrams came.
    heard: Instant,
    /// The same, or when the last sign of life was asked for.
    alive: Instant,
    /// When an answer was last under way.
    used: Instant,
    active: Vec<ActiveStream>,
    waiting: VecDeque<Box<Pending>>,
    idle: Option<Instant>,
    burst: FirstBurst,
    /// Nothing is sent before that.
    held: Option<Instant>,
}

impl<'a, W: Wire> Driver<'a, W> {
    pub fn new(shared: &'a Shared, h: Parts<W>, batches: Receiver<Batch>) -> Self {
        let flow = Flow::new(h.inner.conn.rtt(), h.now);
        Self {
            shared,
            quic: Rc::new(RefCell::new(h.inner)),
            endpoint: h.endpoint,
            ch: h.ch,
            udp: h.udp,
            remote: h.remote,
            stats: h.stats,
            batches,
            now: h.now,
            out: Vec::with_capacity(2048),
            window: START,
            flow,
            pinged: None,
            heard: Instant::now(),
            alive: Instant::now(),
            used: Instant::now(),
            active: vec![],
            waiting: VecDeque::new(),
            idle: None,
            burst: FirstBurst::default(),
            held: None,
        }
    }

    pub fn run(mut self, cx: &mut Context<'_>) {
        let error = self.drive(cx);
        self.end(error);
    }

    pub(super) fn end(mut self, error: StreamError) {
        self.close();
        for mut s in self.active {
            s.sink.end(Err(error));
        }
        for mut p in self.waiting {
            p.sink.end(Err(error));
        }
    }

    /// Returns when the connection is over.
    fn drive(&mut self, cx: &mut Context<'_>) -> StreamError {
        let Some(mut http) = self.begin(cx) else {
            return StreamError::Lost;
        };
        loop {
            if let Some(error) = self.round(&mut http, cx) {
                return error;
            }
            if !self.sleep() {
                return StreamError::Lost;
            }
        }
    }

    pub(super) fn begin(&mut self, cx: &mut Context<'_>) -> Option<Http3> {
        let quic = QuicConn(self.quic.clone());
        let mut builder = client::builder();
        builder.max_field_section_size(64 << 10);
        // Behind Cloudflare, a reserved frame after the request makes a GET with a body of it.
        builder.send_grease(false);
        // It only opens streams and writes to them, which never has to wait here.
        let mut build = Box::pin(builder.build::<_, _, Bytes>(quic));
        match build.as_mut().poll(cx) {
            Poll::Ready(built) => built.ok(),
            Poll::Pending => None,
        }
    }

    /// Everything there is to do now. Returns why the connection is over, if it is.
    pub(super) fn round(
        &mut self,
        (h3, tx): &mut Http3,
        cx: &mut Context<'_>,
    ) -> Option<StreamError> {
        if self.shared.closed.load(Relaxed) {
            return Some(StreamError::Lost);
        }
        let mut busy = self.receive();
        self.connection();
        self.commands();
        let ended = h3.poll_close(cx);
        let leaving = tx.is_closing();
        if leaving {
            self.shared.usable.store(false, Relaxed);
            for mut p in self.waiting.drain(..) {
                p.sink.end(Err(StreamError::GoAway));
            }
        }
        let silence = Duration::from_micros(self.shared.meter.silence.swap(0, Relaxed));
        self.answers(cx, silence);
        if leaving {
            self.leave_out();
        }
        if ended.is_pending() {
            busy |= self.requests(tx, cx, silence);
        }
        self.allow();
        let eager = self.active.iter().any(ActiveStream::eager);
        self.shared.eager.store(eager, Relaxed);
        let rtt = self.quic.borrow().conn.rtt();
        self.held = self.burst.wait(self.now, rtt);
        if self.held.is_none() {
            self.transmit();
        }
        if let Poll::Ready(e) = ended {
            return Some(map_h3_conn_err(&e));
        }
        if self.quic.borrow().lost.is_some() || (leaving && self.active.is_empty()) {
            return Some(StreamError::Lost);
        }
        if busy && !self.active.is_empty() {
            *self.shared.last.lock().unwrap() = Instant::now();
        }
        None
    }

    /// Takes all datagrams that are here, so that one acknowledgement covers many. Returns
    /// whether there were any.
    fn receive(&mut self) -> bool {
        let mut any = false;
        loop {
            let batch = match self.batches.try_recv() {
                Ok(batch) => batch,
                Err(TryRecvError::Empty) => return any,
                Err(TryRecvError::Disconnected) => {
                    let lost = &mut self.quic.borrow_mut().lost;
                    let error = || ConnectionErrorIncoming::InternalError("socket closed".into());
                    lost.get_or_insert_with(error);
                    return any;
                }
            };
            any = true;
            let meter = &self.shared.meter;
            let pause = batch.at.saturating_duration_since(self.heard).as_micros() as u64;
            meter.silence.fetch_max(pause, Relaxed);
            meter.gap.fetch_max(pause, Relaxed);
            let bytes: usize = batch.datagrams.iter().map(|d| d.len()).sum();
            meter.received.fetch_add(bytes as u64, Relaxed);
            let packets = &self.stats.udp_packets_received;
            packets.fetch_add(batch.datagrams.len() as u64, Relaxed);
            (self.heard, self.alive) = (batch.at, batch.at);
            self.now = batch.at.max(self.now);
            for data in batch.datagrams {
                self.burst.came(batch.at, data.len());
                self.datagram(data);
            }
        }
    }

    fn datagram(&mut self, data: BytesMut) {
        self.out.clear();
        let event = self
            .endpoint
            .handle(self.now, self.remote, None, None, data, &mut self.out);
        match event {
            Some(DatagramEvent::ConnectionEvent(_, event)) => {
                let conn = &mut self.quic.borrow_mut().conn;
                conn.handle_event(event);
                if let Some(pinged) = &mut self.pinged
                    && let Some(echo) = pinged.echo(conn.rtt(), self.now)
                {
                    let answered = Answered {
                        sent: pinged.sent,
                        at: echo.at,
                        received: self.shared.meter.received.load(Relaxed),
                    };
                    self.flow.ping(pinged.sent, echo.took);
                    if std::mem::take(&mut self.pinged).is_some_and(|p| p.wanted) {
                        let mut ping = self.shared.ping.lock().unwrap();
                        ping.answered = Some(answered);
                        ping.echo = (!ping.wanted).then_some(echo);
                    }
                }
            }
            Some(DatagramEvent::Response(t)) => {
                send_datagram(&self.udp, &self.out[..t.size], &self.stats);
            }
            _ => {}
        }
    }

    /// How much the server may have under way from now on.
    fn allow(&mut self) {
        let mut window = self.shared.window.load(Relaxed);
        if self.shared.follows.load(Relaxed) {
            let full = self.active.iter_mut().any(ActiveStream::full);
            let received = self.shared.meter.received.load(Relaxed);
            self.flow.arrived(self.now, received, full);
            // A ping overtakes what the server itself still holds back, so a quick answer says nothing.
            let busy = self.flow.busy(self.now).filter(|busy| *busy);
            self.shared.line.set(busy);
            // What waits in QUIC for a reader has its part of the window.
            if !full {
                window = window.min(self.flow.window());
            }
        }
        if window != self.window {
            self.window = window;
            let conn = &mut self.quic.borrow_mut().conn;
            conn.set_receive_window(VarInt::from_u32(window));
        }
    }

    /// Timers, events and pings.
    fn connection(&mut self) {
        // Who wants it has looked at the clock before.
        let wanted = std::mem::take(&mut self.shared.ping.lock().unwrap().wanted);
        self.now = Instant::now().max(self.now);
        let mut quic = self.quic.borrow_mut();
        if quic.conn.poll_timeout().is_some_and(|t| t <= self.now) {
            quic.conn.handle_timeout(self.now);
        }
        pump_endpoint(&mut self.endpoint, self.ch, &mut quic.conn);
        quic.poll_events();
        if wanted || (self.pinged.is_none() && self.flow.asks()) {
            self.flow.asked(self.now);
            self.pinged = Some(Pinged {
                sent: self.now,
                rtt: quic.conn.rtt(),
                wanted,
            });
            quic.conn.ping();
        }
        if !self.active.is_empty() {
            self.used = self.now;
        }
        if sign_of_life(self.alive, self.used).is_some_and(|t| t <= self.now) {
            self.alive = self.now;
            quic.conn.ping();
        }
    }

    fn commands(&mut self) {
        let commands = self
            .shared
            .commands
            .lock()
            .unwrap()
            .as_mut()
            .map(std::mem::take);
        for command in commands.unwrap_or_default() {
            match command {
                Command::Send(p) => {
                    self.idle = None;
                    self.waiting.push_back(p);
                }
                Command::Idle(until) => {
                    for s in self.active.drain(..) {
                        s.cancel(&self.quic);
                    }
                    self.waiting.clear();
                    self.idle = Some(until);
                }
                Command::Count(stats) => self.stats = stats,
                Command::Cancel(id) => {
                    self.waiting.retain(|p| p.id != id);
                    if let Some(i) = self.active.iter().position(|s| s.id == id) {
                        self.active.swap_remove(i).cancel(&self.quic);
                    }
                }
            }
        }
    }

    fn answers(&mut self, cx: &mut Context<'_>, silence: Duration) {
        let quic = &self.quic;
        self.active.retain_mut(|s| {
            let state = s.poll(cx, silence);
            s.goes_on(state, quic)
        });
    }

    /// RFC 9114, section 5.2: the server may say nothing more about the requests that it won't
    /// handle. Servers made with `h3` name the last one that they do handle, so an answer that has
    /// begun goes on.
    fn leave_out(&mut self) {
        let quic = &self.quic;
        let Some(goaway) = quic.borrow().goaway else {
            return;
        };
        self.active.retain_mut(|s| {
            let stays = !s.left_out(goaway);
            if !stays {
                s.cancel(quic);
                s.sink.end(Err(StreamError::GoAway));
            }
            stays
        });
    }

    /// Returns whether it has begun one.
    fn requests(
        &mut self,
        tx: &SendRequest<QuicOpenStreams, Bytes>,
        cx: &mut Context<'_>,
        silence: Duration,
    ) -> bool {
        let before = self.active.len();
        while self.active.len() < MAX_STREAMS {
            let Some(p) = self.waiting.pop_front() else {
                break;
            };
            let mut stream = ActiveStream::start(*p, tx.clone());
            let state = stream.poll(cx, silence);
            if stream.goes_on(state, &self.quic) {
                self.active.push(stream);
            }
        }
        self.active.len() > before
    }

    fn transmit(&mut self) {
        self.now = Instant::now().max(self.now);
        let conn = &mut self.quic.borrow_mut().conn;
        pump_endpoint(&mut self.endpoint, self.ch, conn);
        flush_tx(conn, &self.udp, self.now, &mut self.out, &self.stats);
    }

    /// When there is something to do again, even if nothing comes.
    pub(super) fn timer(&self) -> Option<Instant> {
        let timer = self.quic.borrow_mut().conn.poll_timeout();
        let alive = sign_of_life(self.alive, self.used);
        let timers = timer.into_iter().chain(self.idle).chain(alive);
        timers.chain(self.held).min()
    }

    /// Until something comes or a timer ends. False when a kept connection is too old.
    fn sleep(&mut self) -> bool {
        let timer = self.timer();
        let now = Instant::now();
        if self.idle.is_some_and(|until| until <= now) {
            return false;
        }
        match timer {
            Some(t) if t <= now => {}
            Some(t) => match nap(t - now, TICK) {
                Nap::Park(d) => thread::park_timeout(d),
                Nap::Sleep(d) => {
                    thread::sleep(d);
                    if self.held.is_some() && now.elapsed() > LATE {
                        // The next one could take as long, too long to hold back what we send.
                        self.burst.end();
                    }
                }
            },
            None => thread::park(),
        }
        true
    }

    fn close(&mut self) {
        let code = VarInt::from_u32(Code::H3_NO_ERROR.value() as u32);
        let now = Instant::now().max(self.now);
        self.quic.borrow_mut().conn.close(now, code, Bytes::new());
        self.transmit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_of_life_until_nobody_needs_it() {
        let start = Instant::now();
        let (mut alive, mut n) = (start, 0);
        while let Some(next) = sign_of_life(alive, start) {
            assert_eq!(next - alive, SILENCE);
            (alive, n) = (next, n + 1);
        }
        assert_eq!(n, 14);
        assert!(sign_of_life(alive, alive).is_some());
    }

    #[test]
    fn only_later_packets_answer_a_ping() {
        const fn ms(n: u64) -> Duration {
            Duration::from_millis(n)
        }
        let sent = Instant::now();
        let mut p = Pinged {
            sent,
            rtt: ms(80),
            wanted: true,
        };
        assert!(p.echo(ms(80), sent + ms(50)).is_none());
        // 160 ms for something that left 100 ms before.
        assert!(p.echo(ms(90), sent + ms(60)).is_none());
        let echo = p.echo(ms(100), sent + ms(200)).unwrap();
        assert_eq!((echo.at, echo.took), (sent + ms(200), ms(170)));
    }
}
