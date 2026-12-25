// SPDX-License-Identifier: MPL-2.0
//! Server models: plain HTTP/1.1, CDN (edge + origin TCP), and HTTP/2 (32 KiB turns + flow control).

use super::line::{Line, LineChange, LineSpec};
use super::origin::{Pool, User};
use super::tcp::{Ack, Segment, TcpConn};
use super::{Rng, Time};
use std::collections::{HashMap, VecDeque};

pub(super) const H1_HEAD_BYTES: u64 = 256;
const H2_HEAD_BYTES: u64 = 64;
#[cfg(feature = "http2")]
const H2_PING_BYTES: u64 = 17;
const H2_TURN_BYTES: u64 = 32 << 10;
pub(super) const H2_START_WINDOW: u64 = 1 << 20;
const CDN_EDGE_BUF: u64 = 4 << 20;

/// Configuration for the network and server behind a simulated connection.
#[derive(Clone, Debug)]
pub(super) struct NetConfig {
    pub(super) line: LineSpec,
    pub(super) line_changes: Vec<LineChange>,
    pub(super) slow_start_after_idle: bool,
    pub(super) think_ns: Time,
    /// From when on it needs another time instead.
    pub(super) later: Option<(Time, Time)>,
    /// Once, before the first answer: it looks for the file and opens it.
    pub(super) open_ns: Time,
    /// Films in cloud storage: how long it takes to fetch a part that nobody has asked for yet.
    pub(super) cold: Option<(Time, Time)>,
    /// A router forgets all open connections, over and over after so much time.
    pub(super) forgets: Option<Time>,
    pub(super) cdn: Option<CdnConfig>,
}

#[derive(Clone, Debug)]
pub(super) struct CdnConfig {
    pub(super) origin: LineSpec,
    pub(super) origin_changes: Vec<LineChange>,
    pub(super) origin_slow_start_after_idle: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum WireKind {
    Head {
        stream_id: u64,
    },
    Data {
        stream_id: u64,
        end_stream: bool,
    },
    #[cfg(feature = "http2")]
    PingAck {
        ping_id: u64,
    },
}

#[derive(Clone, Copy, Debug)]
struct WireItem {
    start_seq: u64,
    end_seq: u64,
    kind: WireKind,
}

/// Decoded application-level events delivered to the client after TCP + TLS reassembly.
#[derive(Clone, Copy, Debug)]
pub(super) enum Delivery {
    Head {
        stream_id: u64,
    },
    Data {
        stream_id: u64,
        bytes: u64,
        end_stream: bool,
    },
    #[cfg(feature = "http2")]
    PingAck {
        ping_id: u64,
    },
}

/// Events emitted by a server connection that the simulator's event loop must schedule.
#[derive(Clone, Copy, Debug)]
pub(super) enum NetOut {
    EdgeSeg {
        conn_id: u64,
        seg: Segment,
        arrive: Time,
    },
    EdgeAck {
        conn_id: u64,
        ack: Ack,
        arrive: Time,
    },
    EdgeTimer {
        conn_id: u64,
        at: Time,
        epoch: u64,
    },
    OriginSeg {
        id: u64,
        seg: Segment,
        arrive: Time,
    },
    OriginAck {
        id: u64,
        ack: Ack,
        arrive: Time,
    },
    OriginTimer {
        id: u64,
        at: Time,
        epoch: u64,
    },
    OriginClose {
        id: u64,
        at: Time,
    },
    ServerWake {
        conn_id: u64,
        at: Time,
    },
}

pub(super) struct WireStream {
    seq: u64,
    delivered: u64,
    items: VecDeque<WireItem>,
}

impl WireStream {
    pub(super) fn new() -> Self {
        Self {
            seq: 0,
            delivered: 0,
            items: VecDeque::new(),
        }
    }

    pub(super) fn push(&mut self, tcp: &mut TcpConn, len: u64, flush: bool, kind: WireKind) {
        let start = self.seq;
        self.seq += len;
        tcp.write(len, flush);
        self.items.push_back(WireItem {
            start_seq: start,
            end_seq: self.seq,
            kind,
        });
    }

    /// Advance delivered bytes by `n` (after TCP in-order + TLS record framing) and emit deliveries.
    pub(super) fn advance(&mut self, n: u64, out: &mut Vec<Delivery>) {
        if n == 0 {
            return;
        }
        let target = self.delivered + n;
        while let Some(&item) = self.items.front() {
            if self.delivered >= target {
                break;
            }
            match item.kind {
                WireKind::Head { stream_id } => {
                    if target >= item.end_seq {
                        self.items.pop_front();
                        self.delivered = item.end_seq;
                        out.push(Delivery::Head { stream_id });
                    } else {
                        break;
                    }
                }
                #[cfg(feature = "http2")]
                WireKind::PingAck { ping_id } => {
                    if target >= item.end_seq {
                        self.items.pop_front();
                        self.delivered = item.end_seq;
                        out.push(Delivery::PingAck { ping_id });
                    } else {
                        break;
                    }
                }
                WireKind::Data {
                    stream_id,
                    end_stream,
                } => {
                    let take_end = target.min(item.end_seq);
                    let chunk = take_end.saturating_sub(self.delivered.max(item.start_seq));
                    let finished = take_end >= item.end_seq;
                    if finished {
                        self.items.pop_front();
                    }
                    self.delivered = take_end;
                    if chunk > 0 || (finished && end_stream) {
                        out.push(Delivery::Data {
                            stream_id,
                            bytes: chunk,
                            end_stream: finished && end_stream,
                        });
                    }
                }
            }
        }
    }
}

pub(super) struct H1Req {
    pub(super) stream_id: u64,
    pub(super) remaining: u64,
    pub(super) head_sent: bool,
    pub(super) ready_at: Time,
}

struct H2Stream {
    stream_id: u64,
    remaining: u64,
    /// How much of it is there to be sent. It comes bit by bit from a server behind a CDN.
    here: u64,
    head: bool,
    head_sent: bool,
    /// The server has the whole answer then.
    ready_at: Option<Time>,
}

impl H2Stream {
    fn new(stream_id: u64, remaining: u64, ready_at: Option<Time>) -> Self {
        Self {
            stream_id,
            remaining,
            here: 0,
            head: false,
            head_sent: false,
            ready_at,
        }
    }
}

fn earlier(a: Option<Time>, b: Option<Time>) -> Option<Time> {
    a.into_iter().chain(b).min()
}

#[derive(Default)]
struct CdnState {
    /// Requests that wait for the current answer to arrive at the edge.
    pending: VecDeque<(u64, u64)>,
    /// What does not fit into the client's TCP connection yet.
    edge_buf: VecDeque<Delivery>,
    edge_buf_bytes: u64,
}

enum Mode {
    PlainH1 {
        queue: VecDeque<(u64, u64)>,
        active: Option<H1Req>,
    },
    Cdn(CdnState),
    Http2 {
        streams: VecDeque<H2Stream>,
        send_window: u64,
    },
}

/// One simulated connection's server-side + transport state.
pub(super) struct ServerConn {
    pub(super) id: u64,
    edge_tcp: TcpConn,
    edge_wire: WireStream,
    pub(super) think_ns: Time,
    /// The parts of the file for these requests are there only then.
    pub(super) fetched: HashMap<u64, Time>,
    mode: Mode,
    seg_buf: Vec<Segment>,
    /// The client has closed it.
    pub(super) closing: bool,
}

impl ServerConn {
    pub(super) fn new(id: u64, cfg: &NetConfig, http2: bool, now: Time) -> Self {
        let mode = if http2 {
            Mode::Http2 {
                streams: VecDeque::new(),
                send_window: H2_START_WINDOW,
            }
        } else if cfg.cdn.is_some() {
            Mode::Cdn(CdnState::default())
        } else {
            Mode::PlainH1 {
                queue: VecDeque::new(),
                active: None,
            }
        };
        Self {
            id,
            edge_tcp: TcpConn::new(cfg.slow_start_after_idle, true, now),
            edge_wire: WireStream::new(),
            think_ns: cfg.think_ns,
            fetched: HashMap::new(),
            mode,
            seg_buf: Vec::new(),
            closing: false,
        }
    }

    /// How long the server needs from `now` on before it can answer a request.
    fn wait(&self, now: Time, stream_id: u64) -> Time {
        let fetched = self.fetched.get(&stream_id).copied().unwrap_or_default();
        self.think_ns.max(fetched.saturating_sub(now))
    }

    /// A client request arrives at the server (or CDN edge) at `now`.
    pub(super) fn on_request(
        &mut self,
        now: Time,
        (stream_id, body_len): (u64, u64),
        edge_line: &mut Line,
        pool: Option<&mut Pool>,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        let id = self.id;
        let user = |stream| User { conn: id, stream };
        let wait = self.wait(now, stream_id);
        match &mut self.mode {
            Mode::PlainH1 { queue, active } => {
                if active.is_none() {
                    *active = Some(H1Req {
                        stream_id,
                        remaining: body_len,
                        head_sent: false,
                        ready_at: now + wait,
                    });
                } else {
                    queue.push_back((stream_id, body_len));
                }
            }
            Mode::Cdn(cdn) => {
                let Some(pool) = pool else {
                    return;
                };
                if pool.using(user(0)).is_none() {
                    pool.request(now, user(0), (stream_id, body_len), wait);
                } else {
                    cdn.pending.push_back((stream_id, body_len));
                }
                self.pump(now, edge_line, Some(pool), rng, out);
                return;
            }
            Mode::Http2 { streams, .. } => {
                let mut ready_at = Some(now + wait);
                if let Some(pool) = pool {
                    pool.request(now, user(stream_id), (stream_id, body_len), wait);
                    ready_at = None;
                    streams.push_back(H2Stream::new(stream_id, body_len, ready_at));
                    self.pump(now, edge_line, Some(pool), rng, out);
                    return;
                }
                streams.push_back(H2Stream::new(stream_id, body_len, ready_at));
            }
        }
        self.pump(now, edge_line, pool, rng, out);
    }

    #[cfg(feature = "http2")]
    pub(super) fn on_h2_cancel(
        &mut self,
        now: Time,
        stream_id: u64,
        pool: Option<&mut Pool>,
        out: &mut Vec<NetOut>,
    ) {
        if let Mode::Http2 { streams, .. } = &mut self.mode {
            streams.retain(|s| s.stream_id != stream_id);
        }
        if let Some(pool) = pool {
            let user = User {
                conn: self.id,
                stream: stream_id,
            };
            pool.abandon(now, user, out);
        }
    }

    #[cfg(feature = "http2")]
    pub(super) fn on_h2_window_update(
        &mut self,
        now: Time,
        delta: u64,
        edge_line: &mut Line,
        pool: Option<&mut Pool>,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        if let Mode::Http2 { send_window, .. } = &mut self.mode {
            *send_window = send_window.saturating_add(delta);
        }
        self.pump(now, edge_line, pool, rng, out);
    }

    #[cfg(feature = "http2")]
    pub(super) fn on_h2_ping(
        &mut self,
        now: Time,
        ping_id: u64,
        edge_line: &mut Line,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        self.edge_wire.push(
            &mut self.edge_tcp,
            H2_PING_BYTES,
            true,
            WireKind::PingAck { ping_id },
        );
        self.flush_edge(now, edge_line, rng, out);
    }

    pub(super) fn on_wake(
        &mut self,
        now: Time,
        edge_line: &mut Line,
        pool: Option<&mut Pool>,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        self.pump(now, edge_line, pool, rng, out);
    }

    /// Client receives a segment on the edge TCP connection.
    pub(super) fn on_edge_segment(
        &mut self,
        now: Time,
        seg: Segment,
        edge_line: &mut Line,
        deliveries: &mut Vec<Delivery>,
        out: &mut Vec<NetOut>,
    ) {
        let (ack, delivered) = self.edge_tcp.on_segment(seg);
        let arrive = edge_line.up_arrival(now);
        out.push(NetOut::EdgeAck {
            conn_id: self.id,
            ack,
            arrive,
        });
        self.edge_wire.advance(delivered, deliveries);
    }

    /// Server (or CDN edge) receives an ACK from the client.
    pub(super) fn on_edge_ack(
        &mut self,
        now: Time,
        ack: Ack,
        edge_line: &mut Line,
        pool: Option<&mut Pool>,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        self.seg_buf.clear();
        self.edge_tcp.on_ack(now, ack, &mut self.seg_buf);
        self.emit_edge_segs(now, edge_line, rng, out);
        self.pump(now, edge_line, pool, rng, out);
    }

    pub(super) fn on_edge_timer(
        &mut self,
        now: Time,
        epoch: u64,
        edge_line: &mut Line,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        self.seg_buf.clear();
        self.edge_tcp.on_timer(now, epoch, &mut self.seg_buf);
        self.emit_edge_segs(now, edge_line, rng, out);
    }

    /// The server behind the CDN sent something for this client. `done`: the answer is complete.
    pub(super) fn on_origin_data(
        &mut self,
        now: Time,
        (deliveries, done): (&[Delivery], bool),
        edge_line: &mut Line,
        pool: &mut Pool,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        if let Mode::Http2 { streams, .. } = &mut self.mode {
            for &d in deliveries {
                let of = |id| move |s: &&mut H2Stream| s.stream_id == id;
                match d {
                    Delivery::Head { stream_id } => {
                        if let Some(s) = streams.iter_mut().find(of(stream_id)) {
                            s.head = true;
                        }
                    }
                    Delivery::Data {
                        stream_id, bytes, ..
                    } => {
                        if let Some(s) = streams.iter_mut().find(of(stream_id)) {
                            s.here += bytes;
                        }
                    }
                    #[cfg(feature = "http2")]
                    Delivery::PingAck { .. } => {}
                }
            }
            self.pump(now, edge_line, Some(pool), rng, out);
            return;
        }
        let Mode::Cdn(cdn) = &self.mode else {
            return;
        };
        let wait = (cdn.pending.front()).map_or(0, |&(id, _)| self.wait(now, id));
        let Mode::Cdn(cdn) = &mut self.mode else {
            return;
        };
        for &d in deliveries {
            if let Delivery::Data { bytes, .. } = d {
                cdn.edge_buf_bytes += bytes;
            }
            cdn.edge_buf.push_back(d);
        }
        if done && let Some(req) = cdn.pending.pop_front() {
            let user = User {
                conn: self.id,
                stream: 0,
            };
            pool.request(now, user, req, wait);
        }
        self.pump(now, edge_line, Some(pool), rng, out);
    }

    fn pump(
        &mut self,
        now: Time,
        edge_line: &mut Line,
        pool: Option<&mut Pool>,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        let mut wake_at: Option<Time> = None;
        let mut edge_pushed = false;

        match &mut self.mode {
            Mode::PlainH1 { queue, active } => {
                while let Some(req) = active.as_mut() {
                    if now < req.ready_at {
                        wake_at = Some(req.ready_at);
                        break;
                    }
                    let free = self.edge_tcp.free_send_buf();
                    if free == 0 {
                        break;
                    }
                    if !req.head_sent {
                        if free < H1_HEAD_BYTES {
                            break;
                        }
                        self.edge_wire.push(
                            &mut self.edge_tcp,
                            H1_HEAD_BYTES,
                            true,
                            WireKind::Head {
                                stream_id: req.stream_id,
                            },
                        );
                        req.head_sent = true;
                        edge_pushed = true;
                    }
                    let free = self.edge_tcp.free_send_buf();
                    if req.remaining > 0 && free > 0 {
                        let take = req.remaining.min(free);
                        req.remaining -= take;
                        let done = req.remaining == 0;
                        self.edge_wire.push(
                            &mut self.edge_tcp,
                            take,
                            done,
                            WireKind::Data {
                                stream_id: req.stream_id,
                                end_stream: done,
                            },
                        );
                        edge_pushed = true;
                    }
                    if req.remaining == 0 {
                        *active = queue.pop_front().map(|(id, len)| H1Req {
                            stream_id: id,
                            remaining: len,
                            head_sent: false,
                            ready_at: (now + self.think_ns)
                                .max(self.fetched.get(&id).copied().unwrap_or_default()),
                        });
                    } else {
                        break;
                    }
                }
            }
            Mode::Cdn(cdn) => {
                // Data goes on as it arrives.
                while let Some(front) = cdn.edge_buf.front().copied() {
                    let free = self.edge_tcp.free_send_buf();
                    match front {
                        Delivery::Head { stream_id } => {
                            if free < H1_HEAD_BYTES {
                                break;
                            }
                            cdn.edge_buf.pop_front();
                            self.edge_wire.push(
                                &mut self.edge_tcp,
                                H1_HEAD_BYTES,
                                true,
                                WireKind::Head { stream_id },
                            );
                            edge_pushed = true;
                        }
                        Delivery::Data {
                            stream_id,
                            bytes,
                            end_stream,
                        } => {
                            if free == 0 && bytes > 0 {
                                break;
                            }
                            let take = bytes.min(free);
                            let done = take == bytes && end_stream;
                            if take == bytes {
                                cdn.edge_buf.pop_front();
                            } else if let Some(Delivery::Data { bytes: b, .. }) =
                                cdn.edge_buf.front_mut()
                            {
                                *b -= take;
                            }
                            cdn.edge_buf_bytes = cdn.edge_buf_bytes.saturating_sub(take);
                            // Pass data on as it arrives from origin instead of stalling for another origin RTT.
                            self.edge_wire.push(
                                &mut self.edge_tcp,
                                take,
                                done || cdn.edge_buf.is_empty(),
                                WireKind::Data {
                                    stream_id,
                                    end_stream: done,
                                },
                            );
                            edge_pushed = true;
                        }
                        #[cfg(feature = "http2")]
                        Delivery::PingAck { .. } => {
                            cdn.edge_buf.pop_front();
                        }
                    }
                }
                let user = User {
                    conn: self.id,
                    stream: 0,
                };
                if let Some(pool) = pool
                    && let Some(id) = pool.using(user)
                {
                    pool.limit(id, CDN_EDGE_BUF.saturating_sub(cdn.edge_buf_bytes));
                    wake_at = pool.pump(now, id, rng, out);
                }
            }
            Mode::Http2 {
                streams,
                send_window,
            } => {
                // Round-robin 32 KiB turns across ready streams, limited by send_window and send_buf.
                let mut spins = 0usize;
                while spins < streams.len() {
                    let Some(mut s) = streams.pop_front() else {
                        break;
                    };
                    if !s.head && s.ready_at.is_some_and(|t| now >= t) {
                        (s.head, s.here) = (true, s.remaining);
                    }
                    if !s.head {
                        wake_at = earlier(wake_at, s.ready_at);
                        streams.push_back(s);
                        spins += 1;
                        continue;
                    }
                    let mut progressed = false;
                    if !s.head_sent {
                        if self.edge_tcp.free_send_buf() >= H2_HEAD_BYTES {
                            self.edge_wire.push(
                                &mut self.edge_tcp,
                                H2_HEAD_BYTES,
                                true,
                                WireKind::Head {
                                    stream_id: s.stream_id,
                                },
                            );
                            s.head_sent = true;
                            edge_pushed = true;
                            progressed = true;
                        } else {
                            streams.push_front(s);
                            break;
                        }
                    }
                    if s.here > 0 {
                        let avail = self.edge_tcp.free_send_buf().min(*send_window);
                        if avail > 0 {
                            let take = s.here.min(H2_TURN_BYTES).min(avail);
                            s.here -= take;
                            s.remaining -= take;
                            *send_window -= take;
                            let done = s.remaining == 0;
                            self.edge_wire.push(
                                &mut self.edge_tcp,
                                take,
                                done,
                                WireKind::Data {
                                    stream_id: s.stream_id,
                                    end_stream: done,
                                },
                            );
                            edge_pushed = true;
                            progressed = true;
                        }
                    }
                    if s.remaining > 0 {
                        streams.push_back(s);
                    }
                    if progressed {
                        spins = 0;
                    } else {
                        spins += 1;
                    }
                }
                if let Some(pool) = pool {
                    for s in streams.iter() {
                        let user = User {
                            conn: self.id,
                            stream: s.stream_id,
                        };
                        if let Some(id) = pool.using(user) {
                            pool.limit(id, CDN_EDGE_BUF.saturating_sub(s.here));
                            wake_at = earlier(wake_at, pool.pump(now, id, rng, out));
                        }
                    }
                }
            }
        }

        if let Some(at) = wake_at {
            out.push(NetOut::ServerWake {
                conn_id: self.id,
                at,
            });
        }
        if edge_pushed {
            self.flush_edge(now, edge_line, rng, out);
        }
    }

    fn flush_edge(
        &mut self,
        now: Time,
        edge_line: &mut Line,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        self.seg_buf.clear();
        self.edge_tcp.send_ready(now, &mut self.seg_buf);
        self.emit_edge_segs(now, edge_line, rng, out);
    }

    fn emit_edge_segs(
        &mut self,
        now: Time,
        edge_line: &mut Line,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        for seg in self.seg_buf.drain(..) {
            if let Some(arrive) = edge_line.send_down(now, seg.wire_bytes, rng) {
                out.push(NetOut::EdgeSeg {
                    conn_id: self.id,
                    seg,
                    arrive,
                });
            }
        }
        if let Some((at, epoch)) = self.edge_tcp.take_timer() {
            out.push(NetOut::EdgeTimer {
                conn_id: self.id,
                at,
                epoch,
            });
        }
    }
}
