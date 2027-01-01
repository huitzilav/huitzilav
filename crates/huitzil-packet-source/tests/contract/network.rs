// SPDX-License-Identifier: MPL-2.0
//! PKS-D36. The same films over our own network.
use super::*;
use crate::{ListMonitor, list_source};
use huitzil::ffi::HUITZIL_HTTP_UNREACHABLE;
use huitzil_transport_http::{
    HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, RetryPolicy, SharedReader,
};
use server::{Server, range};
use std::{
    io::{self, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};
#[path = "../../../huitzil-hls/tests/support/far_sound.rs"]
mod far_sound;
#[allow(dead_code)]
#[path = "../../../huitzil-capi/tests/http/server.rs"]
mod server;

/// One request that came.
struct Asked {
    name: String,
    text: String,
    at: Instant,
}
/// May answer a request itself: its name, how often it came before, all of it, and where the answer goes.
type Answer =
    Box<dyn Fn(&str, usize, &str, &mut dyn Write) -> Option<io::Result<()>> + Send + Sync>;

/// Answers over HTTP what the test host's calls would answer.
struct Site {
    script: Mutex<Script>,
    log: Mutex<Vec<Asked>>,
    answer: Answer,
}
impl Site {
    fn respond(&self, request: &str, out: &mut dyn Write) -> io::Result<()> {
        let name = request.split_whitespace().nth(1).unwrap();
        let name = name.trim_start_matches('/').to_owned();
        let before = {
            let mut log = self.log.lock().unwrap();
            let before = log.iter().filter(|a| a.name == name).count();
            log.push(Asked {
                name: name.clone(),
                text: request.to_owned(),
                at: Instant::now(),
            });
            before
        };
        if let Some(done) = (self.answer)(&name, before, request, out) {
            return done;
        }
        let mut script = self.script.lock().unwrap();
        let bytes = match script.lists.len() {
            0 => script.files.get(&name).cloned(),
            _ if name != "index.m3u8" => script.files.get(&name).cloned(),
            1 => script.lists.front().cloned(),
            _ => script.lists.pop_front(),
        };
        drop(script);
        match bytes {
            Some(bytes) => range(request, &bytes, out),
            None => status(out, 404, ""),
        }
    }
    fn names(&self) -> Vec<String> {
        let log = self.log.lock().unwrap();
        log.iter().map(|a| a.name.clone()).collect()
    }
}
fn status(out: &mut dyn Write, code: u16, more: &str) -> io::Result<()> {
    write!(
        out,
        "HTTP/1.1 {code} Answer\r\n{more}Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

/// The film ends before the server.
struct Online {
    film: Film,
    monitor: ListMonitor,
    reader: Arc<SharedReader>,
    site: Arc<Site>,
    server: Option<Server>,
}
impl std::ops::Deref for Online {
    type Target = Film;
    fn deref(&self) -> &Film {
        &self.film
    }
}
impl Online {
    fn new(script: Script, config: Config, answer: Answer) -> Self {
        Self::prepared(script, config, answer, |_| {})
    }
    fn plain(script: Script, config: Config) -> Self {
        Self::new(script, config, Box::new(|_, _, _, _| None))
    }
    fn prepared(
        script: Script,
        config: Config,
        answer: Answer,
        prepare: impl FnOnce(&Arc<SharedReader>),
    ) -> Self {
        Self::beside(script, config, answer, prepare, None)
    }
    /// Files may also come from `other`.
    fn beside(
        script: Script,
        config: Config,
        answer: Answer,
        prepare: impl FnOnce(&Arc<SharedReader>),
        other: Option<String>,
    ) -> Self {
        let site = Arc::new(Site {
            script: Mutex::new(script),
            log: Mutex::default(),
            answer,
        });
        let answers = site.clone();
        let server = Server::new(None, move |r, w| answers.respond(r, w));
        let base = server.url.trim_end_matches("file").to_owned();
        let client = HttpClient::new(&HttpClientConfig::default()).unwrap();
        let reader = Arc::new(SharedReader::new(
            &client,
            HttpConfig {
                headers: vec![("X-Session".into(), "one".into())],
                open_retry: Some(RetryPolicy {
                    total_window_ms: 1500,
                    ..RetryPolicy::default()
                }),
                ..HttpConfig::new(format!("{base}index.m3u8"))
            },
        ));
        prepare(&reader);
        let allowed = move |url: &str| {
            url.starts_with(&base) || other.as_ref().is_some_and(|other| url.starts_with(other))
        };
        let (p, monitor) = list_source(reader.clone(), config, allowed).unwrap();
        Self {
            film: Film { p },
            monitor,
            reader,
            site,
            server: Some(server),
        }
    }
}
fn small() -> Config {
    Config {
        queue_bytes: 1,
        ..Config::new()
    }
}
fn whole(kind: &str) -> Vec<Sample> {
    let s = Session::new(Script::vod(kind), Config::new());
    s.info().unwrap();
    s.drain().0
}

fn describe(film: &Film) -> impl PartialEq + std::fmt::Debug + use<> {
    let i = film.info().unwrap();
    let tracks = (0..i.track_count).map(|n| {
        let t = film.track(n);
        let size = (t.width, t.height, t.sample_rate, t.channels);
        (
            t.kind,
            t.codec,
            t.packaging,
            t.start,
            t.extradata_size,
            size,
        )
    });
    (
        (i.landed_us, i.list_position_us, i.duration_us),
        tracks.collect::<Vec<_>>(),
    )
}

#[test]
fn same_film_as_over_calls() {
    let films: [fn() -> Script; 5] = [
        || Script::vod("fmp4"),
        || Script::vod("ts"),
        || Script::film("fmp4"),
        || Script::film("mpegts"),
        || sound::sound(false),
    ];
    for (n, script) in films.into_iter().enumerate() {
        for start_us in [0, 2_500_000] {
            let config = Config {
                start_us,
                ..Config::new()
            };
            let separate = Config {
                flags: SEPARATE_AUDIO,
                ..config
            };
            let calls = Session::new(script(), separate);
            let online = Online::plain(script(), config);
            assert_eq!(describe(&online), describe(&calls), "{n} {start_us}");
            assert_eq!(online.drain(), calls.drain(), "{n} {start_us}");
            let base = calls.window().unwrap().oldest_us;
            for (target, tolerance) in [(1_500_000, 0), (4_500_000, 1_000_000), (0, 0)] {
                let landed = calls.seek(base + target, tolerance);
                assert_eq!(online.seek(base + target, tolerance), landed);
                assert_eq!(online.drain(), calls.drain(), "{n} {start_us} {target}");
            }
        }
    }
}

/// HLS-D52. FFmpeg puts all sound of a segment behind all its pictures, and a player needs both to begin. It gets
/// them although most of the segment is still to come.
#[test]
fn opens_before_the_sound_of_the_segment_is_there() {
    let far = || {
        let mut script = Script::vod("fmp4");
        for n in 0..3 {
            let bytes = script.files.get_mut(&format!("seg{n}.m4s")).unwrap();
            *bytes = far_sound::far_sound(bytes, 600 << 10).0;
        }
        script
    };
    let gate = Arc::new(far_sound::Gate::default());
    let holding = gate.clone();
    let (held, sound) = far_sound::far_sound(&Script::vod("fmp4").files["seg0.m4s"], 600 << 10);
    let answer: Answer = Box::new(move |name, _, request, out| {
        let segment = name == "seg0.m4s" && !request.contains("range:");
        segment.then(|| holding.answer(&held, &sound, out))
    });
    let online = Online::new(far(), Config::new(), answer);
    let start = Instant::now();
    online.info().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    let start = online.track(1).start;
    gate.open();
    let by_track = |film: &Film| {
        let (all, end) = film.drain();
        let (pictures, sound): (Vec<_>, Vec<_>) = all.into_iter().partition(|s| s.0 == 0);
        (pictures, sound, end)
    };
    let all = by_track(&online);
    assert_eq!(all.1[0].2, start);
    let calls = Session::new(far(), Config::new());
    calls.info().unwrap();
    assert!(all == by_track(&calls));
}

#[test]
fn counters_after_the_end() {
    let answer: Answer = Box::new(|name, _, _, _| {
        if name == "index.m3u8" {
            thread::sleep(Duration::from_millis(100));
        }
        None
    });
    let online = Online::new(Script::vod("fmp4"), Config::new(), answer);
    let i = online.info().unwrap();
    assert!((100..5000).contains(&i.open_playlist_ms));
    assert!((i.open_playlist_ms..5000).contains(&i.open_first_packet_ms));
    assert_eq!(online.drain().1, END);
    let monitor = online.monitor.clone();
    let mut names = online.site.names();
    names.sort();
    let files = ["index.m3u8", "init.mp4", "seg0.m4s", "seg1.m4s", "seg2.m4s"];
    assert_eq!(names, files);
    drop(online);
    let stats = monitor.stats();
    let script = Script::vod("fmp4");
    let bytes: usize = files.iter().map(|&f| script.files[f].len()).sum();
    assert_eq!((stats.requests, stats.bytes_received), (5, bytes as u64));
    assert_eq!((stats.buffered_bytes, monitor.last_error()), (0, None));
    assert!(stats.download_time > Duration::ZERO);
}

/// A target of one second, so that the list is due again after half a second.
fn quick(list: Vec<u8>) -> Vec<u8> {
    let list = String::from_utf8(list).unwrap();
    list.replace("DURATION:2", "DURATION:1").into_bytes()
}

#[test]
fn growing_and_sliding_lists() {
    let mut script = Script::vod("fmp4");
    let empty = quick(script.growing(0));
    let first = quick(script.growing(1));
    let last = quick(script.growing(3));
    let ended = [&last[..], b"#EXT-X-ENDLIST\n"].concat();
    script.lists = [empty, first.clone(), first, last, ended].into();
    let online = Online::plain(script, Config::new());
    assert_eq!(online.info().unwrap().duration_us, i64::MIN);
    assert_eq!(online.drain(), (whole("fmp4"), END));

    let slide = || {
        let mut script = Script::film("fmp4");
        for end in [5, 8, 11] {
            script.slide(end, false);
        }
        script.slide(14, true);
        script
    };
    let live = Config {
        flags: LIVE,
        ..Config::new()
    };
    let calls = Session::new(slide(), live);
    let online = Online::plain(slide(), live);
    assert_eq!(describe(&online), describe(&calls));
    assert_eq!(online.drain(), calls.drain());
    assert_eq!(online.window().unwrap().flags, ENDED);

    // A paused film goes on asking.
    let online = Online::plain(
        slide(),
        Config {
            flags: LIVE,
            ..small()
        },
    );
    online.info().unwrap();
    let start = Instant::now();
    while online.window().unwrap().flags & ENDED == 0 {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        online
            .site
            .names()
            .iter()
            .filter(|n| n.contains("m3u8"))
            .count(),
        4
    );
}

#[test]
fn login_and_new_headers() {
    let logins = Arc::new(AtomicUsize::new(0));
    let count = logins.clone();
    let answer: Answer = Box::new(|name, _, request, out| {
        let old = name.starts_with("seg") && request.contains("x-session: one");
        old.then(|| status(out, 401, ""))
    });
    let online = Online::prepared(Script::vod("fmp4"), small(), answer, |reader| {
        let me = Arc::downgrade(reader);
        reader.on_login(Duration::from_secs(5), move |_| {
            count.fetch_add(1, SeqCst);
            let headers = vec![("X-Session".into(), "two".into())];
            me.upgrade().unwrap().set_headers(headers);
        });
    });
    online.info().unwrap();
    let headers = vec![("X-Session".into(), "three".into())];
    online.reader.set_headers(headers);
    assert_eq!(online.drain(), (whole("fmp4"), END));
    assert_eq!(logins.load(SeqCst), 1);
    let log = online.site.log.lock().unwrap();
    assert!(log.iter().all(|a| a.text.contains("x-session: ")));
    let last = log.iter().find(|a| a.name == "seg2.m4s").unwrap();
    assert!(last.text.contains("x-session: three"));
}

#[test]
fn refused_addresses() {
    let foreign = Arc::new(AtomicUsize::new(0));
    let count = foreign.clone();
    let other = Server::new(None, move |_, out| {
        count.fetch_add(1, SeqCst);
        status(out, 404, "")
    });
    let mut script = Script::vod("fmp4");
    let list = String::from_utf8(script.files["index.m3u8"].clone()).unwrap();
    let list = list.replace("seg1.m4s", &other.url);
    script.lists.push_back(list.into_bytes());
    let online = Online::plain(script, Config::new());
    online.info().unwrap();
    let (packets, end) = online.drain();
    assert_eq!(end, UNSUPPORTED);
    assert!(!packets.is_empty());
    assert_eq!(foreign.load(SeqCst), 0);

    // The first address too.
    let client = HttpClient::new(&HttpClientConfig::default()).unwrap();
    let reader = Arc::new(SharedReader::new(&client, HttpConfig::new(&other.url)));
    let (p, monitor) = list_source(reader, Config::new(), |_| false).unwrap();
    assert_eq!(Film { p }.info().err(), Some(UNSUPPORTED));
    assert_eq!((foreign.load(SeqCst), monitor.stats().requests), (0, 0));

    let reader = Arc::new(SharedReader::new(
        &client,
        HttpConfig::new("not an address"),
    ));
    let config = Config {
        flags: 4,
        ..Config::new()
    };
    assert_eq!(
        list_source(reader.clone(), config, |_| true).err(),
        Some(ARG)
    );
    let (p, _) = list_source(reader, Config::new(), |_| true).unwrap();
    assert_eq!(Film { p }.info().err(), Some(UNSUPPORTED));
}

/// A server that wants to be asked later, and one that cuts a segment.
#[test]
fn busy_server_and_cut_segment() {
    let answer: Answer = Box::new(|name, before, _, out| match (name, before) {
        ("seg1.m4s", 0) => Some(status(out, 503, "Retry-After: 1\r\n")),
        ("seg2.m4s", 0) => {
            let bytes = &Script::vod("fmp4").files[name];
            let n = bytes.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n");
            Some(out.write_all(&[head.as_bytes(), &bytes[..n / 2]].concat()))
        }
        _ => None,
    });
    let online = Online::new(Script::vod("fmp4"), Config::new(), answer);
    online.info().unwrap();
    assert_eq!(online.drain(), (whole("fmp4"), END));
    let log = online.site.log.lock().unwrap();
    let of = |name| log.iter().filter(|a| a.name == name).collect::<Vec<_>>();
    let busy = of("seg1.m4s");
    assert_eq!(busy.len(), 2);
    assert!(busy[1].at - busy[0].at >= Duration::from_millis(900));
    let cut = of("seg2.m4s");
    let half = Script::vod("fmp4").files["seg2.m4s"].len() / 2;
    assert_eq!(cut.len(), 2);
    assert!(cut[1].text.contains(&format!("range: bytes={half}-\r\n")));
}

/// The files are at another host, where the first answer for each is cut. Whoever asks again begins at
/// the server, which wants its login every time.
#[test]
fn a_cut_after_a_redirect() {
    // Whole files, and then the byte ranges of one.
    for (ranges, moved) in [
        (false, "seg"),
        (false, "m3u8"),
        (true, "m4s"),
        (true, "m3u8"),
    ] {
        let script = || match ranges {
            false => Script::vod("fmp4"),
            true => Script::film("fmp4"),
        };
        let files = script().files;
        let asked = Mutex::new(Vec::<String>::new());
        let other = Server::new(None, move |request, out| {
            if request.contains("x-session") {
                return status(out, 500, "");
            }
            let name = request.split_whitespace().nth(1).unwrap();
            let name = name.trim_start_matches('/').to_owned();
            let mut answer = Vec::new();
            range(request, &files[&name], &mut answer)?;
            let mut asked = asked.lock().unwrap();
            if !asked.contains(&name) {
                answer.truncate(answer.len() - 100);
                asked.push(name);
            }
            out.write_all(&answer)
        });
        let base = other.url.trim_end_matches("file").to_owned();
        let to = base.clone();
        let answer: Answer = Box::new(move |name, _, request, out| {
            if !request.contains("x-session: one") {
                return Some(status(out, 401, ""));
            }
            let place = format!("Location: {to}{name}\r\n");
            name.contains(moved).then(|| status(out, 302, &place))
        });
        let online = Online::beside(script(), Config::new(), answer, |_| {}, Some(base));
        let calls = Session::new(script(), Config::new());
        assert_eq!(describe(&online), describe(&calls), "{moved}");
        assert_eq!(online.drain(), calls.drain(), "{moved}");
    }
}

/// For a while another host has the newer lists and their files. The server still wants its login.
#[test]
fn a_live_list_that_moves_and_comes_back() {
    let slide = |ends: &[usize]| {
        let mut script = Script::film("fmp4");
        for &end in ends {
            script.slide(end, end == 14);
        }
        script
    };
    let away = Mutex::new(slide(&[8, 11]));
    let other = Server::new(None, move |request, out| {
        if request.contains("x-session") {
            return status(out, 500, "");
        }
        let name = request.split_whitespace().nth(1).unwrap();
        let mut away = away.lock().unwrap();
        let bytes = match name.trim_start_matches('/') {
            "index.m3u8" => away.lists.pop_front().unwrap(),
            name => away.files[name].clone(),
        };
        drop(away);
        range(request, &bytes, out)
    });
    let base = other.url.trim_end_matches("file").to_owned();
    let place = format!("Location: {base}index.m3u8\r\n");
    let answer: Answer = Box::new(move |name, before, request, out| {
        if !request.contains("x-session: one") {
            return Some(status(out, 401, ""));
        }
        let moved = name == "index.m3u8" && matches!(before, 1 | 2);
        moved.then(|| status(out, 302, &place))
    });
    let live = Config {
        flags: LIVE,
        ..Config::new()
    };
    let online = Online::beside(slide(&[5, 14]), live, answer, |_| {}, Some(base));
    let calls = Session::new(slide(&[5, 8, 11, 14]), live);
    assert_eq!(describe(&online), describe(&calls));
    assert_eq!(online.drain(), calls.drain());
}

#[cfg(debug_assertions)]
#[test]
fn an_outage_in_the_middle() {
    let online = Online::plain(Script::vod("fmp4"), small());
    online.info().unwrap();
    online.reader.set_outage(true);
    thread::scope(|scope| {
        let rest = scope.spawn(|| online.drain());
        thread::sleep(Duration::from_millis(700));
        assert!(!rest.is_finished());
        assert_eq!(online.state().status, OK);
        online.reader.set_outage(false);
        assert_eq!(rest.join().unwrap(), (whole("fmp4"), END));
    });
    assert_eq!(online.monitor.last_error(), None);
}

#[test]
fn errors_and_what_comes_after() {
    let broken = Arc::new(AtomicBool::new(true));
    let still = broken.clone();
    let answer: Answer = Box::new(move |name, _, _, out| {
        (name == "seg1.m4s" && still.load(SeqCst)).then(|| status(out, 404, ""))
    });
    let mut online = Online::new(Script::vod("fmp4"), Config::new(), answer);
    let i = online.info().unwrap();
    let (packets, end) = online.drain();
    assert!(!packets.is_empty());
    assert_eq!((end, online.state().net_error), (NETWORK, 404));
    assert_eq!(online.monitor.last_error(), Some(HttpErrorKind::NotFound));
    broken.store(false, SeqCst);
    let calls = Session::new(Script::vod("fmp4"), Config::new());
    calls.info().unwrap();
    for film in [&*online, &*calls] {
        assert_eq!(film.seek(i.landed_us, 0), Ok(i.landed_us));
    }
    assert_eq!(online.drain(), calls.drain());
    assert_eq!(
        (online.state().net_error, online.monitor.last_error()),
        (0, None)
    );

    // Nobody answers any more.
    let url = online
        .server
        .take()
        .unwrap()
        .url
        .replace("/file", "/index.m3u8");
    let client = HttpClient::new(&HttpClientConfig::default()).unwrap();
    let config = HttpConfig {
        open_retry: Some(RetryPolicy {
            total_window_ms: 200,
            ..RetryPolicy::default()
        }),
        ..HttpConfig::new(url)
    };
    let reader = Arc::new(SharedReader::new(&client, config));
    let (p, _) = list_source(reader, Config::new(), |_| true).unwrap();
    let film = Film { p };
    assert_eq!(film.info().err(), Some(NETWORK));
    let unreachable = -i64::from(HUITZIL_HTTP_UNREACHABLE);
    assert_eq!(film.state().net_error, unreachable);
}

/// Whoever waits for a segment, or for the next try, stops at once.
#[test]
fn waits_end_at_once() {
    fn soon<T>(f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = f();
        let took = start.elapsed();
        assert!(took < Duration::from_secs(1), "{took:?}");
        result
    }
    for busy in [false, true] {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let hold = gate.clone();
        let answer: Answer = Box::new(move |name, _, _, out| {
            if name != "seg2.m4s" {
                return None;
            }
            if busy {
                return Some(status(out, 503, "Retry-After: 9\r\n"));
            }
            let limit = Duration::from_secs(10);
            let open = hold.0.lock().unwrap();
            drop(hold.1.wait_timeout_while(open, limit, |open| !*open));
            None
        });
        let online = Online::new(Script::vod("fmp4"), Config::new(), answer);
        let i = online.info().unwrap();
        let wait = || {
            let start = Instant::now();
            while online.state().queued_bytes != 0 {
                let _ = sample(online.read().unwrap());
            }
            while !online.site.names().contains(&"seg2.m4s".to_owned()) {
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait();
        let landed = soon(|| online.seek(i.landed_us, 0));
        assert_eq!(landed, Ok(i.landed_us));
        wait();
        thread::scope(|scope| {
            let read = scope.spawn(|| {
                loop {
                    match online.read() {
                        Ok(p) => drop(sample(p)),
                        Err(code) => return code,
                    }
                }
            });
            thread::sleep(Duration::from_millis(50));
            soon(|| {
                online.cancel();
                assert_eq!(read.join().unwrap(), CANCELLED);
            });
        });
        assert_eq!(online.window().err(), Some(CANCELLED));
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
    }
}

#[test]
fn cancelled_and_moved_at_any_time() {
    for n in 0..60 {
        let online = Online::plain(Script::vod("fmp4"), small());
        // Some end while they open.
        thread::sleep(Duration::from_micros(n * 397 % 9000));
        let monitor = online.monitor.clone();
        if n % 3 != 0 {
            online.info().unwrap();
            thread::scope(|scope| {
                let seek = scope.spawn(|| online.seek(4_500_000, 0));
                thread::sleep(Duration::from_micros(n * 131 % 3000));
                if n % 3 == 1 {
                    online.cancel();
                }
                let landed = seek.join().unwrap();
                assert!(
                    landed.is_ok() || (n % 3 == 1 && landed == Err(CANCELLED)),
                    "{landed:?}"
                );
            });
        }
        drop(online);
        // The film's last thread closes everything that was still under way.
        let start = Instant::now();
        while monitor.stats().buffered_bytes != 0 {
            assert!(start.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(1));
        }
    }
}
