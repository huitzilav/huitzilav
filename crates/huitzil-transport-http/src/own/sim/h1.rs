// SPDX-License-Identifier: MPL-2.0
//! HTTP/1.1 client driver mirroring `Pipe::dispatch` and `Pipe::receive`.

use super::client::{Proto, Sim, deliver_zeros};
use super::server::Delivery;
use super::{Time, to_instant};
use crate::own::Profile;
use crate::own::plan::{Ask, Asked, BASE, Line as PlanLine, State};
use crate::own::speed::LINKS;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct H1Slot {
    pub(super) conn_id: Option<u64>,
    pub(super) dialing: bool,
    pub(super) delivered: u64,
    /// Buffered early deliveries before `State` is initialized (slots 1 and 2).
    pub(super) early: Vec<(Time, Delivery)>,
}

impl Sim {
    pub(super) fn on_h1_dial_done(
        &mut self,
        now: Time,
        slot: usize,
        conn_id: u64,
        connect_ns: Time,
        now_inst: Instant,
    ) {
        let (first, tail) = Profile::default().opening();
        let mut opening_send: Option<((u64, u64), Time)> = None;
        match &mut self.proto {
            Proto::H1 {
                slots,
                opening_asked,
                opening_connect_ns,
                ..
            } => {
                slots[slot].dialing = false;
                slots[slot].conn_id = Some(conn_id);
                slots[slot].delivered = 0;

                if self.state.is_none() {
                    if slot == 0 {
                        let end = first.min(self.file_size);
                        let mut a = Asked::new(0, end);
                        a.sent = now_inst;
                        a.alone = true;
                        *opening_asked = Some(a);
                        *opening_connect_ns = connect_ns;
                        opening_send = Some(((0, end), now));
                    } else if slot == 1 {
                        let n = tail.min(self.file_size);
                        opening_send = Some(((self.file_size - n, n), now));
                    } else if slot == 2 {
                        // One round trip later.
                        opening_send = Some(((0, 1), now + connect_ns));
                    }
                }
            }
            #[cfg(feature = "http2")]
            Proto::H2 { .. } => unreachable!(),
        }
        if let Some((len, at)) = opening_send {
            self.send_req(at, conn_id, len);
            return;
        }
        if self.state.is_none() {
            return;
        }
        if let Some(s) = self.state.as_mut() {
            s.speed.connected(Duration::from_nanos(connect_ns));
            s.speed.renew(slot, now_inst);
            if slot < s.lines.len() {
                s.lines[slot].online = true;
                if s.lines[slot].asked.is_empty() {
                    s.speed.opened(slot);
                }
            }
        }
        self.dispatch(now);
    }

    pub(super) fn on_h1_deliveries(&mut self, now: Time, conn_id: u64, delivs: &[Delivery]) {
        let slot = match &self.proto {
            Proto::H1 { slots, .. } => slots.iter().position(|s| s.conn_id == Some(conn_id)),
            #[cfg(feature = "http2")]
            _ => None,
        };
        let Some(slot) = slot else {
            return;
        };

        if self.state.is_none() {
            if slot != 0 {
                match &mut self.proto {
                    Proto::H1 { slots, .. } => {
                        for &d in delivs {
                            slots[slot].early.push((now, d));
                        }
                    }
                    #[cfg(feature = "http2")]
                    Proto::H2 { .. } => unreachable!(),
                }
                return;
            }
            // Slot 0 opening head initializes State.
            let (ask0, connect_ns) = match &self.proto {
                Proto::H1 {
                    opening_asked,
                    opening_connect_ns,
                    ..
                } => (opening_asked.unwrap(), *opening_connect_ns),
                #[cfg(feature = "http2")]
                _ => unreachable!(),
            };
            let (_, tail) = Profile::default().opening();
            let mut state = State::new(
                self.file_size,
                self.ahead,
                Profile::default(),
                Duration::from_nanos(connect_ns),
                ask0.sent,
            );
            state.queue(0, ask0);
            state.lines[0].online = true;
            let mut end = Asked::end(tail);
            (end.start, end.end) = (self.file_size.saturating_sub(tail), self.file_size);
            end.sent = ask0.sent;
            end.spare = self.file_size < ask0.end + tail;
            state.queue(1, end);
            let mut spare = Asked::spare();
            spare.sent = ask0.sent + Duration::from_nanos(connect_ns);
            spare.early = true;
            state.queue(2, spare);
            self.state = Some(state);

            // Replay any early deliveries that arrived on slots 1 and 2 before slot 0's head.
            let mut early_all = Vec::new();
            match &mut self.proto {
                Proto::H1 { slots, .. } => {
                    for (s, slot) in slots.iter_mut().enumerate().take(BASE).skip(1) {
                        for item in slot.early.drain(..) {
                            early_all.push((s, item.0, item.1));
                        }
                    }
                }
                #[cfg(feature = "http2")]
                Proto::H2 { .. } => unreachable!(),
            }
            for &d in delivs {
                self.apply_h1_delivery(now, 0, d);
            }
            for (s, t, d) in early_all {
                self.apply_h1_delivery(t, s, d);
            }
            self.step_reader_and_dispatch(now);
            self.maybe_schedule_poll(now);
            return;
        }

        for &d in delivs {
            self.apply_h1_delivery(now, slot, d);
        }
        self.step_reader_and_dispatch(now);
    }

    fn apply_h1_delivery(&mut self, now: Time, slot: usize, d: Delivery) {
        let now_inst = to_instant(self.base, now);
        let Some(state) = self.state.as_mut() else {
            return;
        };
        let slots = match &mut self.proto {
            Proto::H1 { slots, .. } => slots,
            #[cfg(feature = "http2")]
            Proto::H2 { .. } => return,
        };
        let Some(a) = state.lines[slot].asked.front().copied() else {
            return;
        };
        match d {
            Delivery::Head { .. } => {
                state.answered(slot, &a, now_inst);
            }
            Delivery::Data {
                bytes, end_stream, ..
            } => {
                let at = a.start + slots[slot].delivered;
                let n = bytes.min(a.end.saturating_sub(at));
                if n > 0 {
                    let l = &mut state.lines[slot];
                    l.flying = l.flying.saturating_sub(n);
                    l.received += n;
                    l.last = Some(now_inst);
                    self.stats.bytes_received += n;
                    if !a.spare {
                        deliver_zeros(state, &a, at, n);
                        state.arrived(slot, n, now_inst);
                    }
                    slots[slot].delivered += n;
                }
                if state.lines[slot].cut && state.lines[slot].flying == 0 {
                    slots[slot].delivered = 0;
                    state.lost(slot);
                    state.speed.renew(slot, now_inst);
                    let again = slot < BASE || slot < state.speed.links();
                    if let Some(cid) = slots[slot].conn_id.take() {
                        self.close(now, cid);
                    }
                    if again {
                        self.dial(now, slot);
                    }
                    return;
                }
                if end_stream || at + n >= a.end {
                    slots[slot].delivered = 0;
                    let l = &mut state.lines[slot];
                    l.asked.pop_front();
                    l.begun = false;
                    l.ended = Some(now_inst);
                    if l.asked.is_empty() {
                        l.online = true;
                    }
                    if slot >= BASE && l.asked.is_empty() && slot >= state.speed.links() {
                        state.lost(slot);
                        state.speed.renew(slot, now_inst);
                        if let Some(cid) = slots[slot].conn_id.take() {
                            self.close(now, cid);
                        }
                    }
                }
            }
            #[cfg(feature = "http2")]
            Delivery::PingAck { .. } => {}
        }
    }

    pub(super) fn dispatch_h1(&mut self, now: Time) {
        let now_inst = to_instant(self.base, now);
        loop {
            let mut to_dial: Vec<usize> = Vec::new();
            let mut to_drop: Vec<u64> = Vec::new();
            let mut to_send: Option<(u64, (u64, u64))> = None;

            {
                let state = self.state.as_mut().unwrap();
                let (slots, last_links) = match &mut self.proto {
                    Proto::H1 {
                        slots, last_links, ..
                    } => (slots, last_links),
                    #[cfg(feature = "http2")]
                    Proto::H2 { .. } => return,
                };

                let before_serial: [u64; LINKS] =
                    std::array::from_fn(|k| state.lines.get(k).map_or(0, |l| l.serial));
                let next = state.next(now_inst);

                // Sync any connections abandoned by State::next (quickest or stuck).
                for (k, line) in state.lines.iter().enumerate() {
                    if line.serial != before_serial[k] {
                        state.speed.renew(k, now_inst);
                        slots[k].delivered = 0;
                        if let Some(cid) = slots[k].conn_id.take() {
                            to_drop.push(cid);
                        }
                        if k < BASE || k < state.speed.links() {
                            to_dial.push(k);
                        }
                    }
                }

                let links = state.speed.links();
                if links != *last_links {
                    if self.trace {
                        eprintln!(
                            "{:8.1} ms  CONNS {} -> {} (width {})",
                            now as f64 / 1e6,
                            *last_links,
                            links,
                            state.speed.width
                        );
                    }
                    *last_links = links;
                }
                while state.lines.len() < links {
                    let k = state.lines.len();
                    state.lines.push(PlanLine::default());
                    to_dial.push(k);
                }
                for k in BASE..state.lines.len() {
                    if state.lines[k].asked.is_empty()
                        && k >= links
                        && let Some(cid) = slots[k].conn_id.take()
                    {
                        state.lost(k);
                        state.speed.renew(k, now_inst);
                        slots[k].delivered = 0;
                        to_drop.push(cid);
                    }
                }
                for k in 0..state.lines.len() {
                    if state.lines[k].cut && state.lines[k].flying == 0 {
                        state.lost(k);
                        state.speed.renew(k, now_inst);
                        slots[k].delivered = 0;
                        if let Some(cid) = slots[k].conn_id.take() {
                            to_drop.push(cid);
                        }
                        if k < BASE || k < links {
                            to_dial.push(k);
                        }
                    }
                }

                if let Some(Ask {
                    line: i,
                    start,
                    end,
                    extra,
                    probe,
                    ..
                }) = next
                {
                    if let Some(cid) = slots[i].conn_id {
                        let mut a = Asked::new(start, end);
                        a.sent = now_inst;
                        a.alone = state.lines[i].asked.is_empty();
                        (a.extra, a.spare) = (extra, probe);
                        state.queue(i, a);
                        if self.trace {
                            eprintln!(
                                "{:8.1} ms  REQ h1 line={} {}..{} ({} KiB) round {} think {} window {} KiB{}",
                                now as f64 / 1e6,
                                i,
                                start,
                                end,
                                (end - start) >> 10,
                                state.speed.round.as_millis(),
                                state.think().as_millis(),
                                state.speed.window() >> 10,
                                if extra {
                                    " [extra]"
                                } else if probe {
                                    " [probe]"
                                } else {
                                    ""
                                }
                            );
                        }
                        to_send = Some((cid, (start, end - start)));
                    } else {
                        state.lines[i].online = false;
                        to_dial.push(i);
                    }
                }
            }

            for cid in to_drop {
                self.close(now, cid);
            }
            for k in to_dial {
                self.dial(now, k);
            }
            if let Some((cid, len)) = to_send {
                self.send_req(now, cid, len);
                continue;
            }
            break;
        }
    }
}
