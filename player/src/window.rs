// SPDX-License-Identifier: MPL-2.0
use crate::{
    Failure, Options, Result, Session, controls::Action, render::Renderer, subtitles::Shown,
    video::Frame,
};
use sdl3::{
    event::{Event, WindowEvent},
    keyboard::Keycode,
};

#[derive(Default)]
pub struct Window {
    renderer: Option<Renderer>,
    events: Option<sdl3::EventPump>,
    video: Option<sdl3::VideoSubsystem>,
    attempted: bool,
    redraw: bool,
}

fn action(event: Event) -> Option<Action> {
    use Action::*;
    match event {
        Event::Quit { .. }
        | Event::Window {
            win_event: WindowEvent::CloseRequested,
            ..
        } => Some(Quit),
        Event::KeyDown {
            keycode: Some(key),
            repeat,
            ..
        } => Some(match key {
            Keycode::Q => Quit,
            Keycode::Left => Skip(-10.),
            Keycode::Right => Skip(10.),
            Keycode::Down => Skip(-60.),
            Keycode::Up => Skip(60.),
            _ if repeat => return None,
            Keycode::Space => Toggle,
            Keycode::A => Next,
            Keycode::S => NextSubtitle,
            Keycode::I => Info,
            Keycode::F => Fullscreen,
            _ => return None,
        }),
        _ => None,
    }
}

impl Window {
    pub fn open(&mut self, session: &Session, o: &Options) -> Result<()> {
        if self.attempted {
            return Ok(());
        }
        let s = session.state.lock().unwrap();
        if !s.opened {
            return Ok(());
        }
        self.attempted = true;
        let Some(track) = s.video.track.as_ref() else {
            return Ok(());
        };
        let params = track.codec.video.clone();
        drop(s);
        if o.hidden {
            sdl3::hint::set_with_priority("SDL_VIDEO_DRIVER", "dummy", &sdl3::hint::Hint::Override);
        } else {
            sdl3::hint::set("SDL_VIDEO_FORCE_EGL", "1");
        }
        let sdl = sdl3::init().map_err(|_| Failure::Open)?;
        let video = sdl.video().map_err(|_| Failure::Open)?;
        self.events = Some(sdl.event_pump().map_err(|_| Failure::Open)?);
        if !o.hidden {
            self.renderer = Some(Renderer::new(&video, params.ok_or(Failure::Open)?)?)
        }
        self.video = Some(video);
        let mut s = session.state.lock().unwrap();
        s.video.ready = true;
        session.changed.notify_all();
        Ok(())
    }

    pub fn poll(&mut self) -> Vec<Action> {
        let mut actions = vec![];
        if let Some(events) = &mut self.events {
            for event in events.poll_iter() {
                if let Event::Window {
                    win_event: WindowEvent::Exposed | WindowEvent::PixelSizeChanged(..),
                    ..
                } = event
                {
                    self.redraw = true;
                }
                if let Some(key) = action(event) {
                    actions.push(key)
                }
            }
        }
        actions
    }
    pub fn toggle(&mut self) {
        if let Some(renderer) = &mut self.renderer {
            renderer.toggle()
        }
    }
    /// The size of the film on the screen, or a usual one if there is no screen.
    pub fn film(&self) -> (u32, u32) {
        self.renderer
            .as_ref()
            .map_or((1920, 1080), |r| (r.area()[2], r.area()[3]))
    }
    pub fn show(&mut self, frame: Option<Frame>, subtitles: Option<Shown>) -> Result<()> {
        #[cfg(test)]
        if frame.is_some() {
            tests::after_picture();
        }
        if let Some(renderer) = &mut self.renderer
            && (self.redraw || frame.is_some() || subtitles.is_some())
        {
            self.redraw = false;
            renderer.draw(frame, subtitles)?;
        }
        Ok(())
    }
    pub fn disable(&mut self, session: &Session) {
        self.renderer = None;
        self.events = None;
        self.video = None;
        let mut s = session.state.lock().unwrap();
        if s.video.track.take().is_some() {
            eprintln!("picture unavailable: SDL or EGL could not display the video");
            s.video.seek();
            if s.track.is_none() {
                s.done = Some(Err(Failure::Unsupported(None)));
                session.interrupt.interrupt();
            }
            session.changed.notify_all();
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/events.rs"]
mod tests;
