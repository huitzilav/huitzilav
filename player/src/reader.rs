// SPDX-License-Identifier: MPL-2.0
use crate::{Failure, Options, Result, Session, State, input, playback::PREROLL};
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
    waiting: bool,
    consumed: usize,
}

impl Queue {
    pub fn pop(&mut self) -> Option<Packet> {
        self.waiting = self.packets.is_empty();
        let (packet, size, time) = self.packets.pop_front()?;
        self.consumed += 1;
        self.span = 0.;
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

const PACKET_COST: usize = 256;
fn cost(p: &Packet) -> usize {
    PACKET_COST + p.data.len() + p.side_data.iter().map(|d| d.data.len()).sum::<usize>()
}

impl Queue {
    fn buffered(&self) -> bool {
        self.duration.max(self.span) >= 10.
    }
    fn push(&mut self, packet: Packet, track: &Track) {
        let size = cost(&packet);
        let time = seconds(track, packet.duration).max(0.);
        self.span = self
            .packets
            .front()
            .and_then(|(p, _, _)| p.pts)
            .zip(packet.pts)
            .map_or(0., |(first, last)| {
                seconds(track, last.saturating_sub(first)) + time
            });
        self.waiting = false;
        self.packets.push_back((packet, size, time));
        self.bytes += size;
        self.duration += time;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Both,
    Sound,
    Picture,
}
impl Lane {
    fn other(self) -> Self {
        match self {
            Self::Sound => Self::Picture,
            Self::Picture => Self::Sound,
            Self::Both => Self::Both,
        }
    }
    fn queue(self, s: &State) -> &Queue {
        match self {
            Self::Sound => &s.queue,
            Self::Picture => &s.video.queue,
            Self::Both => unreachable!(),
        }
    }
}
struct Cursor<'a> {
    input: Box<dyn input::Input + 'a>,
    lane: Lane,
    pending: Option<Packet>,
    skip: usize,
    ended: bool,
    replay: bool,
    caption_skip: usize,
}

enum Step {
    Progress,
    Blocked,
    Split(Lane),
}

impl<'a> Cursor<'a> {
    fn new(input: Box<dyn input::Input + 'a>) -> Self {
        Self {
            input,
            lane: Lane::Both,
            pending: None,
            skip: 0,
            ended: false,
            replay: false,
            caption_skip: 0,
        }
    }
    fn seek(&mut self, session: &Session, o: &'a Options, time: i64) -> Result<()> {
        let subtitles = session.state.lock().unwrap().subtitles.shown();
        self.input.show_subtitle(subtitles.filter(|_| !self.replay));
        if !self.input.seek_to(time)? {
            self.input = input::open(o, session.interrupt.clone()).map_err(|_| Failure::Read)?;
        }
        self.ended = false;
        self.lane = Lane::Both;
        self.pending = None;
        self.skip = 0;
        Ok(())
    }

    fn step(&mut self, session: &Session, generation: u64, limit: usize) -> Result<Step> {
        let s = session.state.lock().unwrap();
        let audio = self.lane != Lane::Picture && s.track.is_some();
        let video = self.lane != Lane::Sound && s.video.track.is_some();
        if self.ended || (!audio || s.queue.buffered()) && (!video || s.video.queue.buffered()) {
            return Ok(Step::Blocked);
        }
        drop(s);
        let next = match self.pending.take() {
            Some(p) => Some(p),
            None => self.input.packet()?,
        };
        let mut s = session.state.lock().unwrap();
        if generation != s.generation || s.done.is_some() {
            return Ok(Step::Blocked);
        }
        let Some(p) = next else {
            self.ended = true;
            if audio {
                s.eof = true
            }
            if video {
                s.video.eof = true;
                s.end_captions();
            }
            session.changed.notify_all();
            return Ok(Step::Progress);
        };
        if s.origin.is_none() {
            s.origin = self
                .input
                .tracks()
                .iter()
                .find(|t| t.id == p.track_id)
                .filter(|t| matches!(t.kind, TrackKind::Audio | TrackKind::Video))
                .and_then(|t| Some(seconds(t, p.pts?).max(0.)));
        }
        let lane = if audio && s.track.as_ref().is_some_and(|t| t.id == p.track_id) {
            Lane::Sound
        } else if video && s.video.track.as_ref().is_some_and(|t| t.id == p.track_id) {
            Lane::Picture
        } else {
            if !self.replay {
                s.subtitle_packet(&p);
            }
            return Ok(Step::Progress);
        };
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(Step::Progress);
        }
        let bytes = cost(&p);
        if bytes > limit {
            return Err(Failure::Read);
        }
        if s.queue.bytes + s.video.queue.bytes + bytes > limit {
            self.pending = Some(p);
            if audio && video {
                for hungry in [Lane::Sound, Lane::Picture] {
                    if hungry.queue(&s).waiting {
                        return Ok(Step::Split(hungry));
                    }
                }
            }
            return Ok(Step::Blocked);
        }
        // Once split, reserve space for the other decoder even when it is stalled.
        if self.lane != Lane::Both
            && lane.queue(&s).bytes + bytes > limit / 2
            && lane.queue(&s).bytes > 0
        {
            self.pending = Some(p);
            return Ok(Step::Blocked);
        }
        let s = &mut *s;
        if lane == Lane::Sound {
            s.queue.push(p, s.track.as_ref().unwrap())
        } else {
            if self.caption_skip > 0 {
                self.caption_skip -= 1
            } else {
                s.caption_packet(&p)
            }
            s.video.queue.push(p, s.video.track.as_ref().unwrap())
        }
        s.report.queue_bytes = s
            .report
            .queue_bytes
            .max(s.queue.bytes + s.video.queue.bytes);
        s.report.queue_seconds = s
            .report
            .queue_seconds
            .max(s.queue.duration.max(s.queue.span))
            .max(s.video.queue.duration.max(s.video.queue.span));
        session.changed.notify_all();
        Ok(Step::Progress)
    }
}

// The waiting track has consumed everything up to the current cursor, so
// it can continue here. Reopen the backed-up track instead. This frees space
// immediately, even if its decoder cannot advance until the other catches up.
// Replay by packet count because timestamps can repeat or arrive out of order.
fn split<'a>(
    session: &Session,
    o: &'a Options,
    first: &mut Cursor<'a>,
    hungry: Lane,
    time: Option<i64>,
) -> Result<Cursor<'a>> {
    let mut s = session.state.lock().unwrap();
    let backlog = if hungry == Lane::Sound {
        &mut s.video.queue
    } else {
        &mut s.queue
    };
    let consumed = backlog.consumed;
    // The backed-up video packets have already reached the subtitle thread.
    let caption_skip = if hungry == Lane::Sound {
        backlog.packets.len()
    } else {
        0
    };
    *backlog = Queue {
        consumed,
        ..Default::default()
    };
    drop(s);
    first.lane = hungry;
    let mut replay = Cursor::new(input::open(o, session.interrupt.clone())?);
    replay.replay = true;
    if let Some(t) = time {
        replay.seek(session, o, t)?;
    }
    replay.lane = hungry.other();
    replay.skip = consumed;
    replay.caption_skip = caption_skip;
    Ok(replay)
}

pub fn run(session: &Session, o: &Options) -> Result<()> {
    #[cfg(test)]
    if let Some(limit) = o.queue_limit {
        return read(session, o, limit);
    }
    read(session, o, 64 << 20)
}
fn read(session: &Session, o: &Options, limit: usize) -> Result<()> {
    let mut names = vec![];
    let mut input = input::open_named(o, session.interrupt.clone(), &mut names)?;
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
    s.subtitles.tracks = crate::subtitles::tracks(input.tracks());
    s.subtitles.names = names;
    s.video.track = video.clone();
    s.select_subtitle(o.subtitle)?;
    s.tracks = input
        .tracks()
        .iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .cloned()
        .collect();
    s.track = audio.clone();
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

    let mut first = Cursor::new(input);
    let mut second = None;
    let mut generation = 0;
    let mut time = None;
    loop {
        let s = session.state.lock().unwrap();
        if s.done.is_some() {
            return Ok(());
        }
        if generation != s.generation {
            generation = s.generation;
            let t =
                ((s.target + s.origin.unwrap_or_default() - PREROLL).max(0.) * 1e6).round() as i64;
            session.interrupt.rearm();
            drop(s);
            second = None;
            time = Some(t);
            let result = first.seek(session, o, t);
            if session.state.lock().unwrap().generation == generation {
                result?;
            }
            continue;
        }
        drop(s);
        let result = (|| -> Result<bool> {
            let mut progress = match first.step(session, generation, limit)? {
                Step::Progress => true,
                Step::Blocked => false,
                Step::Split(lane) => {
                    second = Some(split(session, o, &mut first, lane, time)?);
                    true
                }
            };
            if let Some(cursor) = &mut second {
                progress |= matches!(cursor.step(session, generation, limit)?, Step::Progress)
            }
            Ok(progress)
        })();
        let s = session.state.lock().unwrap();
        if s.generation == generation && s.done.is_none() && !result? {
            drop(
                session
                    .changed
                    .wait_timeout(s, std::time::Duration::from_millis(5))
                    .unwrap(),
            );
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/pressure.rs"]
mod pressure;
