// SPDX-License-Identifier: MPL-2.0
//! Discrete-event loop coordinating the network, reader, and HTTP/1.1 or HTTP/2 drivers.

use super::h1::H1Slot;
#[cfg(feature = "http2")]
use super::h2::{ActivePing, H2Flight, H2Slot};
use super::line::Line;
use super::origin::Pool;
use super::reader::Reader;
pub(super) use super::reader::{RunStats, Workload};
use super::server::{Delivery, NetConfig, NetOut, ServerConn};
use super::tcp::{Ack, Segment};
use super::{MS, Rng, Time, to_instant};
#[cfg(feature = "http2")]
use crate::own::multiplex::Planner;
use crate::own::plan::{Asked, BASE, State};
use crate::own::speed::LINKS;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::time::Instant;

static ZERO_BUF: [u8; 64 << 10] = [0u8; 64 << 10];
const TICK_CAP: Time = 25 * MS;
/// How much a server fetches from cloud storage at once.
const PART: u64 = 16 << 20;

#[derive(Clone, Copy, Debug)]
pub(super) enum EventKind {
    DialDone {
        slot: usize,
        conn_id: u64,
        connect_ns: Time,
    },
    ReqArrive {
        conn_id: u64,
        stream_id: u64,
        start: u64,
        body_len: u64,
    },
    #[cfg(feature = "http2")]
    H2Cancel {
        conn_id: u64,
        stream_id: u64,
    },
    #[cfg(feature = "http2")]
    H2WindowUpdate {
        conn_id: u64,
        delta: u64,
    },
    #[cfg(feature = "http2")]
    H2Ping {
        conn_id: u64,
        ping_id: u64,
    },
    EdgeSeg {
        conn_id: u64,
        seg: Segment,
    },
    EdgeAck {
        conn_id: u64,
        ack: Ack,
    },
    EdgeTimer {
        conn_id: u64,
        epoch: u64,
    },
    OriginSeg {
        id: u64,
        seg: Segment,
    },
    OriginAck {
        id: u64,
        ack: Ack,
    },
    OriginTimer {
        id: u64,
        epoch: u64,
    },
    OriginClose {
        id: u64,
    },
    /// The server learns that the client has closed a connection.
    Closed {
        conn_id: u64,
    },
    ServerWake {
        conn_id: u64,
    },
    /// See `NetConfig::forgets`.
    Forget,
    ReaderWake,
    PlanWake,
    PollTick,
}

#[derive(Clone, Copy, Debug)]
struct Event {
    at: Time,
    seq: u64,
    kind: EventKind,
}

impl PartialEq for Event {
    fn eq(&self, other: &Self) -> bool {
        self.at == other.at && self.seq == other.seq
    }
}
impl Eq for Event {}
impl PartialOrd for Event {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Event {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.at
            .cmp(&other.at)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

pub(super) enum Proto {
    H1 {
        slots: Box<[H1Slot; LINKS]>,
        opening_asked: Option<Asked>,
        opening_connect_ns: Time,
        last_links: usize,
    },
    #[cfg(feature = "http2")]
    H2 {
        slots: Box<[H2Slot; LINKS]>,
        flights: Vec<H2Flight>,
        planner: Box<Planner>,
        ping: Option<ActivePing>,
        next_ping_id: u64,
        opening_connect_ns: Time,
        last_links: usize,
    },
}

pub(super) struct Sim {
    cfg: NetConfig,
    http2: bool,
    pub(super) trace: bool,
    pub(super) file_size: u64,
    pub(super) ahead: u64,
    pub(super) base: Instant,
    rng: Rng,
    pub(super) edge_line: Line,
    pool: Option<Pool>,
    pub(super) conns: HashMap<u64, ServerConn>,
    next_conn_id: u64,
    next_stream_id: u64,
    queue: BinaryHeap<Reverse<Event>>,
    event_seq: u64,
    pub(super) state: Option<State>,
    pub(super) proto: Proto,
    reader: Reader,
    pub(super) stats: RunStats,
    net_out: Vec<NetOut>,
    deliv_buf: Vec<Delivery>,
    poll_scheduled: bool,
    reader_wake_at: Option<Time>,
    plan_wake_at: Option<Time>,
    /// When the server has opened the file.
    open_at: Option<Time>,
    /// When it has each part of a file in cloud storage.
    parts: HashMap<u64, Time>,
    fetch_rng: Rng,
    /// Connections up to this number are forgotten.
    forgotten: u64,
}

/// Run one simulation with the given network config, protocol, workload, and RNG seed.
pub(super) fn run_sim(
    cfg: &NetConfig,
    http2: bool,
    workload: &Workload,
    seed: u64,
    trace: bool,
) -> RunStats {
    #[cfg(not(feature = "http2"))]
    assert!(!http2, "http2 feature is disabled");

    let (file_size, ahead) = match *workload {
        Workload::Skips {
            file_size, ahead, ..
        }
        | Workload::Film {
            file_size, ahead, ..
        } => (file_size, ahead),
    };
    let base = Instant::now();
    let edge_line = Line::new(cfg.line, cfg.line_changes.clone());

    let proto = if http2 {
        #[cfg(feature = "http2")]
        {
            Proto::H2 {
                slots: Box::new(std::array::from_fn(|_| H2Slot::default())),
                flights: Vec::new(),
                planner: Box::new(Planner::new(base)),
                ping: None,
                next_ping_id: 1,
                opening_connect_ns: 0,
                last_links: 2,
            }
        }
        #[cfg(not(feature = "http2"))]
        unreachable!()
    } else {
        Proto::H1 {
            slots: Box::new(std::array::from_fn(|_| H1Slot::default())),
            opening_asked: None,
            opening_connect_ns: 0,
            last_links: 2,
        }
    };

    let mut sim = Sim {
        cfg: cfg.clone(),
        http2,
        trace,
        file_size,
        ahead,
        base,
        rng: Rng::new(seed),
        edge_line,
        pool: cfg.cdn.as_ref().map(Pool::new),
        conns: HashMap::new(),
        next_conn_id: 1,
        next_stream_id: 1,
        queue: BinaryHeap::new(),
        event_seq: 0,
        state: None,
        proto,
        reader: Reader::new(workload, seed),
        stats: RunStats::default(),
        net_out: Vec::new(),
        deliv_buf: Vec::new(),
        poll_scheduled: false,
        reader_wake_at: None,
        plan_wake_at: None,
        open_at: None,
        parts: HashMap::new(),
        fetch_rng: Rng::new(!seed),
        forgotten: 0,
    };
    if let Some(at) = cfg.forgets {
        sim.push(at, EventKind::Forget);
    }

    sim.start();
    sim.run();
    sim.stats
}

impl Sim {
    pub(super) fn push(&mut self, at: Time, kind: EventKind) {
        self.event_seq += 1;
        self.queue.push(Reverse(Event {
            at,
            seq: self.event_seq,
            kind,
        }));
    }

    fn flush_net_out(&mut self) {
        for o in self.net_out.drain(..) {
            self.event_seq += 1;
            let (at, kind) = match o {
                NetOut::EdgeSeg {
                    conn_id,
                    seg,
                    arrive,
                } => (arrive, EventKind::EdgeSeg { conn_id, seg }),
                NetOut::EdgeAck {
                    conn_id,
                    ack,
                    arrive,
                } => (arrive, EventKind::EdgeAck { conn_id, ack }),
                NetOut::EdgeTimer { conn_id, at, epoch } => {
                    (at, EventKind::EdgeTimer { conn_id, epoch })
                }
                NetOut::OriginSeg { id, seg, arrive } => (arrive, EventKind::OriginSeg { id, seg }),
                NetOut::OriginAck { id, ack, arrive } => (arrive, EventKind::OriginAck { id, ack }),
                NetOut::OriginTimer { id, at, epoch } => (at, EventKind::OriginTimer { id, epoch }),
                NetOut::OriginClose { id, at } => (at, EventKind::OriginClose { id }),
                NetOut::ServerWake { conn_id, at } => (at, EventKind::ServerWake { conn_id }),
            };
            self.queue.push(Reverse(Event {
                at,
                seq: self.event_seq,
                kind,
            }));
        }
    }

    fn start(&mut self) {
        if self.http2 {
            // Primary + reserve dialed in parallel at t = 0.
            self.dial(0, 0);
            self.dial(0, 1);
        } else {
            // HTTP/1.1 opens 3 base connections in parallel at t = 0.
            for slot in 0..BASE {
                self.dial(0, slot);
            }
        }
    }

    pub(super) fn dial(&mut self, now: Time, slot: usize) {
        let conn_id = self.next_conn_id;
        self.next_conn_id += 1;
        let one_way = self.edge_line.one_way_ns(now);
        let connect_ns = 2 * one_way;
        // 1 RTT TCP connect + 1 RTT TLS handshake.
        let ready_at = now + 2 * connect_ns;
        match &mut self.proto {
            Proto::H1 { slots, .. } => {
                if slots[slot].dialing {
                    return;
                }
                slots[slot].dialing = true;
            }
            #[cfg(feature = "http2")]
            Proto::H2 { slots, .. } => {
                if slots[slot].dialing {
                    return;
                }
                slots[slot].dialing = true;
            }
        }
        self.stats.total_conns += 1;
        self.push(
            ready_at,
            EventKind::DialDone {
                slot,
                conn_id,
                connect_ns,
            },
        );
    }

    fn count_active_conns(&mut self) {
        let n = self.conns.values().filter(|c| !c.closing).count();
        if n > self.stats.max_conns {
            self.stats.max_conns = n;
        }
    }

    /// The client closes a connection. The server sends until it learns that.
    pub(super) fn close(&mut self, now: Time, conn_id: u64) {
        if let Some(c) = self.conns.get_mut(&conn_id) {
            c.closing = true;
            let at = self.edge_line.up_arrival(now);
            self.push(at, EventKind::Closed { conn_id });
        }
    }

    pub(super) fn send_req(
        &mut self,
        now: Time,
        conn_id: u64,
        (start, body_len): (u64, u64),
    ) -> u64 {
        let stream_id = self.next_stream_id;
        self.next_stream_id += 1;
        let arrive = self.edge_line.up_arrival(now);
        self.push(
            arrive,
            EventKind::ReqArrive {
                conn_id,
                stream_id,
                start,
                body_len,
            },
        );
        stream_id
    }

    /// When a server with cloud storage has the part of the file around `start`. It fetches the one
    /// behind it as well.
    fn fetch(&mut self, now: Time, start: u64) -> Time {
        let Some((least, most)) = self.cfg.cold else {
            return 0;
        };
        let part = start / PART;
        let took = least + (self.fetch_rng.next_f64() * (most - least) as f64) as Time;
        let at = *self.parts.entry(part).or_insert(now + took);
        self.parts.entry(part + 1).or_insert(at);
        at
    }

    fn run(&mut self) {
        while let Some(Reverse(ev)) = self.queue.pop() {
            if self.reader.is_done() {
                break;
            }
            let now = ev.at;
            match ev.kind {
                EventKind::DialDone {
                    slot,
                    conn_id,
                    connect_ns,
                } => self.on_dial_done(now, slot, conn_id, connect_ns),
                EventKind::ReqArrive {
                    conn_id,
                    stream_id,
                    start,
                    body_len,
                } => {
                    if conn_id <= self.forgotten {
                        continue;
                    }
                    let fetched = self.fetch(now, start);
                    let ready = *self.open_at.get_or_insert(now + self.cfg.open_ns);
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        let later = self.cfg.later.filter(|l| now >= l.0).map(|l| l.1);
                        let think = later.unwrap_or(self.cfg.think_ns);
                        c.think_ns = think.max(ready.saturating_sub(now));
                        c.fetched.insert(stream_id, fetched);
                        c.on_request(
                            now,
                            (stream_id, body_len),
                            &mut self.edge_line,
                            self.pool.as_mut(),
                            &mut self.rng,
                            &mut self.net_out,
                        );
                        self.flush_net_out();
                    }
                }
                #[cfg(feature = "http2")]
                EventKind::H2Cancel { conn_id, stream_id } => {
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        c.on_h2_cancel(now, stream_id, self.pool.as_mut(), &mut self.net_out);
                        self.flush_net_out();
                    }
                }
                #[cfg(feature = "http2")]
                EventKind::H2WindowUpdate { conn_id, delta } => {
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        c.on_h2_window_update(
                            now,
                            delta,
                            &mut self.edge_line,
                            self.pool.as_mut(),
                            &mut self.rng,
                            &mut self.net_out,
                        );
                        self.flush_net_out();
                    }
                }
                #[cfg(feature = "http2")]
                EventKind::H2Ping { conn_id, ping_id } => {
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        c.on_h2_ping(
                            now,
                            ping_id,
                            &mut self.edge_line,
                            &mut self.rng,
                            &mut self.net_out,
                        );
                        self.flush_net_out();
                    }
                }
                EventKind::EdgeSeg { conn_id, .. } if conn_id <= self.forgotten => {}
                EventKind::EdgeSeg { conn_id, seg } => {
                    self.deliv_buf.clear();
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        c.on_edge_segment(
                            now,
                            seg,
                            &mut self.edge_line,
                            &mut self.deliv_buf,
                            &mut self.net_out,
                        );
                        self.flush_net_out();
                        if !self.deliv_buf.is_empty() {
                            let delivs = std::mem::take(&mut self.deliv_buf);
                            self.on_deliveries(now, conn_id, &delivs);
                            self.deliv_buf = delivs;
                        }
                    }
                }
                EventKind::EdgeAck { conn_id, ack } => {
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        c.on_edge_ack(
                            now,
                            ack,
                            &mut self.edge_line,
                            self.pool.as_mut(),
                            &mut self.rng,
                            &mut self.net_out,
                        );
                        self.flush_net_out();
                    }
                }
                EventKind::EdgeTimer { conn_id, epoch } => {
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        c.on_edge_timer(
                            now,
                            epoch,
                            &mut self.edge_line,
                            &mut self.rng,
                            &mut self.net_out,
                        );
                        self.flush_net_out();
                    }
                }
                EventKind::OriginSeg { id, seg } => {
                    self.deliv_buf.clear();
                    if let Some(p) = &mut self.pool {
                        let user = p.user(id);
                        let done =
                            p.on_segment(now, id, seg, &mut self.deliv_buf, &mut self.net_out);
                        if let Some(c) = user.and_then(|u| self.conns.get_mut(&u.conn)) {
                            c.on_origin_data(
                                now,
                                (&self.deliv_buf, done),
                                &mut self.edge_line,
                                p,
                                &mut self.rng,
                                &mut self.net_out,
                            );
                        }
                        self.flush_net_out();
                    }
                }
                EventKind::OriginAck { id, ack } => {
                    if let Some(p) = &mut self.pool {
                        p.on_ack(now, id, ack, &mut self.rng, &mut self.net_out);
                        if let Some(c) = p.user(id).and_then(|u| self.conns.get_mut(&u.conn)) {
                            c.on_wake(
                                now,
                                &mut self.edge_line,
                                Some(p),
                                &mut self.rng,
                                &mut self.net_out,
                            );
                        }
                        self.flush_net_out();
                    }
                }
                EventKind::OriginTimer { id, epoch } => {
                    if let Some(p) = &mut self.pool {
                        p.on_timer(now, id, epoch, &mut self.rng, &mut self.net_out);
                        self.flush_net_out();
                    }
                }
                EventKind::OriginClose { id } => {
                    if let Some(p) = &mut self.pool {
                        p.closed(id);
                    }
                }
                EventKind::Closed { conn_id } => {
                    self.conns.remove(&conn_id);
                    if let Some(p) = &mut self.pool {
                        p.abandon_all(now, conn_id, &mut self.net_out);
                        self.flush_net_out();
                    }
                }
                EventKind::ServerWake { conn_id } => {
                    if let Some(c) = self.conns.get_mut(&conn_id) {
                        c.on_wake(
                            now,
                            &mut self.edge_line,
                            self.pool.as_mut(),
                            &mut self.rng,
                            &mut self.net_out,
                        );
                        self.flush_net_out();
                    }
                }
                EventKind::Forget => {
                    self.forgotten = self.conns.keys().copied().max().unwrap_or_default();
                    let again = self.cfg.forgets.unwrap_or(Time::MAX / 2);
                    self.push(now + again, EventKind::Forget);
                }
                EventKind::ReaderWake => {
                    if self.reader_wake_at == Some(now) {
                        self.reader_wake_at = None;
                    }
                    self.step_reader_and_dispatch(now);
                }
                EventKind::PlanWake => {
                    if self.plan_wake_at == Some(now) {
                        self.plan_wake_at = None;
                    }
                    self.dispatch(now);
                }
                EventKind::PollTick => {
                    self.poll_scheduled = false;
                    self.dispatch(now);
                    self.maybe_schedule_poll(now);
                }
            }
        }
    }

    pub(super) fn maybe_schedule_poll(&mut self, now: Time) {
        if self.poll_scheduled || self.reader.is_done() || self.state.is_none() {
            return;
        }
        let round_ns = self
            .state
            .as_ref()
            .map_or(TICK_CAP, |s| s.speed.round.as_nanos() as Time);
        let step = round_ns.clamp(MS, TICK_CAP);
        self.poll_scheduled = true;
        self.push(now + step, EventKind::PollTick);
    }

    fn on_dial_done(&mut self, now: Time, slot: usize, conn_id: u64, connect_ns: Time) {
        let conn = ServerConn::new(conn_id, &self.cfg, self.http2, now);
        self.conns.insert(conn_id, conn);
        self.count_active_conns();
        let now_inst = to_instant(self.base, now);
        if !self.http2 {
            self.on_h1_dial_done(now, slot, conn_id, connect_ns, now_inst);
        } else {
            #[cfg(feature = "http2")]
            self.on_h2_dial_done(now, slot, conn_id, connect_ns, now_inst);
        }
    }

    fn on_deliveries(&mut self, now: Time, conn_id: u64, delivs: &[Delivery]) {
        if !self.http2 {
            self.on_h1_deliveries(now, conn_id, delivs);
        } else {
            #[cfg(feature = "http2")]
            self.on_h2_deliveries(now, conn_id, delivs);
        }
    }

    pub(super) fn step_reader_and_dispatch(&mut self, now: Time) {
        if let Some(state) = self.state.as_mut() {
            let wake = self.reader.step(now, state, &mut self.stats, self.trace);
            if let Some(at) = wake
                && self.reader_wake_at.is_none_or(|cur| at < cur)
            {
                self.reader_wake_at = Some(at);
                self.push(at, EventKind::ReaderWake);
            }
        }
        if !self.reader.is_done() {
            self.dispatch(now);
        }
    }

    pub(super) fn dispatch(&mut self, now: Time) {
        if self.state.is_none() || self.reader.is_done() {
            return;
        }
        if !self.http2 {
            self.dispatch_h1(now);
        } else {
            #[cfg(feature = "http2")]
            self.dispatch_h2(now);
        }
        let wake = self.state.as_ref().and_then(|s| s.wake);
        let wake = wake.map(|t| t.duration_since(self.base).as_nanos() as Time);
        if let Some(at) = wake
            && self.plan_wake_at.is_none_or(|cur| at < cur)
        {
            self.plan_wake_at = Some(at);
            self.push(at, EventKind::PlanWake);
        }
    }
}

pub(super) fn deliver_zeros(state: &mut State, a: &Asked, mut at: u64, mut n: u64) {
    while n > 0 {
        let chunk = n.min(ZERO_BUF.len() as u64);
        state.deliver(a, at, &ZERO_BUF[..chunk as usize]);
        at += chunk;
        n -= chunk;
    }
}
