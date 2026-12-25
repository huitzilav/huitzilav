// SPDX-License-Identifier: MPL-2.0
//! HTTP/2 client driver mirroring `streams::Driver` (`playback.rs`, `flow.rs`, `reserve.rs`).

use super::client::{EventKind, Proto, Sim, deliver_zeros};
use super::server::{Delivery, H2_START_WINDOW};
use super::{Time, to_instant};
use crate::own::Profile;
use crate::own::backlog::AGAIN;
use crate::own::multiplex::{Load, Planner};
use crate::own::plan::{Ask, Asked, CELL, Coming, State};
use crate::own::speed::{LINKS, Owed, Recovery};
use std::time::{Duration, Instant};

pub(super) struct H2Flight {
    stream_id: u64,
    line: usize,
    a: Asked,
    jump: bool,
    before: u64,
    pos: u64,
    promised: u64,
    answered: bool,
    last: Time,
}

impl H2Flight {
    fn remaining(&self) -> Asked {
        let mut a = self.a;
        a.start = self.pos;
        if a.suffix {
            a.start = self.pos.max(self.a.start.next_multiple_of(CELL));
            a.suffix = false;
        }
        a
    }

    fn shorten(&mut self, s: &mut State, n: u64) {
        let end = self
            .pos
            .saturating_add(n)
            .checked_next_multiple_of(CELL)
            .unwrap_or(u64::MAX);
        if !self.a.suffix && !self.a.extra && end < self.a.end {
            let mut rest = self.a;
            rest.start = end;
            release_asked(&rest, s);
            self.a.end = end;
        }
    }
}

fn release_asked(a: &Asked, s: &mut State) {
    if a.extra {
        return;
    }
    let first = if a.suffix {
        a.start.div_ceil(CELL)
    } else {
        a.start / CELL
    };
    for k in first..a.end.div_ceil(CELL) {
        if s.cells.get(&k).is_some_and(|c| c.flying) {
            s.cells.remove(&k);
        }
    }
    for run in &mut s.runs {
        run.front = 0;
    }
}

pub(super) struct H2Slot {
    pub(super) conn_id: Option<u64>,
    pub(super) dialing: bool,
    known_window: u64,
    target_window: u64,
    last_rx: Option<Time>,
    ping_max_gap: Time,
    gauge: Option<Gauge>,
    received: u64,
}

/// The last ping about what is under way, see `Driver::gauge`.
pub(super) struct Gauge {
    ping_id: u64,
    sent: Time,
    open: bool,
}

impl Default for H2Slot {
    fn default() -> Self {
        Self {
            conn_id: None,
            dialing: false,
            known_window: H2_START_WINDOW,
            target_window: H2_START_WINDOW,
            last_rx: None,
            ping_max_gap: 0,
            gauge: None,
            received: 0,
        }
    }
}

pub(super) struct ActivePing {
    film: usize,
    slot: usize,
    ping_id: u64,
    sent: Time,
}

fn compute_loads(slots: &[H2Slot; LINKS], flights: &[H2Flight]) -> [Load; LINKS] {
    let mut loads = [Load::default(); LINKS];
    for (l, sl) in loads.iter_mut().zip(slots.iter()) {
        if sl.conn_id.is_some() {
            l.limit = 100;
        }
    }
    for f in flights {
        let l = &mut loads[f.line];
        let bytes = f.a.end.saturating_sub(f.pos);
        l.bytes += bytes;
        l.streams += 1;
        l.waiting |= f.jump && !f.answered;
        l.streaming |= f.answered;
        l.coming.get_or_insert(Coming {
            bytes,
            begun: f.answered,
            sent: f.a.sent,
        });
    }
    loads
}

/// The same as `Driver::second_try`.
fn second_try(
    s: &mut State,
    k: usize,
    slots: &[H2Slot; LINKS],
    flights: &[H2Flight],
    loads: &[Load; LINKS],
) -> Option<Ask> {
    let first = flights.iter().find(|f| f.line == k && s.needs(&f.a))?;
    if flights.iter().any(|f| f.a.extra) {
        return None;
    }
    let line = (0..LINKS)
        .filter(|&i| i != k && slots[i].received > 0 && loads[i].streams < loads[i].limit)
        .min_by_key(|&i| (slots[i].last_rx <= Some(first.last), loads[i].bytes))?;
    let a = first.a;
    Some(s.ask_again(&a, line))
}

/// The same as `Driver::gauge`. Returns the pings to send.
fn gauge(
    s: &State,
    planner: &mut Planner,
    slots: &mut [H2Slot; LINKS],
    loads: &[Load; LINKS],
    asking: bool,
    next_ping_id: &mut u64,
    now: Time,
) -> Vec<(u64, u64)> {
    let relaxed = s.relaxed();
    if !relaxed {
        planner.backlog = Default::default();
    }
    if !relaxed || asking {
        slots.iter_mut().for_each(|sl| sl.gauge = None);
    }
    let mut pings = vec![];
    for (k, sl) in slots.iter_mut().enumerate() {
        let Some(cid) = sl.conn_id.filter(|_| relaxed && loads[k].streaming) else {
            continue;
        };
        let window = planner.window(&s.speed, k);
        planner.backlog[k].begin(s.speed.line[k].peak(), window);
        let again = AGAIN.as_nanos() as Time;
        let due = (sl.gauge.as_ref()).is_none_or(|g| !g.open && now - g.sent >= again);
        if due && !asking {
            sl.ping_max_gap = 0;
            sl.gauge = Some(Gauge {
                ping_id: *next_ping_id,
                sent: now,
                open: true,
            });
            pings.push((cid, *next_ping_id));
            *next_ping_id += 1;
        }
    }
    pings
}

impl Sim {
    /// The same as `Driver::gauged`.
    fn on_gauge(&mut self, now: Time, slot: usize, ping_id: u64) {
        if let (Some(state), Proto::H2 { slots, planner, .. }) =
            (self.state.as_ref(), &mut self.proto)
            && let Some(g) = &mut slots[slot].gauge
            && g.open
            && g.ping_id == ping_id
        {
            g.open = false;
            let took = Duration::from_nanos(now - g.sent);
            let sl = &slots[slot];
            let silence = sl.ping_max_gap.max(sl.last_rx.map_or(0, |t| now - t));
            let speed = &state.speed;
            let window = planner.window(speed, slot);
            let way = speed.round - speed.think;
            planner.backlog[slot].echo(window, way, took, Duration::from_nanos(silence));
        }
    }
    pub(super) fn on_h2_dial_done(
        &mut self,
        now: Time,
        slot: usize,
        conn_id: u64,
        connect_ns: Time,
        now_inst: Instant,
    ) {
        let (first, tail) = Profile::default().opening();
        let mut opening_h2 = false;
        if let Proto::H2 {
            slots,
            opening_connect_ns,
            ..
        } = &mut self.proto
        {
            slots[slot].dialing = false;
            slots[slot].conn_id = Some(conn_id);
            slots[slot].known_window = H2_START_WINDOW;
            slots[slot].target_window = H2_START_WINDOW;
            slots[slot].last_rx = None;
            slots[slot].ping_max_gap = 0;
            slots[slot].received = 0;

            if self.state.is_none() {
                if slot == 0 {
                    *opening_connect_ns = connect_ns;
                    opening_h2 = true;
                } else {
                    return;
                }
            }
        }
        if opening_h2 {
            let end = first.min(self.file_size);
            let mut a0 = Asked::new(0, end);
            a0.sent = now_inst;
            let sid0 = self.send_req(now, conn_id, (0, end));
            let mut list = vec![H2Flight {
                stream_id: sid0,
                line: 0,
                a: a0,
                jump: true,
                before: 0,
                pos: 0,
                promised: end,
                answered: false,
                last: now,
            }];
            if self.file_size >= end + tail {
                let mut a1 = Asked::end(tail);
                a1.start = self.file_size - tail;
                a1.end = self.file_size;
                a1.sent = now_inst;
                let sid1 = self.send_req(now, conn_id, (a1.start, tail));
                list.push(H2Flight {
                    stream_id: sid1,
                    line: 0,
                    a: a1,
                    jump: false,
                    before: 0,
                    pos: a1.start,
                    promised: a1.end,
                    answered: false,
                    last: now,
                });
            }
            if let Proto::H2 { flights, .. } = &mut self.proto {
                *flights = list;
            }
            return;
        }
        if let Some(s) = self.state.as_mut() {
            s.speed.connected(Duration::from_nanos(connect_ns));
            s.speed.renew(slot, now_inst);
            s.speed.opened(slot);
        }
        self.dispatch(now);
    }

    pub(super) fn on_h2_deliveries(&mut self, now: Time, conn_id: u64, delivs: &[Delivery]) {
        let slot = match &self.proto {
            Proto::H2 { slots, .. } => slots.iter().position(|s| s.conn_id == Some(conn_id)),
            _ => None,
        };
        let Some(slot) = slot else {
            return;
        };
        let now_inst = to_instant(self.base, now);

        for &d in delivs {
            match d {
                Delivery::Head { stream_id } => {
                    if self.state.is_none() {
                        let connect_ns = match &self.proto {
                            Proto::H2 {
                                opening_connect_ns, ..
                            } => *opening_connect_ns,
                            _ => unreachable!(),
                        };
                        let sent = match &self.proto {
                            Proto::H2 { flights, .. } => flights
                                .iter()
                                .find(|f| f.stream_id == stream_id)
                                .map(|f| f.a.sent),
                            _ => None,
                        };
                        let Some(sent) = sent else { continue };
                        let mut state = State::new(
                            self.file_size,
                            self.ahead,
                            Profile::default(),
                            Duration::from_nanos(connect_ns),
                            sent,
                        );
                        let took = now_inst.saturating_duration_since(sent);
                        state.speed.answer(now_inst, took, Duration::MAX, 0);
                        state.speed.suspect();
                        if let Proto::H2 {
                            flights, planner, ..
                        } = &mut self.proto
                        {
                            **planner = Planner::new(sent);
                            for f in flights.iter_mut() {
                                let start = if f.a.suffix {
                                    f.a.start.next_multiple_of(CELL)
                                } else {
                                    f.a.start
                                };
                                state.reserve(start, f.a.end);
                                if f.stream_id == stream_id {
                                    f.answered = true;
                                    f.last = now;
                                }
                            }
                        }
                        self.state = Some(state);
                        self.maybe_schedule_poll(now);
                        continue;
                    }
                    let (carried, silence) = match &mut self.proto {
                        Proto::H2 { slots, ping, .. } => {
                            let c: u64 = slots.iter().map(|s| s.received).sum();
                            let sl = &mut slots[slot];
                            let sil = sl
                                .last_rx
                                .map_or(Duration::MAX, |t| Duration::from_nanos(now - t));
                            if let Some(prev) = sl.last_rx
                                && (sl.gauge.is_some()
                                    || ping.as_ref().is_some_and(|p| p.film == slot))
                            {
                                sl.ping_max_gap = sl.ping_max_gap.max(now - prev);
                            }
                            sl.last_rx = Some(now);
                            (c, sil)
                        }
                        _ => unreachable!(),
                    };
                    if let (Some(state), Proto::H2 { flights, .. }) =
                        (self.state.as_mut(), &mut self.proto)
                        && let Some(f) = flights.iter_mut().find(|f| f.stream_id == stream_id)
                    {
                        f.answered = true;
                        f.last = now;
                        let took = now_inst.saturating_duration_since(f.a.sent);
                        state.speed.answer(
                            now_inst,
                            took,
                            silence,
                            carried.saturating_sub(f.before),
                        );
                    }
                }
                Delivery::Data {
                    stream_id,
                    bytes,
                    end_stream,
                } => {
                    let mut win_update: Option<u64> = None;
                    let mut cancel_stream = false;
                    if let Proto::H2 {
                        slots,
                        flights,
                        ping,
                        ..
                    } = &mut self.proto
                    {
                        let sl = &mut slots[slot];
                        if let Some(prev) = sl.last_rx
                            && (sl.gauge.is_some() || ping.as_ref().is_some_and(|p| p.film == slot))
                        {
                            sl.ping_max_gap = sl.ping_max_gap.max(now - prev);
                        }
                        sl.last_rx = Some(now);
                        sl.received += bytes;
                        self.stats.bytes_received += bytes;
                        sl.known_window = sl.known_window.saturating_sub(bytes);
                        let want = sl.target_window.saturating_sub(sl.known_window);
                        if want >= (sl.target_window / 4).max(32 << 10) {
                            sl.known_window += want;
                            win_update = Some(want);
                        }
                        if let Some(pos_idx) = flights.iter().position(|f| f.stream_id == stream_id)
                        {
                            let f = &mut flights[pos_idx];
                            let n = bytes.min(f.a.end.saturating_sub(f.pos));
                            if n > 0
                                && let Some(state) = self.state.as_mut()
                            {
                                deliver_zeros(state, &f.a, f.pos, n);
                                f.pos += n;
                                f.last = now;
                                state.count(slot, n, now_inst);
                            }
                            if end_stream || f.pos >= f.a.end {
                                if f.a.end < f.promised && !end_stream {
                                    cancel_stream = true;
                                }
                                flights.swap_remove(pos_idx);
                            }
                        }
                    }
                    if let Some(delta) = win_update {
                        let arrive = self.edge_line.up_arrival(now);
                        self.push(arrive, EventKind::H2WindowUpdate { conn_id, delta });
                    }
                    if cancel_stream {
                        let arrive = self.edge_line.up_arrival(now);
                        self.push(arrive, EventKind::H2Cancel { conn_id, stream_id });
                    }
                }
                Delivery::PingAck { ping_id } => {
                    self.on_gauge(now, slot, ping_id);
                    let mut resend: Option<(u64, u64)> = None;
                    if let (
                        Some(state),
                        Proto::H2 {
                            slots,
                            ping,
                            next_ping_id,
                            ..
                        },
                    ) = (self.state.as_mut(), &mut self.proto)
                        && let Some(active) = ping.as_ref()
                        && active.slot == slot
                        && active.ping_id == ping_id
                    {
                        let film = active.film;
                        let tail_gap = slots[film].last_rx.map_or(0, |t| now - t);
                        let silence = slots[film].ping_max_gap.max(tail_gap);
                        let took = now - active.sent;
                        let again = state.speed.echo(
                            now_inst,
                            Duration::from_nanos(took),
                            Duration::from_nanos(silence),
                        );
                        if again && let Some(cid) = slots[slot].conn_id {
                            let id = *next_ping_id;
                            *next_ping_id += 1;
                            slots[film].ping_max_gap = 0;
                            *ping = Some(ActivePing {
                                film,
                                slot,
                                ping_id: id,
                                sent: now,
                            });
                            resend = Some((cid, id));
                        } else {
                            *ping = None;
                        }
                    }
                    if let Some((cid, id)) = resend {
                        let arrive = self.edge_line.up_arrival(now);
                        self.push(
                            arrive,
                            EventKind::H2Ping {
                                conn_id: cid,
                                ping_id: id,
                            },
                        );
                    }
                }
            }
        }
        self.step_reader_and_dispatch(now);
    }

    pub(super) fn dispatch_h2(&mut self, now: Time) {
        let now_inst = to_instant(self.base, now);
        loop {
            let mut to_dial: Vec<usize> = Vec::new();
            let mut to_drop: Vec<u64> = Vec::new();
            let mut to_cancel: Vec<(u64, u64)> = Vec::new();
            let mut to_win: Vec<(u64, u64)> = Vec::new();
            let mut to_ping: Vec<(u64, u64)> = Vec::new();
            let mut to_send: Option<(usize, u64, Asked, bool, u64)> = None;

            {
                let state = self.state.as_mut().unwrap();
                let Proto::H2 {
                    slots,
                    flights,
                    planner,
                    ping,
                    next_ping_id,
                    last_links,
                    ..
                } = &mut self.proto
                else {
                    return;
                };

                // Tick speed and check ping timeout.
                let initial_loads = compute_loads(slots, flights);
                state
                    .speed
                    .tick(now_inst, initial_loads.map(|l| l.streaming));
                if let Some(active) = ping.as_ref() {
                    let limit = (8 * state.speed.round)
                        .max(Duration::from_secs(1))
                        .as_nanos() as Time;
                    if slots[active.slot].conn_id.is_none() || now - active.sent > limit {
                        state.speed.unanswered();
                        *ping = None;
                    }
                }

                // Manage connection count.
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
                let have_or_dialing = slots
                    .iter()
                    .filter(|s| s.conn_id.is_some() || s.dialing)
                    .count();
                if have_or_dialing < links {
                    let mut need = links - have_or_dialing;
                    for (k, sl) in slots.iter().enumerate() {
                        if need == 0 {
                            break;
                        }
                        if sl.conn_id.is_none() && !sl.dialing {
                            to_dial.push(k);
                            need -= 1;
                        }
                    }
                }

                let before = compute_loads(slots, flights);
                if state.speed.many() {
                    for f in flights.iter_mut() {
                        if !state.needs(&f.a) {
                            continue;
                        }
                        if let Some(n) = state.speed.enough(f.line, before[f.line].bytes, now_inst)
                        {
                            f.shorten(state, n);
                        }
                    }
                } else if let Some((at, _)) = state.demand {
                    let window = planner.window(&state.speed, planner.primary);
                    flights.retain(|f| {
                        let late = f.a.end > at && f.pos.saturating_add(window) < at;
                        if late {
                            release_asked(&f.a, state);
                            if let Some(cid) = slots[f.line].conn_id {
                                to_cancel.push((cid, f.stream_id));
                            }
                        }
                        !late
                    });
                }

                let loads = compute_loads(slots, flights);
                let first = |k: usize| {
                    flights
                        .iter()
                        .filter(|f| f.line == k)
                        .min_by_key(|f| f.a.sent)
                };
                let awaited =
                    |k: usize, s: &State| flights.iter().find(|f| f.line == k && s.needs(&f.a));
                let owed = std::array::from_fn(|k| {
                    if slots[k].conn_id.is_none() {
                        return Owed::default();
                    }
                    let age = first(k).map_or(Duration::ZERO, |f| {
                        now_inst.saturating_duration_since(f.a.sent)
                    });
                    let last = flights
                        .iter()
                        .filter(|f| f.line == k)
                        .map(|f| f.last)
                        .max()
                        .or(slots[k].last_rx);
                    Owed {
                        bytes: loads[k].bytes,
                        age,
                        heard: last.map_or(age, |t| Duration::from_nanos(now.saturating_sub(t))),
                        tries: first(k).map_or(0, |f| state.tries(f.pos)),
                        begun: awaited(k, state).or(first(k)).is_some_and(|f| f.answered),
                        doubt: state.doubt(
                            (flights.iter().filter(|f| f.line == k)).map(|f| (&f.a, f.answered)),
                        ),
                        ready: loads[k].limit > 0 && slots[k].received > 0,
                        fresh: slots[k].received == 0,
                        next: flights.iter().any(|f| f.line == k && state.needs(&f.a)),
                    }
                });
                let mut retired_stuck = false;
                let idle = |&k: &usize| loads[k].streams == 0 && loads[k].limit > 0;
                let rest = (state.speed.opened.filter(idle)).or_else(|| (0..LINKS).find(idle));
                let pending = flights.iter().find(|f| f.a.extra).map(|f| f.line);
                let skip = state.urgent().is_some();
                let recovery = state.speed.outage(&owed, rest, pending, skip, now_inst);
                let replace = match recovery {
                    Some(Recovery::Replace(k) | Recovery::Late(k)) => Some(k),
                    _ => state.speed.stuck(owed, now_inst),
                };
                if let Some(k) = replace {
                    if recovery != Some(Recovery::Replace(k))
                        && owed[k].next
                        && let Some(f) = first(k)
                    {
                        state.give_up(f.pos);
                    }
                    flights.retain(|f| {
                        if f.line == k {
                            if !f.a.extra {
                                release_asked(&f.a, state);
                            }
                            return false;
                        }
                        true
                    });
                    state.speed.renew(k, now_inst);
                    if let Some(cid) = slots[k].conn_id.take() {
                        to_drop.push(cid);
                    }
                    if planner.primary == k
                        && let Some(other) = (0..LINKS)
                            .filter(|&i| slots[i].conn_id.is_some())
                            .min_by_key(|&i| slots[i].received == 0)
                    {
                        planner.primary = other;
                    }
                    to_dial.push(k);
                    retired_stuck = true;
                }

                if !retired_stuck {
                    state.wake = None;
                    let urgent = state.urgent().is_some();
                    if urgent {
                        flights.retain_mut(|f| {
                            let n = Planner::wanted(state, &f.remaining(), now_inst);
                            if n > 0 {
                                f.shorten(state, n);
                                return true;
                            }
                            release_asked(&f.a, state);
                            if let Some(cid) = slots[f.line].conn_id {
                                to_cancel.push((cid, f.stream_id));
                            }
                            false
                        });
                    }

                    let loads = compute_loads(slots, flights);
                    let dropped = std::array::from_fn(|k| {
                        let window = planner.window(&state.speed, k);
                        before[k]
                            .bytes
                            .min(window)
                            .saturating_sub(loads[k].bytes.min(window))
                    });
                    let question = match recovery {
                        Some(Recovery::Ask(k)) if !urgent => state.question(k),
                        None if !urgent => (state.speed.doubtful(&owed))
                            .and_then(|k| second_try(state, k, slots, flights, &loads)),
                        _ => None,
                    };
                    let ask = question.or_else(|| planner.next(state, &loads, dropped, now_inst));

                    // Update flow-control windows for every open connection.
                    for (k, sl) in slots.iter_mut().enumerate() {
                        let Some(cid) = sl.conn_id else { continue };
                        let mut win = planner.window(&state.speed, k);
                        if flights.iter().any(|f| f.line == k && f.a.end < f.promised) {
                            win = win.min(loads[k].bytes.max(2 * CELL));
                        }
                        sl.target_window = win;
                        let want = sl.target_window.saturating_sub(sl.known_window);
                        if want >= (sl.target_window / 4).max(32 << 10)
                            || (sl.known_window == 0 && want > 0)
                        {
                            sl.known_window += want;
                            to_win.push((cid, want));
                        }
                    }

                    // Send a ping if Speed asks for one.
                    let film = planner.primary;
                    let rests = |&i: &usize| {
                        i != film
                            && loads[i].streams == 0
                            && loads[i].limit > 0
                            && slots[i].conn_id.is_some()
                    };
                    let reserve = (0..slots.len()).find(rests).filter(|_| !state.speed.many());
                    (state.speed.rests, state.speed.pings) = (reserve.is_some(), true);
                    let pk = reserve.unwrap_or(film);
                    if ping.is_none()
                        && !state.speed.many()
                        && loads[film].streaming
                        && let Some(cid) = slots[pk].conn_id
                        && state.speed.ask(now_inst)
                    {
                        let id = *next_ping_id;
                        *next_ping_id += 1;
                        slots[film].ping_max_gap = 0;
                        *ping = Some(ActivePing {
                            film,
                            slot: pk,
                            ping_id: id,
                            sent: now,
                        });
                        to_ping.push((cid, id));
                    }
                    let asking = ping.is_some();
                    to_ping.extend(gauge(
                        state,
                        planner,
                        slots,
                        &loads,
                        asking,
                        next_ping_id,
                        now,
                    ));

                    if let Some(Ask {
                        line,
                        start,
                        end,
                        extra,
                        probe,
                        ..
                    }) = ask
                        && let Some(cid) = slots[line].conn_id
                    {
                        let mut a = Asked::new(start, end);
                        a.sent = now_inst;
                        (a.extra, a.spare) = (extra, probe);
                        if !extra && !probe {
                            state.reserve(start, end);
                        }
                        let carried: u64 = slots.iter().map(|s| s.received).sum();
                        if self.trace {
                            eprintln!(
                                "{:8.1} ms  REQ h2 line={} {}..{} ({} KiB) round {} think {} window {} KiB{}",
                                now as f64 / 1e6,
                                line,
                                start,
                                end,
                                (end - start) >> 10,
                                state.speed.round.as_millis(),
                                state.think().as_millis(),
                                state.speed.window() >> 10,
                                if urgent { " [urgent]" } else { "" }
                            );
                        }
                        to_send = Some((line, cid, a, urgent, carried));
                    }
                }
            }

            let rerun = !to_drop.is_empty();
            for cid in to_drop {
                self.close(now, cid);
            }
            for (cid, sid) in to_cancel {
                let arrive = self.edge_line.up_arrival(now);
                self.push(
                    arrive,
                    EventKind::H2Cancel {
                        conn_id: cid,
                        stream_id: sid,
                    },
                );
            }
            for (cid, delta) in to_win {
                let arrive = self.edge_line.up_arrival(now);
                self.push(
                    arrive,
                    EventKind::H2WindowUpdate {
                        conn_id: cid,
                        delta,
                    },
                );
            }
            for (cid, pid) in to_ping {
                let arrive = self.edge_line.up_arrival(now);
                self.push(
                    arrive,
                    EventKind::H2Ping {
                        conn_id: cid,
                        ping_id: pid,
                    },
                );
            }
            for k in to_dial {
                self.dial(now, k);
            }
            if let Some((line, cid, a, jump, before)) = to_send {
                let sid = self.send_req(now, cid, (a.start, a.end - a.start));
                if let Proto::H2 { flights, .. } = &mut self.proto {
                    flights.push(H2Flight {
                        stream_id: sid,
                        line,
                        a,
                        jump,
                        before,
                        pos: a.start,
                        promised: a.end,
                        answered: false,
                        last: now,
                    });
                }
                continue;
            }
            if rerun {
                continue;
            }
            break;
        }
    }
}
