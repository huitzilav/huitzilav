// SPDX-License-Identifier: MPL-2.0
//! Per-connection TCP sender/receiver (RFCs 2861, 5681, 6298, 7661, 8985, 9438, 9937) and TLS record framing.

use super::{MS, SEC, Time};
use std::collections::{BTreeMap, VecDeque};

pub(super) const MSS: u64 = 1448;
pub(super) const WIRE_OVERHEAD: u64 = 1514 - MSS;
pub(super) const IW: u64 = 10 * MSS;
pub(super) const SEND_BUF: u64 = 4 << 20;

const MIN_RTO: Time = 200 * MS;
const MAX_RTO: Time = 60 * SEC;
const INIT_RTO: Time = SEC;

// CUBIC (RFC 9438) constants.
const CUBIC_C: f64 = 0.4;
const CUBIC_BETA: f64 = 0.7;
const CUBIC_ALPHA_AIMD: f64 = 3.0 * (1.0 - CUBIC_BETA) / (1.0 + CUBIC_BETA);

// HyStart (Ha and Rhee, "Hybrid Slow Start for High-Bandwidth and Long-Distance Networks", 2008).
const HYSTART_LOW_WINDOW: u64 = 16 * MSS;
const HYSTART_MIN_SAMPLES: u32 = 8;
const HYSTART_MIN_THRESH: Time = 4 * MS;
const HYSTART_MAX_THRESH: Time = 16 * MS;
/// Answers further apart than this do not belong to one train.
const HYSTART_ACK_GAP: Time = 2 * MS;

// TLS dynamic record sizing: 1 packet each for the first 128 KiB, 16 KiB later.
const TLS_SMALL_LIMIT: u64 = 128 << 10;
const TLS_SMALL_REC: u64 = MSS;
const TLS_LARGE_REC: u64 = 16 << 10;

/// A TCP segment transmitted on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Segment {
    pub(super) seq: u64,
    pub(super) len: u64,
    pub(super) wire_bytes: u64,
}

/// An ACK sent from receiver to sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ack {
    pub(super) cum_ack: u64,
    /// Sequence range of the packet that triggered this ACK (for SACK / RACK).
    pub(super) sack_seq: u64,
    pub(super) sack_len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TimerKind {
    Rack,
    Tlp,
    Rto,
}

#[derive(Clone, Copy, Debug)]
struct SentPkt {
    seq: u64,
    len: u64,
    xmit_time: Time,
    sacked: bool,
    lost: bool,
    retrans: bool,
}

/// Per-connection TCP sender + receiver with optional TLS record framing.
pub(super) struct TcpConn {
    // Send buffer & sequence space.
    app_written: u64,
    snd_una: u64,
    snd_nxt: u64,
    /// Peer receive window cap (used by CDN edge backpressure).
    rwnd_limit: Option<u64>,

    // Congestion control.
    pub(super) cwnd: u64,
    pub(super) ssthresh: u64,
    in_recovery: bool,
    /// The loss is repaired once everything up to here has arrived.
    recover_seq: u64,
    // What was under way at the loss, and what arrived and went out since (RFC 9937).
    recover_flight: u64,
    prr_delivered: u64,
    prr_out: u64,
    /// The most that was under way in this round trip and the last one, and whether the window
    /// held anything back.
    used: [(u64, bool); 2],
    used_until: u64,
    slow_start_after_idle: bool,
    last_send_time: Time,

    // HyStart state.
    round_end: u64,
    round_start: Time,
    last_ack: Time,
    curr_round_min_rtt: Option<Time>,
    rtt_samples: u32,

    // CUBIC state (units: segments and seconds).
    w_max: f64,
    w_last_max: f64,
    epoch_start: Option<Time>,
    cubic_k: f64,
    origin_point: f64,
    w_est: f64,
    cwnd_cnt: f64,

    // RTT & RTO (RFC 6298).
    srtt: Option<Time>,
    rttvar: Time,
    min_rtt: Option<Time>,
    rto: Time,
    /// When the retransmission timer was started last (RFC 6298, section 5).
    rto_from: Time,

    // In-flight tracking & RACK-TLP (RFC 8985).
    in_flight: VecDeque<SentPkt>,
    inflight_bytes: u64,
    sacked_count: usize,
    lost_count: usize,
    rack_xmit_ts: Time,
    rack_end_seq: u64,
    tlp_sent: bool,
    timer: Option<(Time, TimerKind)>,
    timer_gen: u64,
    timer_emitted_gen: u64,

    // Receiver in-order reassembly.
    rcv_nxt: u64,
    ooo: BTreeMap<u64, u64>,

    // TLS record framing on the byte stream.
    use_tls: bool,
    tls_framed: u64,
    tls_pending: u64,
    tls_records: VecDeque<u64>,
    tls_delivered: u64,
}

impl TcpConn {
    pub(super) fn new(slow_start_after_idle: bool, use_tls: bool, now: Time) -> Self {
        Self {
            app_written: 0,
            snd_una: 0,
            snd_nxt: 0,
            rwnd_limit: None,
            cwnd: IW,
            ssthresh: u64::MAX,
            in_recovery: false,
            recover_seq: 0,
            recover_flight: 0,
            prr_delivered: 0,
            prr_out: 0,
            used: [(0, false); 2],
            used_until: 0,
            slow_start_after_idle,
            last_send_time: now,
            round_end: 0,
            round_start: now,
            last_ack: now,
            curr_round_min_rtt: None,
            rtt_samples: 0,
            w_max: 0.0,
            w_last_max: 0.0,
            epoch_start: None,
            cubic_k: 0.0,
            origin_point: 0.0,
            w_est: 0.0,
            cwnd_cnt: 0.0,
            srtt: None,
            rttvar: 0,
            min_rtt: None,
            rto: INIT_RTO,
            rto_from: now,
            in_flight: VecDeque::new(),
            inflight_bytes: 0,
            sacked_count: 0,
            lost_count: 0,
            rack_xmit_ts: 0,
            rack_end_seq: 0,
            tlp_sent: false,
            timer: None,
            timer_gen: 0,
            timer_emitted_gen: 0,
            rcv_nxt: 0,
            ooo: BTreeMap::new(),
            use_tls,
            tls_framed: 0,
            tls_pending: 0,
            tls_records: VecDeque::new(),
            tls_delivered: 0,
        }
    }

    pub(super) fn set_rwnd_limit(&mut self, limit: Option<u64>) {
        self.rwnd_limit = limit;
    }

    /// Bytes currently in the send buffer (unsent + unacknowledged).
    pub(super) fn buffered(&self) -> u64 {
        self.app_written - self.snd_una
    }

    /// Free room in the 4 MiB send buffer.
    pub(super) fn free_send_buf(&self) -> u64 {
        SEND_BUF.saturating_sub(self.buffered())
    }

    /// Queue `len` application bytes into the send buffer. If `flush` is true, close any
    /// partial TLS record so the receiver does not wait for future writes.
    pub(super) fn write(&mut self, len: u64, flush: bool) {
        self.app_written += len;
        if self.use_tls {
            self.tls_pending += len;
            loop {
                let rec = if self.tls_framed < TLS_SMALL_LIMIT {
                    TLS_SMALL_REC
                } else {
                    TLS_LARGE_REC
                };
                if self.tls_pending >= rec {
                    self.tls_framed += rec;
                    self.tls_pending -= rec;
                    self.tls_records.push_back(self.tls_framed);
                } else {
                    break;
                }
            }
            if flush && self.tls_pending > 0 {
                self.tls_framed += self.tls_pending;
                self.tls_pending = 0;
                self.tls_records.push_back(self.tls_framed);
            }
        }
    }

    /// Returns `(fire_time, epoch)` only if a new timer was armed since the last call.
    pub(super) fn take_timer(&mut self) -> Option<(Time, u64)> {
        let (t, _) = self.timer?;
        if self.timer_emitted_gen == self.timer_gen {
            return None;
        }
        self.timer_emitted_gen = self.timer_gen;
        Some((t, self.timer_gen))
    }

    /// The timer that is running, for tests that drive a connection by hand.
    pub(super) fn armed(&self) -> Option<(Time, u64)> {
        self.timer.map(|(t, _)| (t, self.timer_gen))
    }

    fn bytes_in_flight(&self) -> u64 {
        self.inflight_bytes
    }

    fn effective_cwnd(&self) -> u64 {
        let mut w = self.cwnd;
        if let Some(lim) = self.rwnd_limit {
            let unacked = self.snd_nxt - self.snd_una;
            let allowed_new = lim.saturating_sub(unacked);
            w = w.min(self.bytes_in_flight() + allowed_new);
        }
        w
    }

    /// Produce all segments that can be sent right now (retransmissions first, then new data).
    pub(super) fn send_ready(&mut self, now: Time, out: &mut Vec<Segment>) {
        if self.slow_start_after_idle
            && self.in_flight.is_empty()
            && self.snd_nxt < self.app_written
            && now.saturating_sub(self.last_send_time) > self.rto
        {
            let old = self.cwnd;
            self.ssthresh = self.ssthresh.max(old * 3 / 4);
            // Half of it goes for every timeout that passed (RFC 2861), not all at once.
            let idle = (now - self.last_send_time) / self.rto;
            self.cwnd = (old >> idle.min(20)).max(IW);
            self.round_end = 0;
            self.epoch_start = None;
        }

        if self.in_flight.is_empty() {
            self.rto_from = now;
        }

        // First retransmit any packets marked lost, respecting cwnd.
        if self.lost_count > 0 {
            for p in &mut self.in_flight {
                if p.lost && !p.sacked {
                    if self.inflight_bytes + p.len > self.cwnd {
                        break;
                    }
                    p.lost = false;
                    self.lost_count -= 1;
                    p.retrans = true;
                    p.xmit_time = now;
                    self.inflight_bytes += p.len;
                    self.last_send_time = now;
                    out.push(Segment {
                        seq: p.seq,
                        len: p.len,
                        wire_bytes: p.len + WIRE_OVERHEAD,
                    });
                    if self.lost_count == 0 {
                        break;
                    }
                }
            }
        }

        // Then send new data while cwnd and rwnd allow.
        while self.snd_nxt < self.app_written {
            let max_in_flight = self.effective_cwnd();
            if self.inflight_bytes >= max_in_flight {
                break;
            }
            let avail_win = max_in_flight - self.inflight_bytes;
            let remaining = self.app_written - self.snd_nxt;
            let len = remaining.min(MSS);
            // Avoid sending tiny silly-window fragments unless this is the end of buffered data.
            if len > avail_win {
                break;
            }
            let seq = self.snd_nxt;
            self.snd_nxt += len;
            self.inflight_bytes += len;
            self.last_send_time = now;
            self.in_flight.push_back(SentPkt {
                seq,
                len,
                xmit_time: now,
                sacked: false,
                lost: false,
                retrans: false,
            });
            out.push(Segment {
                seq,
                len,
                wire_bytes: len + WIRE_OVERHEAD,
            });
        }

        if self.in_recovery {
            self.prr_out += out.iter().map(|s| s.len).sum::<u64>();
        }
        if self.snd_una >= self.used_until {
            self.used = [(0, false), self.used[0]];
            self.used_until = self.snd_nxt;
        }
        let used = &mut self.used[0];
        used.0 = used.0.max(self.inflight_bytes);
        used.1 |= self.snd_nxt < self.app_written && self.inflight_bytes + MSS > self.cwnd;

        if !out.is_empty() {
            self.arm_timer(now);
        }
    }

    /// How much may go out while lost packets are repaired, now that `delivered` more bytes have
    /// arrived (RFC 9937, section 6). `good`: the oldest hole was filled and no new one appeared.
    fn repair(&mut self, delivered: u64, good: bool) {
        self.prr_delivered += delivered;
        let flight = self.inflight_bytes;
        let mut n = if flight > self.ssthresh {
            (self.prr_delivered * self.ssthresh)
                .div_ceil(self.recover_flight)
                .saturating_sub(self.prr_out)
        } else {
            let arrived = self.prr_delivered.saturating_sub(self.prr_out);
            (arrived.max(delivered) + if good { MSS } else { 0 }).min(self.ssthresh - flight)
        };
        if n == 0 && self.prr_out == 0 {
            n = MSS;
        }
        self.cwnd = flight + n;
    }

    /// Receiver processes an arriving segment. Returns the ACK to send back and the number of
    /// newly readable application bytes (respecting in-order delivery and TLS record framing).
    pub(super) fn on_segment(&mut self, seg: Segment) -> (Ack, u64) {
        let end = seg.seq + seg.len;
        if end > self.rcv_nxt {
            if seg.seq <= self.rcv_nxt {
                self.rcv_nxt = end;
                while let Some((&s, &e)) = self.ooo.first_key_value() {
                    if s <= self.rcv_nxt {
                        self.ooo.pop_first();
                        if e > self.rcv_nxt {
                            self.rcv_nxt = e;
                        }
                    } else {
                        break;
                    }
                }
            } else {
                self.ooo
                    .entry(seg.seq)
                    .and_modify(|e| *e = (*e).max(end))
                    .or_insert(end);
            }
        }

        let delivered = if self.use_tls {
            let before = self.tls_delivered;
            while let Some(&rec_end) = self.tls_records.front() {
                if self.rcv_nxt >= rec_end {
                    self.tls_records.pop_front();
                    self.tls_delivered = rec_end;
                } else {
                    break;
                }
            }
            self.tls_delivered - before
        } else {
            let before = self.tls_delivered;
            self.tls_delivered = self.rcv_nxt;
            self.tls_delivered - before
        };

        (
            Ack {
                cum_ack: self.rcv_nxt,
                sack_seq: seg.seq,
                sack_len: seg.len,
            },
            delivered,
        )
    }

    /// Sender processes an arriving ACK. Returns segments to send now.
    pub(super) fn on_ack(&mut self, now: Time, ack: Ack, out: &mut Vec<Segment>) {
        let mut newly_acked = 0u64;
        let mut rtt_sample: Option<Time> = None;
        let mut latest_xmit: Option<(Time, u64)> = None;

        // Cumulatively acknowledged packets.
        while let Some(front) = self.in_flight.front() {
            let pkt_end = front.seq + front.len;
            if pkt_end <= ack.cum_ack {
                let p = self.in_flight.pop_front().unwrap();
                if p.sacked {
                    self.sacked_count -= 1;
                } else {
                    newly_acked += p.len;
                    if p.lost {
                        self.lost_count -= 1;
                    } else {
                        self.inflight_bytes -= p.len;
                    }
                }
                if !p.retrans && p.seq == ack.sack_seq {
                    rtt_sample = Some(now.saturating_sub(p.xmit_time));
                }
                latest_xmit = Some(match latest_xmit {
                    Some((t, s)) if t > p.xmit_time || (t == p.xmit_time && s > pkt_end) => (t, s),
                    _ => (p.xmit_time, pkt_end),
                });
            } else {
                break;
            }
        }
        let advanced = ack.cum_ack > self.snd_una;
        if advanced {
            self.snd_una = ack.cum_ack;
            self.tlp_sent = false;
            self.rto_from = now;
        }

        // SACK for out-of-order packet (in_flight is sorted by seq).
        if ack.sack_len > 0
            && ack.sack_seq >= self.snd_una
            && let Ok(idx) = self
                .in_flight
                .binary_search_by_key(&ack.sack_seq, |p| p.seq)
        {
            let p = &mut self.in_flight[idx];
            if !p.sacked {
                p.sacked = true;
                self.sacked_count += 1;
                if p.lost {
                    p.lost = false;
                    self.lost_count -= 1;
                } else {
                    self.inflight_bytes -= p.len;
                }
                newly_acked += p.len;
            }
            if !p.retrans {
                rtt_sample = Some(now.saturating_sub(p.xmit_time));
            }
            let pkt_end = p.seq + p.len;
            latest_xmit = Some(match latest_xmit {
                Some((t, s)) if t > p.xmit_time || (t == p.xmit_time && s > pkt_end) => (t, s),
                _ => (p.xmit_time, pkt_end),
            });
        }

        if let Some(sample) = rtt_sample {
            self.update_rtt(sample);
            self.update_hystart(now, sample);
        }

        if let Some((xmit_ts, end_seq)) = latest_xmit
            && (xmit_ts > self.rack_xmit_ts
                || (xmit_ts == self.rack_xmit_ts && end_seq > self.rack_end_seq))
        {
            self.rack_xmit_ts = xmit_ts;
            self.rack_end_seq = end_seq;
        }

        // RACK loss detection (RFC 8985).
        let newly_lost = self.detect_rack_losses(now);
        if newly_lost {
            self.on_congestion(now);
        }
        if self.in_recovery && newly_acked > 0 {
            self.repair(newly_acked, advanced && !newly_lost);
        }

        // Exit recovery once recovery sequence is cumulatively acknowledged.
        if self.in_recovery && self.snd_una >= self.recover_seq {
            self.in_recovery = false;
            self.cwnd = self.ssthresh;
            self.epoch_start = None;
        }

        // Grow cwnd when not in recovery.
        if !self.in_recovery && newly_acked > 0 {
            self.grow_cwnd(now, newly_acked);
        }

        self.send_ready(now, out);
        self.arm_timer(now);
    }

    /// Handle a scheduled timer firing (if `epoch` matches current timer generation).
    pub(super) fn on_timer(&mut self, now: Time, epoch: u64, out: &mut Vec<Segment>) {
        let Some((fire_at, kind)) = self.timer else {
            return;
        };
        if epoch != self.timer_gen || self.in_flight.is_empty() {
            return;
        }
        // Lazy timer: if TLP/RTO deadline moved later due to new sends/ACKs, re-arm instead of firing.
        let actual_due = match kind {
            TimerKind::Rack => fire_at,
            TimerKind::Tlp => self.probe_due(self.srtt.unwrap_or(50 * MS)),
            TimerKind::Rto => self.rto_from + self.rto,
        };
        if actual_due > now {
            self.timer = Some((actual_due, kind));
            self.timer_gen += 1;
            return;
        }
        self.timer = None;
        if kind != TimerKind::Rack {
            // The answer to a probe or a packet sent again has to have time to come.
            self.rto_from = now;
        }
        match kind {
            TimerKind::Rack => {
                if self.detect_rack_losses(now) {
                    self.on_congestion(now);
                    if self.in_recovery {
                        self.repair(0, false);
                    }
                }
                self.send_ready(now, out);
            }
            TimerKind::Tlp => {
                self.tlp_sent = true;
                // RFC 8985: send a new packet if available and cwnd allows, else retransmit last unacked.
                let before = out.len();
                if self.snd_nxt < self.app_written {
                    self.send_ready(now, out);
                }
                if out.len() == before
                    && let Some(p) = self.in_flight.iter_mut().rev().find(|p| !p.sacked)
                {
                    if p.lost {
                        p.lost = false;
                        self.lost_count -= 1;
                        self.inflight_bytes += p.len;
                    }
                    p.retrans = true;
                    p.xmit_time = now;
                    self.last_send_time = now;
                    out.push(Segment {
                        seq: p.seq,
                        len: p.len,
                        wire_bytes: p.len + WIRE_OVERHEAD,
                    });
                }
            }
            TimerKind::Rto => {
                self.rto = (self.rto * 2).min(MAX_RTO);
                // A loss that has cost speed already costs no more (RFC 5681, section 3.1).
                if self.snd_una >= self.recover_seq {
                    let cwnd_segs = self.cwnd as f64 / MSS as f64;
                    self.w_last_max = cwnd_segs;
                    self.w_max = cwnd_segs;
                    self.ssthresh = ((self.cwnd as f64 * CUBIC_BETA) as u64).max(2 * MSS);
                }
                self.recover_seq = self.snd_nxt;
                self.cwnd = MSS;
                self.in_recovery = false;
                self.epoch_start = None;
                self.tlp_sent = false;
                for p in &mut self.in_flight {
                    if !p.sacked && !p.lost {
                        p.lost = true;
                        self.lost_count += 1;
                        self.inflight_bytes -= p.len;
                    }
                }
                self.send_ready(now, out);
            }
        }
        self.arm_timer(now);
    }

    fn update_rtt(&mut self, sample: Time) {
        let sample = sample.max(1);
        self.min_rtt = Some(self.min_rtt.map_or(sample, |m| m.min(sample)));
        match self.srtt {
            None => {
                self.srtt = Some(sample);
                self.rttvar = sample / 2;
            }
            Some(srtt) => {
                let diff = srtt.abs_diff(sample);
                self.rttvar = (3 * self.rttvar + diff) / 4;
                self.srtt = Some((7 * srtt + sample) / 8);
            }
        }
        let srtt = self.srtt.unwrap();
        // Linux adds at least 200 ms to the round trip.
        self.rto = (srtt + (4 * self.rttvar).max(MIN_RTO)).min(MAX_RTO);
    }

    /// Slow start ends when the answers of one round trip keep coming for half of it (the way is
    /// half full), or when they come later than before.
    fn update_hystart(&mut self, now: Time, sample: Time) {
        if self.cwnd >= self.ssthresh {
            return;
        }
        if self.snd_una > self.round_end {
            self.round_end = self.snd_nxt;
            (self.round_start, self.last_ack) = (now, now);
            self.curr_round_min_rtt = None;
            self.rtt_samples = 0;
        }
        let least = self.min_rtt.unwrap_or(sample);
        let mut found = false;
        if now - self.last_ack <= HYSTART_ACK_GAP {
            self.last_ack = now;
            found = now - self.round_start > least / 2;
        }
        if self.rtt_samples < HYSTART_MIN_SAMPLES {
            self.rtt_samples += 1;
            self.curr_round_min_rtt =
                Some(self.curr_round_min_rtt.map_or(sample, |m| m.min(sample)));
        } else {
            let later = (least / 8).clamp(HYSTART_MIN_THRESH, HYSTART_MAX_THRESH);
            found |= self.curr_round_min_rtt.is_some_and(|m| m > least + later);
        }
        if found && self.cwnd >= HYSTART_LOW_WINDOW {
            self.ssthresh = self.cwnd;
        }
    }

    fn reo_wnd(&self) -> Time {
        self.min_rtt.or(self.srtt).unwrap_or(50 * MS) / 4
    }

    fn detect_rack_losses(&mut self, now: Time) -> bool {
        if self.sacked_count == 0 {
            return false;
        }
        let Some(srtt) = self.srtt else {
            return false;
        };
        let reo = self.reo_wnd();
        let mut any_new = false;
        for p in &mut self.in_flight {
            if p.sacked || p.lost {
                continue;
            }
            let sent_before_rack = p.xmit_time < self.rack_xmit_ts
                || (p.xmit_time == self.rack_xmit_ts && p.seq + p.len <= self.rack_end_seq);
            if sent_before_rack
                && (self.rack_xmit_ts >= p.xmit_time + reo || now >= p.xmit_time + srtt + reo)
            {
                p.lost = true;
                self.lost_count += 1;
                self.inflight_bytes -= p.len;
                any_new = true;
            }
        }
        any_new
    }

    fn on_congestion(&mut self, _now: Time) {
        if self.snd_una < self.recover_seq {
            return;
        }
        self.in_recovery = true;
        self.recover_seq = self.snd_nxt;
        self.recover_flight = self.snd_nxt - self.snd_una;
        (self.prr_delivered, self.prr_out) = (0, 0);
        let cwnd_segs = self.cwnd as f64 / MSS as f64;
        // RFC 9438 fast convergence.
        if cwnd_segs < self.w_last_max {
            self.w_last_max = cwnd_segs;
            self.w_max = cwnd_segs * (1.0 + CUBIC_BETA) / 2.0;
        } else {
            self.w_last_max = cwnd_segs;
            self.w_max = cwnd_segs;
        }
        self.ssthresh = ((self.cwnd as f64 * CUBIC_BETA) as u64).max(2 * MSS);
        self.cwnd = self.ssthresh;
        self.epoch_start = None;
        self.cwnd_cnt = 0.0;
    }

    fn grow_cwnd(&mut self, now: Time, newly_acked: u64) {
        // A window that was not in use says nothing about the line (RFC 7661).
        let [a, b] = self.used;
        let slow_start = self.cwnd < self.ssthresh;
        if slow_start && self.cwnd >= 2 * a.0.max(b.0) || !slow_start && !(a.1 || b.1) {
            return;
        }
        if slow_start {
            let inc = newly_acked.min(2 * MSS);
            self.cwnd += inc;
            return;
        }
        // CUBIC congestion avoidance (RFC 9438).
        let cwnd_segs = (self.cwnd as f64 / MSS as f64).max(1.0);
        let epoch = match self.epoch_start {
            Some(t) => t,
            None => {
                self.epoch_start = Some(now);
                if cwnd_segs < self.w_max {
                    self.cubic_k = ((self.w_max - cwnd_segs) / CUBIC_C).cbrt();
                    self.origin_point = self.w_max;
                } else {
                    self.cubic_k = 0.0;
                    self.origin_point = cwnd_segs;
                }
                self.w_est = cwnd_segs;
                self.cwnd_cnt = 0.0;
                now
            }
        };
        let t = now.saturating_sub(epoch) as f64 / 1e9;
        let rtt = self.min_rtt.or(self.srtt).unwrap_or(50 * MS) as f64 / 1e9;
        let acked_segs = newly_acked as f64 / MSS as f64;
        self.w_est += CUBIC_ALPHA_AIMD * acked_segs / cwnd_segs;
        let dt = t + rtt - self.cubic_k;
        let w_cubic = CUBIC_C * dt * dt * dt + self.origin_point;
        let inc = if self.w_est > w_cubic {
            // RFC 9438 Section 4.3: Reno-friendly region tracks W_est directly.
            (self.w_est - cwnd_segs).max(0.0).min(0.5 * acked_segs)
        } else if w_cubic > cwnd_segs {
            ((w_cubic - cwnd_segs) / cwnd_segs).min(0.5) * acked_segs
        } else {
            acked_segs / (100.0 * cwnd_segs)
        };
        // Until the first loss, Linux adds 5 % per round trip (measured).
        let least = if self.w_last_max == 0.0 { 0.05 } else { 0.0 };
        self.cwnd_cnt += inc.max(least * acked_segs);
        while self.cwnd_cnt >= 1.0 {
            self.cwnd += MSS;
            self.cwnd_cnt -= 1.0;
        }
    }

    /// When a probe goes out for a tail that nobody confirmed (RFC 8985, section 7.2).
    fn probe_due(&self, srtt: Time) -> Time {
        let mut pto = (2 * srtt).max(10 * MS);
        if self.in_flight.len() == 1 {
            pto += 2 * MS;
        }
        (self.last_send_time.max(self.rto_from) + pto).min(self.rto_from + self.rto)
    }

    fn arm_timer(&mut self, now: Time) {
        if self.in_flight.is_empty() {
            if self.timer.is_some() {
                self.timer = None;
                self.timer_gen += 1;
            }
            return;
        }

        // Check if RACK needs a reorder timer for an earlier unsacked packet.
        let mut rack_due: Option<Time> = None;
        if self.sacked_count > 0
            && let Some(srtt) = self.srtt
        {
            let reo = self.reo_wnd();
            for p in &self.in_flight {
                if !p.sacked && !p.lost {
                    let sent_before = p.xmit_time < self.rack_xmit_ts
                        || (p.xmit_time == self.rack_xmit_ts && p.seq + p.len <= self.rack_end_seq);
                    if sent_before {
                        let due = p.xmit_time + srtt + reo;
                        rack_due = Some(rack_due.map_or(due, |d| d.min(due)));
                    }
                }
            }
        }

        let desired = if let Some(due) = rack_due {
            (due.max(now + 1), TimerKind::Rack)
        } else if !self.tlp_sent
            && self.sacked_count == 0
            && self.snd_una >= self.recover_seq
            && let Some(srtt) = self.srtt
        {
            (self.probe_due(srtt).max(now + 1), TimerKind::Tlp)
        } else {
            ((self.rto_from + self.rto).max(now + 1), TimerKind::Rto)
        };

        // Keep an existing TLP/RTO timer if it has the same kind and is <= desired (lazy re-arm).
        if let Some((cur_at, cur_kind)) = self.timer
            && cur_kind == desired.1
            && cur_kind != TimerKind::Rack
            && cur_at <= desired.0
        {
            return;
        }
        if self.timer != Some(desired) {
            self.timer = Some(desired);
            self.timer_gen += 1;
        }
    }
}
