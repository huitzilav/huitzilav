// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

mod input;
mod output;
mod playback;
mod reader;
mod report;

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
    report: bool,
}

fn options() -> Result<Options> {
    use Failure::Usage;
    let mut o = Options::default();
    let mut args = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string().map_err(|_| Usage));
    while let Some(arg) = args.next() {
        match arg?.as_str() {
            "--hidden" => o.hidden = true,
            "--fast" => o.fast = true,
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
    if o.input.is_empty() || (o.fast && !o.hidden) {
        return Err(Usage);
    }
    Ok(o)
}

#[derive(Default)]
struct State {
    queue: Queue,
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

fn play(o: &Options) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())
        .map_err(|_| Failure::Open)?;
    let session = Session {
        start: Instant::now(),
        state: Mutex::default(),
        changed: Condvar::new(),
        interrupt: Interrupter::new(),
    };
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
            if read.is_finished() && !session.state.lock().unwrap().eof {
                session.finish(Err(Failure::Open));
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        session.finish(Err(Failure::Read));
    });
    let s = session.state.lock().unwrap();
    if o.report {
        println!("{}", s.report.json())
    }
    s.done.unwrap()
}

fn main() -> ExitCode {
    let failure = match options().and_then(|o| play(&o)) {
        Ok(()) => return ExitCode::SUCCESS,
        Err(e) => e,
    };
    let (code, message) = match failure {
        Failure::Usage => (
            1,
            "usage: huitzil-player [--hidden [--fast]] [--report] [--track ID] [-H HEADER] INPUT",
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
