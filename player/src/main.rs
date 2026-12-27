// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

mod controls;
mod input;
mod output;
mod playback;
mod reader;
mod report;
mod video;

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
    input: String,
    headers: Vec<(String, String)>,
    track: Option<u32>,
    hidden: bool,
    fast: bool,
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
            "--fast" => o.fast = true,
            "--pictures" => o.pictures = Some(args.next().ok_or(Usage)??),
            "--report" => o.report = true,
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
    if (o.pictures.is_some() && !o.fast)
        || o.input.is_empty()
        || (o.fast && (!o.hidden || o.script.is_some()))
    {
        return Err(Usage);
    }
    Ok(o)
}

#[derive(Default)]
struct State {
    queue: Queue,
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
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            if let Err(e) = reader::run(&session, o) {
                session.finish(Err(e))
            }
        });
        let decode = scope.spawn(|| session.finish(playback::run(&session, o)));
        while !decode.is_finished() {
            if stop.load(Ordering::Relaxed) {
                session.finish(Ok(()));
                break;
            }
            match controls.poll(&session) {
                Ok(true) => session.finish(Ok(())),
                Err(e) => session.finish(Err(e)),
                _ => {}
            }
            if read.is_finished() && !session.state.lock().unwrap().eof {
                session.finish(Err(Failure::Open));
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        session.finish(Err(Failure::Read));
    });
    let s = session.state.into_inner().unwrap();
    if o.report {
        println!("{}", s.report.json())
    }
    s.done.unwrap().map(|_| s.report)
}

fn main() -> ExitCode {
    let failure = match options().and_then(|o| {
        if let Some(path) = &o.pictures {
            video::guarded(|| video::dump(&o, path))
        } else {
            play(&o).map(|_| ())
        }
    }) {
        Ok(_) => return ExitCode::SUCCESS,
        Err(e) => e,
    };
    let (code, message) = match failure {
        Failure::Usage => (
            1,
            "usage: huitzil-player [--hidden [--fast]] [--report] [--play SCRIPT] [--track ID] [-H HEADER] INPUT",
        ),
        Failure::Open => (2, "cannot open input or audio device"),
        Failure::Read => (3, "playback failed"),
        Failure::Unsupported(codec) => {
            if let Some(id) = codec {
                eprintln!("unsupported codec {id:?}")
            }
            (4, "no decodable audio track")
        }
    };
    eprintln!("{message}");
    ExitCode::from(code)
}

#[cfg(test)]
#[path = "../tests/support/capture.rs"]
mod capture;
