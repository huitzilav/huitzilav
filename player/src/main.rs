// SPDX-License-Identifier: MPL-2.0
#![deny(unsafe_code)]

mod controls;
mod input;
mod output;
mod playback;
mod reader;
mod render;
mod report;
mod subtitles;
mod text;
mod timing;
mod video;
mod window;

use huitzil_core::CodecId;
use huitzil_transport_http::Interrupter;
use reader::Queue;
use report::Report;
use std::process::ExitCode;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
enum Failure {
    Usage,
    Open,
    Read,
    Unsupported(Option<CodecId>),
}
type Result<T> = std::result::Result<T, Failure>;

#[derive(Default)]
struct Options {
    #[cfg(test)]
    queue_limit: Option<usize>,
    input: String,
    headers: Vec<(String, String)>,
    track: Option<u32>,
    subtitle: Option<subtitles::Choice>,
    hidden: bool,
    fast: bool,
    no_picture: bool,
    pictures: Option<String>,
    report: bool,
    script: Option<Vec<controls::Action>>,
}

fn options() -> Result<Options> {
    use Failure::Usage;
    let mut o = Options::default();
    let mut args = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string().map_err(|_| Usage));
    while let Some(arg) = args.next() {
        match arg?.as_str() {
            "--play" => o.script = Some(controls::parse(&args.next().ok_or(Usage)??)?),
            "--hidden" => o.hidden = true,
            "--no-picture" => o.no_picture = true,
            "--fast" => o.fast = true,
            "--pictures" => o.pictures = Some(args.next().ok_or(Usage)??),
            "--report" => o.report = true,
            "--subtitle" => {
                o.subtitle = Some(args.next().ok_or(Usage)??.parse().map_err(|_| Usage)?)
            }
            "--track" => o.track = Some(args.next().ok_or(Usage)??.parse().map_err(|_| Usage)?),
            "-H" => {
                let header = args.next().ok_or(Usage)??;
                let (name, value) = header.split_once(':').ok_or(Usage)?;
                if name.trim().is_empty() || header.contains(['\n', '\r']) {
                    return Err(Usage);
                }
                o.headers.push((name.trim().into(), value.trim().into()));
            }
            s if !s.starts_with('-') && o.input.is_empty() => o.input = s.into(),
            _ => return Err(Usage),
        }
    }
    if (o.pictures.is_some() && (!o.fast || o.no_picture))
        || o.input.is_empty()
        || (o.fast && (!o.hidden || o.script.is_some()))
    {
        return Err(Usage);
    }
    Ok(o)
}

#[derive(Default)]
struct State {
    opened: bool,
    video: timing::Video,
    audio_done: bool,
    decoded: bool,
    pcm: std::collections::VecDeque<(huitzil_audio::AudioFormat, f64, Vec<f32>)>,
    queue: Queue,
    subtitles: subtitles::Lane,
    tracks: Vec<huitzil_core::Track>,
    paused: bool,
    generation: u64,
    target: f64,
    origin: Option<f64>,
    requested: Option<Instant>,
    track: Option<huitzil_core::Track>,
    report: Report,
    eof: bool,
    done: Option<Result<()>>,
}

struct Session {
    start: Instant,
    state: Mutex<State>,
    changed: Condvar,
    interrupt: Interrupter,
}

impl Session {
    fn finish(&self, result: Result<()>) {
        let mut s = self.state.lock().unwrap();
        s.done.get_or_insert(result);
        self.interrupt.interrupt();
        self.changed.notify_all();
    }
}

fn play(o: &Options) -> Result<Report> {
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())
        .map_err(|_| Failure::Open)?;
    let session = Session {
        start: Instant::now(),
        state: Mutex::default(),
        changed: Condvar::new(),
        interrupt: Interrupter::new(),
    };
    let mut controls = controls::Controls::new(o)?;
    let mut device = output::Device::default();
    let mut window = window::Window::default();
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            if let Err(e) = reader::run(&session, o) {
                session.finish(Err(e))
            }
        });
        let audio = scope.spawn(|| {
            if let Err(e) = playback::run(&session) {
                session.finish(Err(e))
            }
        });
        let picture = scope.spawn(|| video::run(&session, o));
        scope.spawn(|| subtitles::run(&session));
        loop {
            let state = session.state.lock().unwrap();
            if state.done.is_some() {
                break;
            }
            if state.opened && state.audio_finished() && state.video.finished() {
                drop(state);
                session.finish(Ok(()));
                break;
            }
            if read.is_finished()
                || (audio.is_finished() && state.track.is_some())
                || (picture.is_finished() && state.video.track.is_some())
            {
                drop(state);
                session.finish(Err(Failure::Read));
                break;
            }
            drop(state);
            if stop.load(Ordering::Relaxed) {
                session.finish(Ok(()));
                break;
            }
            if window.open(&session, o).is_err() {
                window.disable(&session)
            }
            if let Err(e) = device.pump(&session, o) {
                session.finish(Err(e));
                break;
            }
            match controls.poll(&session, &mut window) {
                Ok(true) => session.finish(Ok(())),
                Err(e) => session.finish(Err(e)),
                _ => {}
            }
            let (frame, subtitles) = timing::next(&session, o.fast, window.film());
            let wait = frame.is_none();
            let drawing = (!o.hidden && subtitles.is_some()).then(Instant::now);
            if window.show(frame, subtitles).is_err() {
                window.disable(&session)
            } else if let Some(start) = drawing {
                session
                    .state
                    .lock()
                    .unwrap()
                    .subtitle_drawn(start.elapsed());
            }
            if wait {
                let state = session.state.lock().unwrap();
                drop(
                    session
                        .changed
                        .wait_timeout(state, Duration::from_millis(2))
                        .unwrap(),
                );
            }
        }
    });
    let mut s = session.state.into_inner().unwrap();
    device.finish(&mut s.report);
    if o.report {
        println!("{}", s.report.json())
    }
    s.done.unwrap().map(|_| s.report)
}

fn main() -> ExitCode {
    let failure = match options().and_then(|o| play(&o)) {
        Ok(_) => return ExitCode::SUCCESS,
        Err(e) => e,
    };
    let (code, message) = match failure {
        Failure::Usage => (
            1,
            "usage: huitzil-player [--hidden [--fast]] [--no-picture] [--pictures FILE] [--report] [--play SCRIPT] [--track ID] [--subtitle ID|cc1..cc4] [-H HEADER] INPUT",
        ),
        Failure::Open => (2, "cannot open input or audio device"),
        Failure::Read => (3, "playback failed"),
        Failure::Unsupported(codec) => {
            if let Some(id) = codec {
                eprintln!("unsupported codec {id:?}")
            }
            (4, "no playable track")
        }
    };
    eprintln!("{message}");
    ExitCode::from(code)
}

#[cfg(test)]
#[path = "../tests/support/capture.rs"]
mod capture;
