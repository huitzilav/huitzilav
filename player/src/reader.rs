// SPDX-License-Identifier: MPL-2.0
use crate::{Failure, Options, Result, Session, input, playback::PREROLL};
use huitzil_audio::Codecs;
use huitzil_audio_adapters::Ruaac;
use huitzil_core::{Packet, Track, TrackKind};
use std::collections::VecDeque;

pub fn codecs() -> Codecs {
    let codecs = Codecs::builtin().fall_back(Ruaac);
    #[cfg(feature = "fdk-aac")]
    let codecs = codecs.fall_back(huitzil_audio_adapters::FdkAac);
    codecs
}

pub fn seconds(track: &Track, ticks: i64) -> f64 {
    let base = track.time_base;
    ticks as f64 * f64::from(base.num) / f64::from(base.den.max(1))
}

#[derive(Default)]
pub struct Queue {
    packets: VecDeque<(Packet, usize, f64)>,
    bytes: usize,
    duration: f64,
}

impl Queue {
    pub fn pop(&mut self) -> Option<Packet> {
        let (packet, size, time) = self.packets.pop_front()?;
        self.bytes -= size;
        self.duration = if self.packets.is_empty() {
            0.
        } else {
            (self.duration - time).max(0.)
        };
        Some(packet)
    }
}

pub fn select(tracks: &[Track], requested: Option<u32>) -> Result<Track> {
    let codecs = codecs();
    let candidates = tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio && requested.is_none_or(|id| id == t.id));
    let first = candidates.clone().next().map(|t| t.codec.codec);
    candidates
        .filter(|t| codecs.open(t).is_ok())
        .min_by_key(|t| !t.default)
        .cloned()
        .ok_or(Failure::Unsupported(first))
}

pub fn run(session: &Session, options: &Options) -> Result<()> {
    let mut input = input::open(options, session.interrupt.clone())?;
    let mut track = select(input.tracks(), options.track)?;
    let origin = input.origin();
    let mut s = session.state.lock().unwrap();
    s.origin = origin;
    s.tracks = input
        .tracks()
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .cloned()
        .collect();
    s.track = Some(track.clone());
    session.changed.notify_all();
    let mut generation = 0;
    loop {
        while s.eof && s.done.is_none() {
            s = session.changed.wait(s).unwrap()
        }
        if s.done.is_some() {
            return Ok(());
        }
        if generation != s.generation {
            generation = s.generation;
            track = s.track.clone().unwrap();
            let time =
                ((s.target + s.origin.unwrap_or_default() - PREROLL).max(0.) * 1e6).round() as i64;
            session.interrupt.rearm();
            drop(s);
            let seek = input.seek_to(time);
            s = session.state.lock().unwrap();
            if generation != s.generation || s.done.is_some() {
                continue;
            }
            if !seek? {
                // A forward-only stream has to be replayed from the beginning.
                drop(s);
                let reopened = input::open(options, session.interrupt.clone());
                s = session.state.lock().unwrap();
                if generation != s.generation || s.done.is_some() {
                    continue;
                }
                input = reopened.map_err(|_| Failure::Read)?;
            }
            continue;
        }
        drop(s);
        let packet = input.packet();
        s = session.state.lock().unwrap();
        if generation != s.generation || s.done.is_some() {
            continue;
        }
        let Some(packet) = packet? else {
            s.eof = true;
            session.changed.notify_all();
            continue;
        };
        if s.origin.is_none() {
            // The first packet of the film, also if it belongs to a picture ahead of the sound.
            let from = input.tracks().iter().find(|t| t.id == packet.track_id);
            s.origin = from
                .filter(|t| matches!(t.kind, TrackKind::Audio | TrackKind::Video))
                .and_then(|t| Some(seconds(t, packet.pts?).max(0.)));
        }
        if packet.track_id != track.id {
            continue;
        }
        drop(s);
        enqueue(session, generation, &track, packet);
        s = session.state.lock().unwrap();
    }
}

fn enqueue(session: &Session, generation: u64, track: &Track, packet: Packet) {
    let size = packet.data.len() + packet.side_data.iter().map(|s| s.data.len()).sum::<usize>();
    // Some containers omit durations. Bound those packets by their timestamps too.
    let time = seconds(track, packet.duration).clamp(0., 10.);
    let span = |q: &Queue| {
        q.packets
            .front()
            .and_then(|(p, _, _)| p.pts)
            .zip(packet.pts)
            .map_or(0., |(first, last)| {
                seconds(track, last.saturating_sub(first)) + time
            })
    };
    let mut s = session.state.lock().unwrap();
    while generation == s.generation
        && s.done.is_none()
        && (s.queue.bytes + size > 64 * 1024 * 1024
            || s.queue.duration + time > 10.
            || span(&s.queue) > 10.
            || s.queue.packets.len() >= 8192)
    {
        s = session.changed.wait(s).unwrap();
    }
    if s.done.is_some() || generation != s.generation {
        return;
    }
    let window = span(&s.queue);
    s.queue.packets.push_back((packet, size, time));
    s.queue.bytes += size;
    s.queue.duration += time;
    s.report.queue_bytes = s.report.queue_bytes.max(s.queue.bytes);
    s.report.queue_seconds = s.report.queue_seconds.max(s.queue.duration).max(window);
    session.changed.notify_all();
}
