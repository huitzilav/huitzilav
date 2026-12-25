// SPDX-License-Identifier: MPL-2.0
//! The connections a CDN keeps to the server behind it. All its clients share them, and the one
//! used last is used next, because its server sends fast right away.

use super::line::Line;
use super::server::{CdnConfig, Delivery, H1_HEAD_BYTES, H1Req, NetOut, WireKind, WireStream};
use super::tcp::{Ack, Segment, TcpConn};
use super::{Rng, Time};
use std::collections::HashMap;

/// Who sent a request: a client connection, on HTTP/2 one of its streams, on HTTP/1.1 stream 0.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct User {
    pub(super) conn: u64,
    pub(super) stream: u64,
}

struct Upstream {
    tcp: TcpConn,
    wire: WireStream,
    /// When its TCP handshake is done.
    ready_at: Time,
    /// Whose request it carries.
    user: Option<User>,
    active: Option<H1Req>,
}

pub(super) struct Pool {
    line: Line,
    slow_start_after_idle: bool,
    conns: HashMap<u64, Upstream>,
    /// The one used last is at the end.
    idle: Vec<u64>,
    /// Who uses which one.
    using: HashMap<User, u64>,
    next_id: u64,
    segs: Vec<Segment>,
}

impl Pool {
    pub(super) fn new(cfg: &CdnConfig) -> Self {
        Self {
            line: Line::new(cfg.origin, cfg.origin_changes.clone()),
            slow_start_after_idle: cfg.origin_slow_start_after_idle,
            conns: HashMap::new(),
            idle: Vec::new(),
            using: HashMap::new(),
            next_id: 1,
            segs: Vec::new(),
        }
    }

    /// Sends a request to the server.
    pub(super) fn request(
        &mut self,
        now: Time,
        user: User,
        (stream_id, remaining): (u64, u64),
        think_ns: Time,
    ) {
        let one_way = self.line.one_way_ns(now);
        let id = self.idle.pop().unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            let up = Upstream {
                tcp: TcpConn::new(self.slow_start_after_idle, false, now),
                wire: WireStream::new(),
                ready_at: now + 2 * one_way,
                user: None,
                active: None,
            };
            self.conns.insert(id, up);
            id
        });
        let up = self.conns.get_mut(&id).unwrap();
        up.user = Some(user);
        up.active = Some(H1Req {
            stream_id,
            remaining,
            head_sent: false,
            ready_at: now.max(up.ready_at) + one_way + think_ns,
        });
        self.using.insert(user, id);
    }

    /// Who uses it.
    pub(super) fn user(&self, id: u64) -> Option<User> {
        self.conns.get(&id)?.user
    }

    /// The connection that `user` has.
    pub(super) fn using(&self, user: User) -> Option<u64> {
        self.using.get(&user).copied()
    }

    /// Client connection `conn` is gone.
    pub(super) fn abandon_all(&mut self, now: Time, conn: u64, out: &mut Vec<NetOut>) {
        let mut users: Vec<_> = self
            .using
            .keys()
            .filter(|u| u.conn == conn)
            .copied()
            .collect();
        users.sort_unstable_by_key(|u| u.stream);
        for user in users {
            self.abandon(now, user, out);
        }
    }

    /// Nobody wants the rest of the answer for `user`. The server learns that from the end of the
    /// connection, and sends until then.
    pub(super) fn abandon(&mut self, now: Time, user: User, out: &mut Vec<NetOut>) {
        if let Some(id) = self.using.remove(&user)
            && let Some(up) = self.conns.get_mut(&id)
        {
            up.user = None;
            let at = now + self.line.one_way_ns(now);
            out.push(NetOut::OriginClose { id, at });
        }
    }

    /// Connection `id` is free again. A request that waits for a new one takes it, and the new one
    /// is there for later.
    fn release(&mut self, now: Time, id: u64, out: &mut Vec<NetOut>) {
        if let Some(user) = self.conns.get_mut(&id).and_then(|up| up.user.take()) {
            self.using.remove(&user);
        }
        let dialed = |(&k, up): (&u64, &Upstream)| {
            (now < up.ready_at && up.user.is_some() && up.active.is_some()).then_some(k)
        };
        let Some(other) = self.conns.iter().filter_map(dialed).min() else {
            self.idle.push(id);
            return;
        };
        let late = self.conns.get_mut(&other).unwrap();
        let (user, mut req) = (late.user.take().unwrap(), late.active.take().unwrap());
        req.ready_at = now + req.ready_at - late.ready_at;
        self.idle.insert(0, other);
        out.push(NetOut::ServerWake {
            conn_id: user.conn,
            at: req.ready_at,
        });
        let up = self.conns.get_mut(&id).unwrap();
        (up.user, up.active) = (Some(user), Some(req));
        self.using.insert(user, id);
    }

    pub(super) fn closed(&mut self, id: u64) {
        self.conns.remove(&id);
    }

    /// Only so much fits at the edge.
    pub(super) fn limit(&mut self, id: u64, room: u64) {
        if let Some(up) = self.conns.get_mut(&id) {
            up.tcp.set_rwnd_limit(Some(room));
        }
    }

    /// Hands the answer to TCP as far as it fits. Returns when to look again.
    pub(super) fn pump(
        &mut self,
        now: Time,
        id: u64,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) -> Option<Time> {
        let up = self.conns.get_mut(&id)?;
        let mut pushed = false;
        while let Some(req) = up.active.as_mut() {
            if now < req.ready_at {
                return Some(req.ready_at);
            }
            let free = up.tcp.free_send_buf();
            if free < H1_HEAD_BYTES {
                break;
            }
            let stream_id = req.stream_id;
            if !req.head_sent {
                req.head_sent = true;
                let last = req.remaining == 0;
                let head = WireKind::Head { stream_id };
                up.wire.push(&mut up.tcp, H1_HEAD_BYTES, last, head);
                pushed = true;
            }
            let take = req.remaining.min(up.tcp.free_send_buf());
            if take > 0 {
                req.remaining -= take;
                let end_stream = req.remaining == 0;
                let data = WireKind::Data {
                    stream_id,
                    end_stream,
                };
                up.wire.push(&mut up.tcp, take, end_stream, data);
                pushed = true;
            }
            if req.remaining > 0 {
                break;
            }
            up.active = None;
        }
        if pushed {
            self.segs.clear();
            up.tcp.send_ready(now, &mut self.segs);
            self.emit(now, id, rng, out);
        }
        None
    }

    /// Data arrives at the edge. True if that ends the answer and the connection is free again.
    pub(super) fn on_segment(
        &mut self,
        now: Time,
        id: u64,
        seg: Segment,
        deliveries: &mut Vec<Delivery>,
        out: &mut Vec<NetOut>,
    ) -> bool {
        let Some(up) = self.conns.get_mut(&id) else {
            return false;
        };
        let (ack, delivered) = up.tcp.on_segment(seg);
        let arrive = self.line.up_arrival(now);
        out.push(NetOut::OriginAck { id, ack, arrive });
        up.wire.advance(delivered, deliveries);
        let ends = |d: &Delivery| {
            matches!(
                d,
                Delivery::Data {
                    end_stream: true,
                    ..
                }
            )
        };
        let done = up.user.is_some() && deliveries.iter().any(ends);
        if done {
            self.release(now, id, out);
        }
        done
    }

    pub(super) fn on_ack(
        &mut self,
        now: Time,
        id: u64,
        ack: Ack,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        if let Some(up) = self.conns.get_mut(&id) {
            self.segs.clear();
            up.tcp.on_ack(now, ack, &mut self.segs);
            self.emit(now, id, rng, out);
        }
    }

    pub(super) fn on_timer(
        &mut self,
        now: Time,
        id: u64,
        epoch: u64,
        rng: &mut Rng,
        out: &mut Vec<NetOut>,
    ) {
        if let Some(up) = self.conns.get_mut(&id) {
            self.segs.clear();
            up.tcp.on_timer(now, epoch, &mut self.segs);
            self.emit(now, id, rng, out);
        }
    }

    fn emit(&mut self, now: Time, id: u64, rng: &mut Rng, out: &mut Vec<NetOut>) {
        for seg in self.segs.drain(..) {
            if let Some(arrive) = self.line.send_down(now, seg.wire_bytes, rng) {
                out.push(NetOut::OriginSeg { id, seg, arrive });
            }
        }
        let up = self.conns.get_mut(&id);
        if let Some((at, epoch)) = up.and_then(|up| up.tcp.take_timer()) {
            out.push(NetOut::OriginTimer { id, at, epoch });
        }
    }
}

/// A real CDN does this too: skips there took any time between that of a used and of a new connection.
#[test]
fn a_waiting_request_takes_the_connection_that_comes_free() {
    use super::MS;
    let mut p = Pool::new(&CdnConfig {
        origin: super::line::LineSpec {
            rate_bps: 1e8,
            one_way_ns: 50 * MS,
            queue_pkts: 1000,
            loss: 0.0,
        },
        origin_changes: Vec::new(),
        origin_slow_start_after_idle: true,
    });
    let user = |conn| User { conn, stream: 0 };
    let ready = |p: &Pool, k| {
        p.conns[&p.using(user(k)).unwrap()]
            .active
            .as_ref()
            .unwrap()
            .ready_at
    };
    let mut out = Vec::new();
    p.request(0, user(1), (1, 1000), 0);
    p.request(150 * MS, user(2), (2, 1000), 0);
    let (first, second) = (p.using(user(1)).unwrap(), p.using(user(2)).unwrap());
    assert_eq!(ready(&p, 2), 300 * MS);
    p.release(200 * MS, first, &mut out);
    assert_eq!((p.using(user(1)), p.using(user(2))), (None, Some(first)));
    assert_eq!(ready(&p, 2), 250 * MS);
    assert!(matches!(out[..], [NetOut::ServerWake { conn_id: 2, at }] if at == 250 * MS));
    // The new one is there for the next request as soon as it is connected.
    p.request(210 * MS, user(3), (3, 1000), 0);
    assert_eq!((p.using(user(3)), ready(&p, 3)), (Some(second), 300 * MS));
}
