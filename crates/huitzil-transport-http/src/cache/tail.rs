// SPDX-License-Identifier: MPL-2.0
//! HTTP-D46: one speculative suffix in place of the HTTP-D43 spare.
use super::*;
use std::sync::mpsc::{Sender, channel};

pub(crate) struct Pending {
    worker: JoinHandle<()>,
    tx: Sender<Tail>,
    generation: u64,
}

struct Tail {
    state: Arc<(Mutex<CacheState>, Condvar)>,
    validator: Arc<Validator>,
    total: u64,
    start: u64,
    abort: Arc<AtomicBool>,
}

pub(crate) fn prepare(
    agent: ureq::Agent,
    cfg: HttpConfig,
    stats: Arc<StatsInner>,
    cancel: Arc<CancelInner>,
    interrupt: Arc<InterruptInner>,
    generation: u64,
) -> Option<(crate::probe::Guard, Pending)> {
    let (tx, rx) = channel::<Tail>();
    let (start, sent) = channel();
    let worker = thread::Builder::new()
        .name("hz-http-tail".into())
        .spawn(move || {
            let stopped = || {
                cancel.is_cancelled()
                    || interrupt.generation() != generation
                    || interrupt.is_interrupted()
            };
            // As with the spare, no retry or independent auth refresh.
            let resp = (sent.recv().is_ok() && !stopped()).then(|| {
                stats.requests.fetch_add(1, Ordering::Relaxed);
                crate::redirect::get(
                    &agent,
                    &cfg,
                    Some(&format!("bytes=-{}", cfg.open_tail_bytes)),
                    None,
                    &cancel,
                    stopped,
                    false,
                )
                .map(|(resp, _, _)| resp)
            });
            // Even a failed request must rendezvous to release late joiners.
            let Ok(tail) = rx.recv() else { return };
            let mut received = 0;
            let body = resp
                .and_then(Result::ok)
                .and_then(|r| tail.read(r, &stats, stopped, &mut received));
            if interrupt.generation() != generation {
                stats
                    .interrupted_bytes
                    .fetch_add(received, Ordering::Relaxed);
            }
            tail.finish(body, &cfg, &stats, stopped());
        })
        .ok()?;
    Some((
        crate::probe::on_sent(start),
        Pending {
            worker,
            tx,
            generation,
        },
    ))
}

// Only the suffix needs a replay list. Ordinary flights already have a
// retry policy and report errors to the reader.
pub(super) struct Flight {
    pieces: std::ops::Range<u64>,
    interrupt: Arc<InterruptInner>,
    generation: u64,
    abort: Arc<AtomicBool>,
    joined: std::collections::BTreeMap<u64, (Priority, bool)>,
}

impl Flight {
    pub(super) fn join(&mut self, idx: u64, prio: Priority, pin: bool) {
        if self.pieces.contains(&idx) {
            let (priority, pinned) = self.joined.entry(idx).or_insert((prio, pin));
            if (prio as usize) < *priority as usize {
                *priority = prio;
            }
            *pinned |= pin;
            // A demand for the footer should still retry the whole pinned
            // window in one request, just as an ordinary IndexAt would.
            if *pinned {
                *priority = Priority::High;
            }
        }
    }

    fn replay(self, st: &mut CacheState) {
        let mut pending = self.joined.into_iter().peekable();
        while let Some((first, (prio, pin))) = pending.next() {
            let mut last = first;
            while pending.next_if_eq(&(last + 1, (prio, pin))).is_some() {
                last += 1;
            }
            st.enqueue_range(first, last, prio, pin);
        }
    }
}

impl CacheState {
    pub(super) fn expire_tail(&mut self) {
        if self
            .tail
            .as_ref()
            .is_some_and(|t| t.interrupt.generation() != t.generation)
        {
            self.discard_tail();
        }
    }

    pub(super) fn discard_tail(&mut self) {
        if let Some(tail) = self.tail.take() {
            tail.abort.store(true, Ordering::Release);
            for idx in tail.pieces {
                self.in_flight.remove(&idx);
            }
        }
    }
}

impl BlockCache {
    pub(crate) fn attach_tail(
        &self,
        pending: Pending,
        validator: Arc<Validator>,
        total: u64,
        probe: u32,
    ) {
        let Pending {
            worker,
            tx,
            generation,
        } = pending;
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        st.tail_worker = Some(worker);
        let start = total.saturating_sub(u64::from(self.cfg.open_tail_bytes));
        let granule = self.cfg.granule();
        let pieces = start.div_ceil(granule)..total.div_ceil(granule);
        if start < u64::from(probe) || pieces.is_empty() {
            return;
        }
        let abort = Arc::new(AtomicBool::new(false));
        // Holding the lock through registration prevents a fast response from
        // publishing before the flight exists. A failed spawn owns no pieces.
        if tx
            .send(Tail {
                state: self.state.clone(),
                validator,
                total,
                start,
                abort: abort.clone(),
            })
            .is_err()
        {
            return;
        }
        st.tail = Some(Flight {
            pieces: pieces.clone(),
            interrupt: self.interrupter.clone(),
            generation,
            abort: abort.clone(),
            joined: Default::default(),
        });
        for idx in pieces {
            st.in_flight.insert(
                idx,
                InFlightEntry {
                    hints: Default::default(),
                    urgent: true,
                    pin: true,
                    speculative: false,
                    span: true,
                    abort: abort.clone(),
                },
            );
        }
    }
}

impl Tail {
    fn read(
        &self,
        resp: ureq::http::Response<ureq::Body>,
        stats: &StatsInner,
        stopped: impl Fn() -> bool,
        received: &mut u64,
    ) -> Option<Vec<u8>> {
        let headers = resp.headers();
        let range = parse_content_range(headers.get("content-range")?.to_str().ok()?)?;
        if resp.status() != 206
            || range != (self.start, self.total - 1, Some(self.total))
            || !self.validator.matches_range_response(206, headers)
        {
            return None;
        }
        // No If-Range was available at dispatch. Validate the whole suffix
        // before publishing even the first piece, including exact EOF.
        let len = (self.total - self.start) as usize;
        let mut body = vec![0; len + 1];
        let mut reader = resp.into_body().into_reader();
        let mut pos = 0;
        while !stopped() && !self.abort.load(Ordering::Acquire) && pos <= len {
            let n = stats.download(|| reader.read(&mut body[pos..])).ok()?;
            if n == 0 {
                body.truncate(pos);
                return (pos == len).then_some(body);
            }
            stats.bytes_received.fetch_add(n as u64, Ordering::Relaxed);
            *received += n as u64;
            pos += n;
        }
        None
    }

    fn finish(self, body: Option<Vec<u8>>, cfg: &HttpConfig, stats: &StatsInner, stopped: bool) {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        // A rearmed reader may already own these pieces after an interrupt.
        let Some(flight) = st.tail.take() else { return };
        for idx in flight.pieces.clone() {
            st.in_flight.remove(&idx);
        }
        if !st.shutdown && !stopped && flight.interrupt.generation() == flight.generation {
            if let Some(bytes) = body {
                let granule = cfg.granule();
                let slots = cfg.slots();
                for idx in flight.pieces {
                    let offset = (idx * granule - self.start) as usize;
                    let end = (offset + granule as usize).min(bytes.len());
                    st.insert_pinned(idx, Arc::from(&bytes[offset..end]), slots, stats);
                }
            } else {
                flight.replay(&mut st);
            }
        }
        cv.notify_all();
    }
}
