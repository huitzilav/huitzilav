// SPDX-License-Identifier: MPL-2.0
//! PKS-D09 to D12. Only this thread enters the engine.
use crate::{
    engine::Engine,
    net::Bridge,
    source::{Inner, Shared},
    tracks,
    types::*,
    waiting::{Budget, TIMING},
};
use huitzil::ffi::{HUITZIL_HLS_ENDED, HlsInfo};
use std::{ffi::CStr, time::Instant};

fn snapshot(s: &Shared, engine: &Engine) -> Result<HlsInfo, i32> {
    let mut i = engine.info()?;
    let w = engine.window()?;
    let mut g = s.lock();
    g.window = Window {
        flags: w.flags,
        oldest_us: w.oldest_us,
        newest_us: w.newest_us,
        live_us: w.live_us,
        ..Window::new()
    };
    g.repairs = (i.packets_sanitized.into(), i.pts_repaired.into());
    drop(g);
    if s.config.flags & LIVE == 0 && w.dropped != 0 {
        return Err(UNSUPPORTED);
    }
    // PKS-D26. Count everything listed since opening, including evicted segments.
    i.segment_count = i.segment_count.saturating_add(w.dropped);
    Ok(i)
}
fn ended(i: HlsInfo) -> bool {
    i.flags & HUITZIL_HLS_ENDED != 0
}
fn open<'a>(s: &Shared, b: &'a Bridge, uri: &CStr, budget: &mut Budget) -> Result<Engine<'a>, i32> {
    loop {
        let start = Instant::now();
        b.positioning();
        let result = Engine::open(b, uri, s.config);
        b.discard();
        let info = match &result {
            Ok(e) => snapshot(s, e)?,
            Err(_) => HlsInfo::default(),
        };
        budget.observe(b, start, info)?;
        match result {
            Err(NOT_LISTED) => budget.pause(s, info)?,
            other => return other,
        }
    }
}
struct Playback<'a> {
    s: &'a Shared,
    b: &'a Bridge<'a>,
    engine: Engine<'a>,
    budget: Budget,
    landing: Option<i64>,
    seen: bool,
    damage: u32,
}
impl Playback<'_> {
    fn edge(&self, i: HlsInfo) -> i64 {
        if self.s.config.flags & LIVE != 0 {
            self.s.lock().window.newest_us
        } else {
            // PKS-D24. Observed packet times may differ from the EXTINF sum.
            i.start_us.saturating_add(i.listed_us)
        }
    }
    fn position(&mut self, mut target: i64, tol: u64, opening: bool) -> Result<i64, i32> {
        let mut clamped = false;
        loop {
            let i = self.engine.info()?;
            if opening && ended(i) && target >= self.edge(i) {
                target = self.edge(i).saturating_sub(1);
                clamped = true
            }
            let start = Instant::now();
            self.b.positioning();
            let result = self.engine.seek(target, tol);
            self.b.discard();
            let i = snapshot(self.s, &self.engine)?;
            self.budget.observe(self.b, start, i)?;
            if result != Err(NOT_LISTED) {
                return result;
            }
            let edge = self.edge(i);
            let outside = target >= edge;
            if outside && !opening {
                return Err(NOT_LISTED);
            }
            if !outside {
                self.s.lock().queue = Default::default()
            }
            match self.budget.pause(self.s, i) {
                Err(STALLED) if opening && outside && !clamped => {
                    target = edge.saturating_sub(1);
                    clamped = true
                }
                other => other?,
            }
        }
    }
    fn command(&mut self, target: i64, tol: u64) {
        self.b.error.set(0);
        let result = self.position(target, tol, false);
        let mut g = self.s.lock();
        if g.cancelled {
            return;
        }
        if result != Err(NOT_LISTED) {
            g.queue = Default::default();
            self.seen = false;
            self.damage = 0;
            self.landing = result.ok();
            g.error = 0;
            match result {
                Ok(_) => {
                    g.status = OK;
                    g.phase = WORKING
                }
                Err(code) => {
                    g.finish(code);
                    g.error = if code == NETWORK {
                        self.b.error.get()
                    } else {
                        0
                    }
                }
            }
        }
        g.answer = Some(result);
        self.s.changed.notify_all()
    }
    fn publish(&self, g: &mut Inner, i: HlsInfo) {
        if g.open.is_some() {
            return;
        }
        if g.status == OK && g.queue.bytes < self.s.limit {
            // PKS-D10. Held audio may all precede the landing.
            if self.landing.is_none() {
                return;
            }
            let all = (0..g.tracks.len()).all(|n| g.queue.first(n as _).is_some());
            if !all && g.queue.duration() < TIMING.opening {
                return;
            }
        }
        if !self.seen || self.landing.is_none() {
            let code = if g.status == OK {
                UNSUPPORTED
            } else {
                g.status
            };
            g.finish(code);
            g.open = Some(Err(code));
            g.queue = Default::default();
            return;
        }
        for (n, t) in g.tracks.iter_mut().enumerate() {
            t.set_start(g.queue.first(n as _).unwrap_or(i64::MIN))
        }
        let landed_us = self.landing.unwrap();
        g.open = Some(Ok(Info {
            container: 1,
            zero_us: i64::MIN,
            track_count: g.tracks.len() as _,
            landed_us,
            list_position_us: landed_us.saturating_sub(i.start_us),
            duration_us: if ended(i) { i.listed_us } else { i64::MIN },
            open_playlist_ms: i.open_playlist_ms,
            open_init_ms: i.open_init_ms,
            open_first_byte_ms: i.open_first_byte_ms,
            open_first_packet_ms: i.open_first_packet_ms,
            ..Info::new()
        }));
    }
    fn load(&mut self) -> Result<(), i32> {
        let start = Instant::now();
        let result = self.engine.read();
        let i = snapshot(self.s, &self.engine)?;
        self.budget.observe(self.b, start, i)?;
        if matches!(result, Err(NOT_LISTED)) {
            match self.budget.pause(self.s, i) {
                Ok(()) => return Ok(()),
                Err(CANCELLED) => return Err(CANCELLED),
                Err(_) => {}
            }
        }
        let mut g = self.s.lock();
        if g.cancelled {
            return Err(CANCELLED);
        }
        let (was_empty, was_opening) = (g.queue.is_empty(), g.open.is_none());
        match result {
            Ok(payload) => {
                self.damage = 0;
                let entry = tracks::entry(&g.tracks, payload)?;
                if entry.video && self.landing.is_none() {
                    if entry.payload.packet.flags & 1 == 0 {
                        return Ok(());
                    }
                    self.landing = Some(entry.start);
                    g.queue.land(entry.start)
                }
                if self.landing.is_some_and(|l| entry.early(l)) {
                    return Ok(());
                }
                self.seen |= self.landing.is_some();
                g.queue.push(Some(entry))
            }
            Err(CANCELLED) if g.seek.is_some() => return Ok(()),
            Err(DATA) => {
                self.damage += 1;
                if self.damage >= 100 {
                    g.finish(DATA)
                } else {
                    g.queue.push(None)
                }
            }
            Err(END) => g.finish(if self.seen { END } else { EMPTY }),
            Err(NOT_LISTED) => g.finish(STALLED),
            Err(code) => {
                g.finish(code);
                g.error = if code == NETWORK {
                    self.b.error.get()
                } else {
                    0
                }
            }
        }
        self.publish(&mut g, i);
        // PKS-D35. A read waits while the queue is empty, wait_open until the tracks are known.
        if was_empty || (was_opening && g.open.is_some()) || g.status != OK {
            self.s.changed.notify_all();
        }
        Ok(())
    }
    // PKS-D28. A refresh preserves the queue, even on failure. The engine
    // reports a restart only once, so publish that result before reading again.
    fn refresh(&mut self) -> Result<(), i32> {
        let start = Instant::now();
        // The next one is due an interval later, even if this one sends no request.
        self.b.last_list.set(start);
        let result = self.engine.refresh();
        self.b.error.set(0);
        let i = snapshot(self.s, &self.engine)?;
        self.budget.observe(self.b, start, i)?;
        if result == Err(NOT_CONTINUATION) {
            let mut g = self.s.lock();
            if !g.cancelled {
                g.finish(NOT_CONTINUATION);
                self.s.changed.notify_all();
            }
        }
        Ok(())
    }
    fn play(&mut self) -> Result<(), i32> {
        loop {
            let mut g = self.s.lock();
            loop {
                if g.cancelled {
                    return Ok(());
                }
                if let Some((t, tol)) = g.seek.take() {
                    // Only the seeking thread may clear the interrupt, after the old call returns.
                    g.paused = true;
                    self.s.changed.notify_all();
                    while g.paused && !g.cancelled {
                        g = self.s.wait(g)
                    }
                    if g.cancelled {
                        return Ok(());
                    }
                    drop(g);
                    self.command(t, tol);
                    break;
                }
                if g.status == OK {
                    if g.queue.bytes >= self.s.limit {
                        g.phase = FULL
                    }
                    if g.phase != FULL || g.queue.bytes <= self.s.limit - self.s.limit.div_ceil(4) {
                        g.phase = WORKING;
                        drop(g);
                        self.load()?;
                        break;
                    }
                }
                if self.s.config.flags & LIVE == 0
                    || g.window.flags & ENDED != 0
                    || !(g.phase == FULL || g.status == BEHIND_WINDOW)
                {
                    g = self.s.wait(g);
                    continue;
                }
                let delay = self
                    .budget
                    .interval
                    .saturating_sub(self.b.last_list.get().elapsed());
                if delay.is_zero() {
                    drop(g);
                    self.refresh()?;
                    break;
                }
                g = self
                    .s
                    .changed
                    .wait_timeout(g, delay)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
        }
    }
}
pub fn run(s: &Shared, uri: &CStr) -> Result<(), i32> {
    let b = Bridge::new(&s.host);
    let result = (|| {
        let mut budget = Budget::default();
        let mut engine = open(s, &b, uri, &mut budget)?;
        let tracks = match tracks::discover(&engine) {
            // A table-only TS can describe a track without any decoder setup.
            Err(UNSUPPORTED) if ended(engine.info()?) => {
                return Err(match engine.read() {
                    Err(END | EMPTY) => EMPTY,
                    Err(code) => code,
                    Ok(_) => UNSUPPORTED,
                });
            }
            result => result?,
        };
        s.lock().tracks = tracks;
        let mut p = Playback {
            s,
            b: &b,
            engine,
            budget,
            landing: None,
            seen: false,
            damage: 0,
        };
        if s.config.start_us > 0 {
            let target = p.engine.info()?.start_us.saturating_add(s.config.start_us);
            p.landing = Some(p.position(target, s.config.tolerance_us, true)?);
        }
        p.play()
    })();
    if result == Err(NETWORK) {
        s.lock().error = b.error.get()
    }
    result
}
