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
    span: f64,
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

// Each track has its own cursor. Interleaving can put minutes of video before
// the next sound packet. A blocked cursor must never block the other queue.
struct Cursor<'a> {
    input: Box<dyn input::Input + 'a>,
    track: Track,
    video: bool,
    pending: Option<Packet>,
    ended: bool,
}

impl<'a> Cursor<'a> {
    fn new(input: Box<dyn input::Input + 'a>, track: Track) -> Self {
        let video = track.kind == TrackKind::Video;
        Self {
            input,
            track,
            video,
            pending: None,
            ended: false,
        }
    }

    fn seek(&mut self, session: &Session, o: &'a Options, time: i64) -> Result<()> {
        self.pending = None;
        self.ended = false;
        if !self.input.seek_to(time)? {
            self.input = input::open(o, session.interrupt.clone()).map_err(|_| Failure::Read)?;
        }
        Ok(())
    }

    fn step(&mut self, session: &Session, generation: u64, limit: usize) -> Result<bool> {
        if self.ended {
            return Ok(false);
        }
        let next = if self.pending.is_some() {
            self.pending.take()
        } else {
            self.input.packet()?
        };
        let mut s = session.state.lock().unwrap();
        if s.generation != generation || s.done.is_some() {
            return Ok(false);
        }
        if self.video && s.video.track.is_none() {
            self.ended = true;
            return Ok(false);
        }
        let Some(packet) = next else {
            self.ended = true;
            if self.video {
                s.video.eof = true
            } else {
                s.eof = true
            }
            session.changed.notify_all();
            return Ok(true);
        };
        if s.origin.is_none() {
            let from = self.input.tracks().iter().find(|t| t.id == packet.track_id);
            s.origin = from
                .filter(|t| matches!(t.kind, TrackKind::Audio | TrackKind::Video))
                .and_then(|t| Some(seconds(t, packet.pts?).max(0.)));
        }
        if packet.track_id != self.track.id {
            return Ok(true);
        }
        let q = if self.video {
            &mut s.video.queue
        } else {
            &mut s.queue
        };
        if let Err(packet) = q.push(packet, &self.track, limit) {
            self.pending = Some(packet);
            return Ok(false);
        }
        s.report.queue_bytes = s
            .report
            .queue_bytes
            .max(s.queue.bytes + s.video.queue.bytes);
        s.report.queue_seconds = s
            .report
            .queue_seconds
            .max(q_time(&s.queue))
            .max(q_time(&s.video.queue));
        session.changed.notify_all();
        Ok(true)
    }
}

fn q_time(queue: &Queue) -> f64 {
    queue.duration.max(queue.span)
}

impl Queue {
    fn push(
        &mut self,
        packet: Packet,
        track: &Track,
        limit: usize,
    ) -> std::result::Result<(), Packet> {
        let size = packet.data.len() + packet.side_data.iter().map(|s| s.data.len()).sum::<usize>();
        let time = seconds(track, packet.duration).clamp(0., 10.);
        let span = self
            .packets
            .front()
            .and_then(|(p, _, _)| p.pts)
            .zip(packet.pts)
            .map_or(0., |(first, last)| {
                seconds(track, last.saturating_sub(first)) + time
            });
        if !self.packets.is_empty()
            && (self.bytes + size > limit
                || self.duration + time > 10.
                || span > 10.
                || self.packets.len() >= 8192)
        {
            return Err(packet);
        }
        self.packets.push_back((packet, size, time));
        self.span = span;
        self.bytes += size;
        self.duration += time;
        Ok(())
    }
}

pub fn run(session: &Session, o: &Options) -> Result<()> {
    let mut input = input::open(o, session.interrupt.clone())?;
    let video = input
        .tracks()
        .iter()
        .find(|t| !o.no_picture && t.kind == TrackKind::Video)
        .cloned();
    let audio = match select(input.tracks(), o.track) {
        Ok(t) => Some(t),
        Err(Failure::Unsupported(codec))
            if video.is_some() && (o.track.is_none() || codec.is_some()) =>
        {
            match codec {
                Some(id) => eprintln!("unsupported audio codec {id:?}"),
                None => eprintln!("no sound track"),
            }
            None
        }
        Err(e) => return Err(e),
    };
    if o.pictures.is_some() && video.is_none() {
        return Err(Failure::Unsupported(None));
    }
    let origin = input.origin();
    let mut s = session.state.lock().unwrap();
    s.origin = origin;
    s.tracks = input
        .tracks()
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .cloned()
        .collect();
    s.track = audio.clone();
    s.video.track = video.clone();
    if let Some(t) = &video {
        s.video.interval = t
            .codec
            .video
            .as_ref()
            .and_then(|v| v.frame_rate)
            .filter(|r| r.num > 0 && r.den > 0)
            .map_or(1. / 30., |r| f64::from(r.den) / f64::from(r.num));
        s.report.video.codec = format!("{:?}", t.codec.codec)
            .split(['(', ' '])
            .next()
            .unwrap()
            .to_owned();
    }
    s.opened = true;
    session.changed.notify_all();
    drop(s);
    let mut cursors = match (audio, video) {
        (Some(a), Some(v)) => vec![
            Cursor::new(input, a),
            Cursor::new(input::open(o, session.interrupt.clone())?, v),
        ],
        (Some(t), None) | (None, Some(t)) => vec![Cursor::new(input, t)],
        _ => return Err(Failure::Unsupported(None)),
    };
    let mut generation = 0;
    let limit = (64 << 20) / cursors.len();
    loop {
        let mut s = session.state.lock().unwrap();
        if s.done.is_some() {
            return Ok(());
        }
        if generation != s.generation {
            generation = s.generation;
            let time =
                ((s.target + s.origin.unwrap_or_default() - PREROLL).max(0.) * 1e6).round() as i64;
            if let Some(track) = s.track.as_ref() {
                cursors[0].track = track.clone()
            }
            session.interrupt.rearm();
            drop(s);
            for cursor in &mut cursors {
                let result = cursor.seek(session, o, time);
                if session.state.lock().unwrap().generation != generation {
                    break;
                }
                result?;
            }
            continue;
        }
        drop(s);
        let mut progress = false;
        for cursor in &mut cursors {
            let result = cursor.step(session, generation, limit);
            s = session.state.lock().unwrap();
            if s.generation != generation || s.done.is_some() {
                progress = true;
                break;
            }
            drop(s);
            progress |= result?;
        }
        if !progress {
            let s = session.state.lock().unwrap();
            drop(
                session
                    .changed
                    .wait_timeout(s, std::time::Duration::from_millis(5))
                    .unwrap(),
            );
        }
    }
}
