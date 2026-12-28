// SPDX-License-Identifier: MPL-2.0
use crate::{
    Failure::{Open, Usage},
    Options, Result, Session, State, reader,
};
use nix::sys::termios::{self, LocalFlags, SetArg, SpecialCharacterIndices, Termios};
use std::{
    io::{self, IsTerminal, Read},
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub enum Action {
    Wait(Duration, bool),
    Go(f64),
    Skip(f64),
    Track(u32),
    Next,
    Subtitle(Option<u32>),
    NextSubtitle,
    Toggle,
    Info,
    Fullscreen,
    Quit,
}

pub fn parse(text: &str) -> Result<Vec<Action>> {
    let mut actions = vec![];
    for part in text.split(';') {
        let words: Vec<_> = part.split_whitespace().collect();
        let action = match words.as_slice() {
            [] => continue,
            ["quit"] => Action::Quit,
            ["subtitle", "off"] => Action::Subtitle(None),
            ["subtitle", id] => Action::Subtitle(Some(id.parse().map_err(|_| Usage)?)),
            ["track", id] => Action::Track(id.parse().map_err(|_| Usage)?),
            [verb, value] => {
                let time: f64 = value.parse().map_err(|_| Usage)?;
                if !time.is_finite() || time.abs() > 1e12 {
                    return Err(Usage);
                }
                match *verb {
                    "skip" => Action::Skip(time),
                    "go" if time >= 0. => Action::Go(time),
                    "pause" | "wait" if time >= 0. => {
                        Action::Wait(Duration::from_secs_f64(time), *verb == "pause")
                    }
                    _ => return Err(Usage),
                }
            }
            _ => return Err(Usage),
        };
        actions.push(action)
    }
    if actions.is_empty() {
        return Err(Usage);
    }
    actions.push(Action::Quit);
    Ok(actions)
}

struct Terminal(Termios);
impl Terminal {
    fn open() -> Result<Self> {
        let input = io::stdin();
        let original = termios::tcgetattr(&input).map_err(|_| Open)?;
        let mut raw = original.clone();
        raw.local_flags
            .remove(LocalFlags::ICANON | LocalFlags::ECHO);
        raw.control_chars[SpecialCharacterIndices::VMIN as usize] = 0;
        raw.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        termios::tcsetattr(&input, SetArg::TCSANOW, &raw).map_err(|_| Open)?;
        Ok(Self(original))
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(io::stdin(), SetArg::TCSANOW, &self.0);
    }
}

pub struct Controls<'a> {
    script: &'a [Action],
    terminal: Option<Terminal>,
    escape: u8,
    until: Option<Instant>,
}

impl<'a> Controls<'a> {
    pub fn new(o: &'a Options) -> Result<Self> {
        let keys = o.script.is_none() && io::stdin().is_terminal();
        Ok(Self {
            script: o.script.as_deref().unwrap_or_default(),
            terminal: keys.then(Terminal::open).transpose()?,
            escape: 0,
            until: None,
        })
    }

    fn key(&mut self, byte: u8) -> Option<Action> {
        let previous = std::mem::take(&mut self.escape);
        Some(match (previous, byte) {
            (_, 27) => {
                self.escape = 1;
                return None;
            }
            (1, b'[' | b'O') => {
                self.escape = 2;
                return None;
            }
            (2, b'A') => Action::Skip(60.),
            (2, b'B') => Action::Skip(-60.),
            (2, b'C') => Action::Skip(10.),
            (2, b'D') => Action::Skip(-10.),
            (_, b' ') => Action::Toggle,
            (_, b'f') => Action::Fullscreen,
            (_, b's') => Action::NextSubtitle,
            (_, b'a') => Action::Next,
            (_, b'i') => Action::Info,
            (_, b'q' | 3) => Action::Quit,
            _ => return None,
        })
    }

    pub fn poll(&mut self, session: &Session, window: &mut crate::window::Window) -> Result<bool> {
        let mut keys = [0; 128];
        let n = if self.terminal.is_some() {
            io::stdin().read(&mut keys).unwrap_or(0)
        } else {
            0
        };
        let mut actions = window.poll();
        actions.extend(keys[..n].iter().filter_map(|b| self.key(*b)));
        let changed = !actions.is_empty();
        let mut s = session.state.lock().unwrap();
        let mut target = None;
        for action in actions {
            if matches!(action, Action::Quit) {
                return Ok(true);
            }
            if matches!(action, Action::Fullscreen) {
                window.toggle();
                continue;
            }
            if s.opened {
                apply(&mut s, action, &mut target)?;
            }
        }
        if changed {
            session.changed.notify_all();
        }
        if (s.report.first_ms.is_some() || s.report.video.first_ms.is_some())
            && !self.script.is_empty()
        {
            if self.until.is_some_and(|end| Instant::now() < end) {
                return Ok(false);
            }
            s.paused = false;
            while let Some((&action, rest)) = self.script.split_first() {
                if matches!(action, Action::Quit) && (target.is_some() || s.requested.is_some()) {
                    break;
                }
                self.script = rest;
                match action {
                    Action::Wait(time, pause) if !time.is_zero() => {
                        s.paused = pause;
                        self.until = Some(Instant::now() + time);
                        break;
                    }
                    Action::Quit => return Ok(true),
                    _ => apply(&mut s, action, &mut target)?,
                }
            }
        }
        if let Some(time) = target {
            session.interrupt.interrupt();
            s.generation += 1;
            s.target = time;
            let start = Instant::now();
            s.requested = Some(start);
            s.report.skips.push(crate::report::Skip {
                asked: time,
                start,
                sound: None,
                picture_time: None,
                picture_ms: None,
            });
            s.report.video.last = None;
            s.video.seek();
            s.subtitles.clear();
            s.audio_done = false;
            s.decoded = false;
            s.pcm.clear();
            s.report.position = time;
            s.queue = Default::default();
            s.eof = false;
        }
        if changed || target.is_some() || self.until.is_some() {
            session.changed.notify_all()
        }
        Ok(false)
    }
}

fn apply(s: &mut State, action: Action, target: &mut Option<f64>) -> Result<()> {
    let position = target.unwrap_or(if s.requested.is_some() {
        s.target
    } else {
        s.report.position
    });
    match action {
        Action::Toggle => s.paused = !s.paused,
        Action::Info => eprintln!("{}", s.report.json()),
        Action::Go(t) => *target = Some(t),
        Action::Skip(delta) => *target = Some((position + delta).max(0.)),
        Action::Track(id) => {
            s.track = Some(reader::select(&s.tracks, Some(id))?);
            *target = Some(position);
        }
        Action::NextSubtitle | Action::Subtitle(_) => {
            let id = if let Action::Subtitle(id) = action {
                id
            } else {
                s.subtitles
                    .tracks
                    .get(s.subtitles.selected.map_or(0, |i| i + 1))
                    .map(|t| t.id)
            };
            s.select_subtitle(id)?;
            if id.is_some() {
                *target = Some(position);
            }
        }
        Action::Next => {
            let Some(current) = s.track.as_ref().map(|t| t.id) else {
                return Ok(());
            };
            let i = s.tracks.iter().position(|t| t.id == current).unwrap();
            let codecs = reader::codecs();
            if let Some(track) = s
                .tracks
                .iter()
                .cycle()
                .skip(i + 1)
                .take(s.tracks.len() - 1)
                .find(|t| codecs.open(t).is_ok())
            {
                s.track = Some(track.clone());
                *target = Some(position);
            }
        }
        _ => {}
    }
    Ok(())
}
