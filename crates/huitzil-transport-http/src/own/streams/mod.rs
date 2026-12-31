// SPDX-License-Identifier: MPL-2.0
//! HTTP-D64. Only this dispatcher chooses ranges, validates answers, retries
//! and writes cells. Sessions can outlive a file without owning its reader.
use super::*;
use crate::h2::StreamError;
use multiplex::{Load, Planner};
use speed::{LINKS, Owed, Recovery};
use std::thread;
mod dialed;
mod flight;
mod flow;
mod playback;
#[cfg(feature = "http3")]
mod quic;
mod reserve;
mod session;
use dialed::{Dialed, Offered, negotiate};
use flight::{Flight, Unfinished};
pub(crate) use session::Session;
type Wake = Arc<Mutex<thread::Thread>>;

#[derive(Clone)]
pub(crate) struct Link {
    pub session: Session,
    pub rtt: Duration,
}
enum Problem {
    Stream(StreamError),
    Request(Failure),
    Classic,
}
impl Problem {
    /// A server that limits simultaneous connections says nothing about the file or protocol.
    fn of_connection(&self) -> bool {
        match self {
            Self::Request(f) => f.connection_failure(),
            Self::Stream(e) => *e != StreamError::RequireHttp1,
            Self::Classic => false,
        }
    }
}
impl From<Failure> for Problem {
    fn from(f: Failure) -> Self {
        Self::Request(f)
    }
}
fn status(file: &File, link: &Session, h: Head) -> Result<Head, Problem> {
    // The server isn't set up for this name there (RFC 7838, section 6).
    if h.code == 421 && link.quic() {
        return Err(Problem::Stream(StreamError::RequireHttp1));
    }
    if matches!(h.code, 301 | 302 | 303 | 307 | 308) {
        return Err(Problem::Classic);
    }
    Ok(file.status(h, true)?)
}
fn kind(f: Failure) -> HttpErrorKind {
    match f {
        Failure::Fatal(k) => k,
        _ => HttpErrorKind::UnexpectedRange,
    }
}
#[cfg(not(feature = "http3"))]
impl File {
    pub(super) fn over_quic(&self) -> bool {
        false
    }
    pub(super) fn heard(self: &Arc<Self>, _: &ureq::http::HeaderMap) {}
    fn http3_failed(&self, _: Option<u16>) {}
    fn quic_in_doubt(&self) {}
}
impl File {
    /// What the server speaks over TCP.
    fn protocol(&self, h2: bool) {
        let t = &self.target;
        self.client.history.spoke_http2(&t.host, t.port, h2);
    }
    fn timeout(&self, body: bool) -> Duration {
        let cfg = &self.client.config;
        Duration::from_millis(
            if body && cfg.stall_timeout_ms != 0 {
                cfg.stall_timeout_ms
            } else {
                cfg.read_timeout_ms
            }
            .into(),
        )
    }
}

pub(super) fn open(file: Arc<File>, mut profile: Profile) -> Result<Open, HttpErrorKind> {
    let mut initial = None;
    let mut extra = None;
    let mut second = None;
    let over_quic = file.over_quic();
    if profile.h2 == Some(true) || over_quic {
        let sessions = &file.client.sessions;
        let fits = |l: &mut Link| l.session.usable() && (over_quic || !l.session.quic());
        let take = || {
            let link = sessions.checkout(&file.key(), None, fits)?;
            link.session.count_for(&file);
            Some(link)
        };
        initial = take();
        second = take();
    }
    let mut reused = initial.is_some();
    profile.kept = reused;
    if !reused {
        let rx = dial(&file, BASE)?;
        if let Some(c) = rx.iter().find_map(Result::ok) {
            if c.multiplexed() {
                initial = c.into_link().ok();
            } else if let Some(c) = c.classic() {
                file.protocol(false);
                return first_classic(file, profile, c, rx);
            }
            extra = Some(rx);
        }
    }
    let mut driver = Driver::new(initial, extra);
    driver.links[1] = second;
    let mut window = RetryWindow::default();
    let mut login = false;
    profile.at_end = file.cfg.plays_from == PlaysFrom::MiddleIndexAtEnd;
    let (first, tail) = profile.opening();
    let mut early = file.cfg.warm_open_connection.then_some(tail);
    let mut end_first = false;
    loop {
        if file.cancel.is_cancelled() {
            return Err(HttpErrorKind::Aborted);
        }
        let mut a = Asked::new(0, first);
        let result = driver.probe(&file, &mut a, early, reused);
        let problem = match result {
            Ok(head) => {
                if head.code == 200 {
                    return Ok(Open::Fallback);
                }
                let Some((0, end, size)) = head.range().filter(|_| head.code == 206) else {
                    return Ok(Open::Fallback);
                };
                if end > first.min(size) {
                    return Ok(Open::Fallback);
                }
                file.heard(&head.headers);
                if !driver.quic(0) {
                    file.protocol(true);
                }
                return driver.start(file, profile, head, size, end, tail);
            }
            Err(problem) => problem,
        };
        // The start was refused with the end of the file under way.
        end_first |= driver.flights.len() > 1;
        driver.flights.clear();
        let stale = std::mem::take(&mut reused);
        // Of a dead connection the end of the file is still to come as well.
        early = early.filter(|_| stale && problem.of_connection());
        if stale {
            // It is as old as the first.
            driver.retire(1);
        } else if driver.links[1].is_some() && problem.of_connection() {
            // Perhaps the server only wants one, and the end of the file came first.
            driver.retire(0);
            continue;
        }
        match problem {
            Problem::Classic => break,
            Problem::Stream(StreamError::RequireHttp1) => {
                if !driver.step_down(&file, 0) {
                    break;
                }
            }
            Problem::Stream(StreamError::Refused) => {
                driver.refusals += 1;
                if driver.refusals >= 3 && !driver.step_down(&file, 0) {
                    break;
                }
            }
            Problem::Stream(StreamError::GoAway) => {
                driver.losses += 1;
                if driver.losses >= 2 && !driver.step_down(&file, 0) {
                    break;
                }
                driver.retire(0);
            }
            Problem::Request(Failure::Malformed) => return Ok(Open::Fallback),
            Problem::Request(f @ Failure::Status(..)) => {
                let pause = file.pause(f, &a, true, &mut window, &mut login);
                let mut pause = pause.map_err(kind)?;
                if std::mem::take(&mut end_first) {
                    pause.shorten(&mut window);
                }
                file.rest(&pause, &window).map_err(kind)?;
            }
            Problem::Request(Failure::Fatal(k)) => return Err(k),
            _ => {
                let lost = driver.links[0].is_some();
                if lost && !stale {
                    driver.losses += 1;
                    if driver.losses >= 2 && !driver.step_down(&file, 0) {
                        break;
                    }
                }
                driver.retire(0);
                if !stale && !lost {
                    file.retry(Failure::Lost, &a, true, &mut window, &mut login)
                        .map_err(kind)?;
                }
            }
        }
    }
    if !driver.quic(0) {
        file.protocol(false);
    }
    drop(driver);
    classic(file, profile)
}
/// So many new connections at once. Each one wakes the caller when it is there or has failed.
fn dial(file: &Arc<File>, count: usize) -> Result<mpsc::Receiver<Offered>, HttpErrorKind> {
    let (tx, rx) = mpsc::channel();
    for _ in 0..count {
        let (f, sender, opener) = (file.clone(), tx.clone(), thread::current());
        spawn(move || {
            drop(sender.send(negotiate(&f)));
            opener.unpark();
        })?;
    }
    Ok(rx)
}
// Keep the winning HTTP/1.1 socket and send early GETs as the others finish.
fn first_classic(
    file: Arc<File>,
    profile: Profile,
    c: Arc<Conn>,
    rx: mpsc::Receiver<Offered>,
) -> Result<Open, HttpErrorKind> {
    let (tx, end) = mpsc::channel();
    let (spare, last) = mpsc::channel();
    let f = file.clone();
    spawn(move || {
        for (sender, ask) in [
            (tx, Asked::end(profile.opening().1)),
            (spare, Asked::spare()),
        ] {
            if let Some(c) = rx.iter().filter_map(Result::ok).find_map(Dialed::classic) {
                drop(sender.send(f.ask_early(c, ask)));
            }
        }
    })?;
    opening(file, profile, Ok(c), [end, last])
}
struct Driver {
    links: [Option<Link>; LINKS],
    extra: Option<mpsc::Receiver<Offered>>,
    /// What came of a dial while the kept connection was silent (HTTP-D93).
    dialed: Option<Offered>,
    flights: Vec<Flight>,
    // Preserve the continuation count across resets and connection changes.
    pending: VecDeque<Unfinished>,
    wake: Wake,
    planner: Planner,
    refusals: u8,
    losses: u8,
    answered: [bool; LINKS],
    delivered: [bool; LINKS],
    finished: [bool; LINKS],
    /// Dialed after the last failure. Only these show that the server takes more connections.
    fresh: [bool; LINKS],
    /// The same for those still being dialed.
    dialing_fresh: bool,
    completed: bool,
    reserve: extra::Backoff,
    probing: [Option<Instant>; LINKS],
    ping: Option<Asking>,
    /// The last ping about what is under way on each connection, and whether it has no answer yet.
    gauges: [Option<(Instant, bool)>; LINKS],
    blocked: Option<Instant>,
    window: RetryWindow,
    login: bool,
    hold: Option<Hold>,
    /// When an answer last ended.
    ended: Option<Instant>,
    /// When one was last cancelled.
    cancelled: Option<Instant>,
}
/// The server refused a request, so none go out for a while. What it still sends goes on.
struct Hold {
    pause: request::Pause,
    since: Instant,
    until: Instant,
    /// When the request was sent. If one of our own answers has ended since, the server may take
    /// another one.
    sent: Instant,
}
/// A ping under way.
struct Asking {
    line: usize,
    sent: Instant,
    /// The connection that carries the film meanwhile.
    film: Link,
}
impl Driver {
    fn new(link: Option<Link>, extra: Option<mpsc::Receiver<Offered>>) -> Self {
        Self {
            links: std::array::from_fn(|k| link.clone().filter(|_| k == 0)),
            extra,
            dialed: None,
            flights: vec![],
            pending: VecDeque::new(),
            wake: Arc::new(Mutex::new(thread::current())),
            planner: Planner::new(Instant::now()),
            refusals: 0,
            losses: 0,
            answered: [false; LINKS],
            delivered: [false; LINKS],
            finished: [false; LINKS],
            fresh: [false; LINKS],
            dialing_fresh: false,
            completed: false,
            reserve: Default::default(),
            probing: [None; LINKS],
            ping: None,
            gauges: [None; LINKS],
            blocked: None,
            window: RetryWindow::default(),
            login: false,
            hold: None,
            ended: None,
            cancelled: None,
        }
    }
    fn quic(&self, i: usize) -> bool {
        self.links[i].as_ref().is_some_and(|l| l.session.quic())
    }
    /// What went wrong over QUIC says nothing about the server's HTTP/2, so that is next. False if
    /// it was HTTP/2 already and only HTTP/1.1 is left.
    fn step_down(&mut self, file: &File, i: usize) -> bool {
        if !self.quic(i) {
            return false;
        }
        file.http3_failed(None);
        for k in 0..LINKS {
            if self.quic(k) {
                self.retire(k);
            }
        }
        self.extra = None;
        (self.losses, self.refusals) = (0, 0);
        true
    }
    fn retire(&mut self, i: usize) {
        if let Some(l) = self.links[i].take() {
            l.session.close();
        }
        self.answered[i] = false;
        self.delivered[i] = false;
        self.finished[i] = false;
        self.fresh[i] = false;
        self.probing[i] = None;
        self.gauges[i] = None;
        self.planner.backlog[i] = Default::default();
    }
    /// The second connection, if it is there by now. Its handshake began with that of the first.
    fn second(&mut self) -> Option<&Link> {
        while self.links[1].is_none() {
            match self.extra.as_ref()?.try_recv() {
                Ok(Ok(c)) if c.multiplexed() => self.links[1] = c.into_link().ok(),
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => self.extra = None,
            }
        }
        self.links[1].as_ref()
    }
    fn connect(&mut self, file: &Arc<File>, i: usize) -> Result<(), Problem> {
        let c = match self.dialed.take() {
            // The others are still to come.
            Some(dialed) => Some(dialed?),
            None => self.extra.take().and_then(|rx| {
                rx.try_iter()
                    .filter_map(Result::ok)
                    .find(|c| c.multiplexed())
            }),
        };
        let c = match c {
            Some(c) => c,
            None => negotiate(file)?,
        };
        if !c.multiplexed() {
            return Err(Problem::Classic);
        }
        self.links[i] = Some(c.into_link()?);
        Ok(())
    }
    fn probe(
        &mut self,
        file: &Arc<File>,
        a: &mut Asked,
        mut tail: Option<u64>,
        reused: bool,
    ) -> Result<Head, Problem> {
        if self.links[0].is_none() {
            self.links[0] = self.links[1].take();
        }
        if self.links[0].is_none() {
            self.connect(file, 0)?;
        }
        let link = self.links[0].as_ref().ok_or(Failure::Lost)?;
        let first = Flight::send(file, link, 0, *a, None, &self.wake, true)?;
        *a = first.a;
        self.flights.push(first);
        let timeout = file.timeout(false);
        let first = link.clone();
        let mut alive = false;
        if reused {
            first.session.ping();
        }
        loop {
            if file.cancel.is_cancelled() {
                return Err(Failure::Fatal(HttpErrorKind::Aborted).into());
            }
            // On a new connection the first round trips carry little, and a server can put the
            // end of the file before its start. So that takes another connection if there is one.
            if let Some(n) = tail
                && let Some((line, link)) = match self.second() {
                    Some(l) => Some((1, l.clone())),
                    None => self.extra.is_none().then(|| (0, first.clone())),
                }
            {
                tail = None;
                let end = Asked::end(n);
                match Flight::send(file, &link, line, end, None, &self.wake, false) {
                    Ok(f) => self.flights.push(f),
                    // The first one can still answer.
                    Err(_) if line > 0 => self.retire(line),
                    Err(e) => return Err(e.into()),
                }
            }
            if let Some(h) = self.flights[0].opening()? {
                return status(file, &first.session, h);
            }
            let silent = a.sent.elapsed();
            alive |= first.session.echo().is_some();
            if silent >= timeout || reused && self.overtaken(file, &first, silent, alive)? {
                return Err(Failure::Timeout.into());
            }
            thread::park_timeout(Duration::from_millis(25));
        }
    }
    /// HTTP-D93. Whether to give up a kept connection that has not answered for so long. `alive`: it
    /// has answered a ping, so it is the server that takes its time. Otherwise new ones are dialed
    /// soon, and if one of them is ready first, the old one is no better.
    fn overtaken(
        &mut self,
        file: &Arc<File>,
        kept: &Link,
        silent: Duration,
        alive: bool,
    ) -> Result<bool, Failure> {
        let patience = file.patience(kept.rtt);
        let soon = Duration::from_millis(100).max(4 * kept.rtt);
        if silent < if alive { patience } else { soon } {
            return Ok(false);
        }
        let Some(rx) = &self.extra else {
            if kept.session.quic() {
                file.quic_in_doubt();
            }
            // As many as for a film without a kept connection.
            self.extra = Some(dial(file, BASE).map_err(Failure::Fatal)?);
            return Ok(false);
        };
        if let Ok(dialed) = rx.try_recv() {
            self.dialed = Some(dialed);
        }
        Ok(match &self.dialed {
            // While it is under way the old one may still answer.
            None => false,
            Some(Ok(_)) => true,
            Some(Err(_)) => silent >= patience,
        })
    }
    fn start(
        mut self,
        file: Arc<File>,
        profile: Profile,
        h: Head,
        size: u64,
        end: u64,
        tail: u64,
    ) -> Result<Open, HttpErrorKind> {
        let link = self.links[0].as_ref().ok_or(HttpErrorKind::Aborted)?;
        let ahead = file.cancel.capacity(file.cfg.stream_buffer as usize) as u64;
        let first = &mut self.flights[0];
        first.promised = end;
        let end = first.a.end.min(size);
        first.a.end = end;
        first.answered = true;
        first.last = h.first_byte;
        self.answered[0] = true;
        self.losses = 0;
        self.planner = Planner::new(first.a.sent);
        let mut state = State::new(size, ahead, profile, link.rtt, first.a.sent);
        state.keep(file.cfg.history_bytes);
        let took = h.first_byte.duration_since(first.a.sent);
        state.speed.answer(h.first_byte, took, Duration::MAX, 0);
        state.speed.suspect();
        state.first = took.saturating_sub(link.rtt);
        if profile.waits() {
            state.opened(h.first_byte);
        }
        state.reserve(0, end);
        if self.links[1].is_some() {
            state.speed.opened(1);
        }
        if size >= end + tail && self.flights.len() == 1 {
            let mut a = Asked::end(tail);
            a.start = size - tail;
            a.end = size;
            state.reserve(a.start.next_multiple_of(CELL), size);
            self.pending.push_back(Unfinished::new(a));
        }
        if size < end + tail {
            self.flights.truncate(1);
        } else if let Some(f) = self.flights.get_mut(1) {
            f.a.start = size - tail;
            f.a.end = size;
            f.promised = size;
            f.pos = f.a.start;
            state.reserve(f.a.start.next_multiple_of(CELL), size);
        }
        let p = Arc::new(Pipe {
            file,
            validator: Validator::from_headers(&h.headers),
            state: Mutex::new(state),
            came: Condvar::new(),
            work: Condvar::new(),
            dispatcher: Default::default(),
            kept: Mutex::new([None, Some(link.clone())]),
            sockets: Default::default(),
            parked: Default::default(),
        });
        let pipe = p.clone();
        spawn(move || self.run(pipe))?;
        Ok(Open::Ranged(Handle(p), size))
    }
}

impl Pipe {
    // The reader lock serializes the idle command with the final submission.
    pub(super) fn keep(&self, link: Link) {
        let client = &self.file.client;
        let age = Duration::from_millis(client.config.max_idle_age_ms);
        if link.session.usable()
            && link.session.last_activity().elapsed() < age
            && let Some(until) = Instant::now().checked_add(age)
            && link.session.idle(until)
        {
            client.sessions.insert(
                self.file.key(),
                link,
                self.file.stats.bytes_received.load(Relaxed),
            );
        }
    }
}
