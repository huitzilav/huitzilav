// SPDX-License-Identifier: MPL-2.0
//! PKS-D07. One lock orders network interrupts, cancellation and seek handoff.
use crate::{link::Network, queue::Queue, tracks::Media, types::*, worker};
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
};

use crate::api::{Backend, Source};
pub struct Shared {
    pub network: Network,
    pub config: Config,
    pub limit: u64,
    inner: Mutex<Inner>,
    pub changed: Condvar,
}
#[derive(Default)]
pub struct Inner {
    pub open: Option<Result<Info, i32>>,
    pub window: Window,
    pub tracks: Vec<Media>,
    pub queue: Queue,
    pub phase: u32,
    pub status: i32,
    pub error: i64,
    pub seek: Option<(i64, u64)>,
    pub paused: bool,
    pub answer: Option<Result<i64, i32>>,
    pub cancelled: bool,
    /// Packets cut or rewritten and times made up so far (PKS-D31).
    pub repairs: (u64, u64),
    stopped: bool,
    interrupted: bool,
    side: Vec<u8>,
}
impl Inner {
    fn active(&self) -> Result<(), i32> {
        if self.cancelled {
            Err(CANCELLED)
        } else {
            Ok(())
        }
    }
    fn ready(&self) -> Result<(), i32> {
        self.active()?;
        self.open.filter(Result::is_ok).map(|_| ()).ok_or(ARG)
    }
    pub fn finish(&mut self, status: i32) {
        self.status = status;
        self.phase = FINISHED;
    }
}
impl Source {
    pub fn spawn(network: Network, config: Config) -> Result<Arc<Self>, i32> {
        if config.start_us < 0 || config.flags & !(LIVE | SEPARATE_AUDIO) != 0 {
            return Err(ARG);
        }
        let shared = Arc::new(Shared {
            network,
            config,
            limit: if config.queue_bytes == 0 {
                16 << 20
            } else {
                config.queue_bytes
            },
            inner: Mutex::new(Inner {
                phase: WORKING,
                ..Default::default()
            }),
            changed: Condvar::new(),
        });
        let worker = shared.clone();
        thread::Builder::new()
            .spawn(move || worker.run())
            .map_err(|_| NOMEM)?;
        Ok(Arc::new(Self(shared)))
    }
}
impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub fn wait<'a>(&self, g: MutexGuard<'a, Inner>) -> MutexGuard<'a, Inner> {
        self.changed.wait(g).unwrap_or_else(|p| p.into_inner())
    }
    fn run(&self) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker::run(self)))
            .unwrap_or(Err(INTERNAL));
        let mut g = self.lock();
        g.stopped = true;
        if !g.cancelled {
            let code = result.err().unwrap_or(INTERNAL);
            g.finish(code);
            g.open.get_or_insert(Err(code));
            g.answer = Some(Err(code));
        }
        self.changed.notify_all();
        drop(g);
        self.network.released()
    }
}
impl Backend for Shared {
    fn cancel(&self) {
        let mut g = self.lock();
        if !g.cancelled {
            g.cancelled = true;
            g.finish(CANCELLED);
            if !g.stopped {
                self.network.interrupt(true)
            }
            let old = std::mem::take(&mut g.queue);
            self.changed.notify_all();
            drop(g);
            drop(old)
        }
    }
    fn interrupt_read(&self, on: bool) {
        self.lock().interrupted = on;
        self.changed.notify_all()
    }
    fn state(&self) -> State {
        let g = self.lock();
        State {
            phase: g.phase,
            status: g.status,
            net_error: g.error,
            queued_bytes: g.queue.bytes,
            queued_us: g.queue.duration(),
            packets_sanitized: g.repairs.0,
            pts_repaired: g.repairs.1,
            ..State::new()
        }
    }
    fn wait_open(&self) -> Result<Info, i32> {
        let mut g = self.lock();
        loop {
            g.active()?;
            if let Some(answer) = g.open {
                return answer;
            }
            g = self.wait(g)
        }
    }
    fn window(&self) -> Result<Window, i32> {
        let g = self.lock();
        g.ready()?;
        Ok(g.window)
    }
    fn track(&self, index: u32) -> Result<Track, i32> {
        let g = self.lock();
        g.ready()?;
        Ok(g.tracks.get(index as usize).ok_or(ARG)?.descriptor())
    }
    fn read(&self) -> Result<Packet, i32> {
        let mut guard = self.lock();
        loop {
            let g = &mut *guard;
            g.ready()?;
            if g.interrupted {
                return Err(INTERRUPTED);
            }
            if let Some(item) = g.queue.pop(&mut g.side) {
                if g.phase == FULL && g.queue.bytes <= self.limit - self.limit.div_ceil(4) {
                    self.changed.notify_all()
                }
                return item;
            }
            if g.status != OK {
                return Err(g.status);
            }
            guard = self.wait(guard)
        }
    }
    fn seek(&self, target: i64, tolerance: u64) -> Result<i64, i32> {
        let mut g = self.lock();
        g.ready()?;
        if g.stopped {
            return Err(INTERNAL);
        }
        g.seek = Some((target, tolerance));
        g.answer = None;
        g.side.clear();
        self.network.interrupt(true);
        self.changed.notify_all();
        loop {
            g.active()?;
            if g.paused {
                self.network.interrupt(false);
                g.paused = false;
                self.changed.notify_all();
            }
            if let Some(r) = g.answer.take() {
                return r;
            }
            g = self.wait(g)
        }
    }
}
