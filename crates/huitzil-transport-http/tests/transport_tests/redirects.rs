// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Hop {
    config: bool,
    provider: bool,
    auth: bool,
    cookie: bool,
    agent: bool,
}

impl Hop {
    pub(super) fn observe(&mut self, key: &str, value: &str) {
        match key.to_ascii_lowercase().as_str() {
            "x-app" => self.config = true,
            "x-token" => self.provider = true,
            "authorization" => self.auth = true,
            "cookie" => self.cookie = true,
            "user-agent" => self.agent = value == "reader-test",
            _ => {}
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Script {
    hops: Arc<Mutex<Vec<Hop>>>,
    routes: Arc<Mutex<Vec<(String, u16, String)>>>,
}

impl Script {
    fn route(&self, from: &str, status: u16, to: &str) {
        self.routes
            .lock()
            .unwrap()
            .push((from.into(), status, to.into()));
    }

    pub(super) fn respond(
        &self,
        stream: &mut TcpStream,
        first: &str,
        hop: Hop,
    ) -> std::io::Result<bool> {
        self.hops.lock().unwrap().push(hop);
        let mut parts = first.split_whitespace();
        assert_eq!(parts.next(), Some("GET"));
        let path = parts.next().unwrap();
        for (from, status, to) in self.routes.lock().unwrap().iter() {
            if path == from {
                write!(
                    stream,
                    "HTTP/1.1 {status} Redirect\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn check(&self, count: usize, trusted: bool) {
        self.check_first(count, if trusted { count } else { 0 });
    }

    /// Only the first `with_headers` hops may carry the app's headers.
    fn check_first(&self, count: usize, with_headers: usize) {
        let hops = self.hops.lock().unwrap();
        assert_eq!(hops.len(), count);
        for (i, hop) in hops.iter().enumerate() {
            let trusted = i < with_headers;
            assert_eq!(hop.config, trusted, "configured header");
            assert_eq!(hop.provider, trusted, "provider header");
            assert_eq!(hop.auth, trusted);
            assert_eq!(hop.cookie, trusted);
            assert!(hop.agent);
        }
    }
}

#[derive(Default)]
struct Provider(AtomicUsize);
impl AuthProvider for Provider {
    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("X-Token".into(), "test".into()),
            ("Authorization".into(), "test".into()),
        ]
    }
    fn refresh(&self) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        true
    }
}

fn server() -> (ServerBehavior, Script) {
    let mut b = ServerBehavior::new(synthetic_data(128 * 1024));
    let script = Script::default();
    b.redirects = Some(script.clone());
    (b, script)
}

fn config(s: &TestServer) -> HttpConfig {
    let mut cfg = HttpConfig::new(s.url());
    cfg.headers = vec![
        ("X-App".into(), "test".into()),
        ("Cookie".into(), "test".into()),
        ("uSeR-AgEnT".into(), "reader-test".into()),
    ];
    cfg.auth = Some(Arc::new(Provider::default()));
    cfg.retry = fast_retry();
    cfg.reuse_open_response = false;
    cfg.warm_open_connection = false;
    cfg.prefetch_blocks = 0;
    cfg.open_probe_bytes = 8192;
    cfg
}

#[test]
fn redirect_filters_app_headers() {
    let (b, foreign) = server();
    let target = TestServer::start(b);
    let (a, original) = server();
    original.route("/media", 302, &target.url());
    let source = TestServer::start(a);
    let _src = HttpSource::open(config(&source), Mode::Auto).unwrap();
    original.check(1, true);
    foreign.check(1, false);
}

#[test]
fn headers_stay_off_after_leaving_the_origin() {
    let (b, foreign) = server();
    let target = TestServer::start(b);
    let (a, original) = server();
    let source = TestServer::start(a);
    original.route("/media", 301, "dir/a");
    original.route("/dir/a", 302, "../next?first#ignored");
    original.route("/next?first", 303, "?second");
    original.route("/next?second", 307, &target.url());
    foreign.route("/media", 308, &format!("{}/end", source.url()));
    let _src = HttpSource::open(config(&source), Mode::Progressive).unwrap();
    original.check_first(5, 4);
    foreign.check(1, false);
}

#[test]
fn redirect_loop_stops_without_disclosing_location() {
    let (a, original) = server();
    original.route("/media", 302, "/loop?private-value");
    original.route("/loop?private-value", 302, "/loop?private-value");
    let source = TestServer::start(a);
    let err = HttpSource::open(config(&source), Mode::Auto).err().unwrap();
    assert!(!err.to_string().contains("private-value"));
    original.check(11, true);
}

#[test]
fn redirected_401_never_refreshes_origin() {
    let (mut b, foreign) = server();
    b.always_401 = true;
    let target = TestServer::start(b);
    let (a, original) = server();
    let source = TestServer::start(a);
    let auth = Arc::new(Provider::default());
    let mut cfg = config(&source);
    cfg.auth = Some(auth.clone());
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    original.route("/media", 307, &target.url());
    assert!(src.read_at(65536, &mut [0]).is_err());
    assert_eq!(
        src.monitor().last_error(),
        Some(HttpErrorKind::Unauthorized)
    );
    assert_eq!(auth.0.load(Ordering::SeqCst), 0);
    foreign.check(1, false);
}

#[test]
fn redirect_block_and_reconnect_start_at_original_url() {
    let (mut b, foreign) = server();
    let (mut a, original) = server();
    a.etag = Some("\"v1\"".into());
    b.etag = a.etag.clone();
    b.drop_after_bytes = Some(4096);
    let target = TestServer::start(b.clone());
    let source = TestServer::start(a);
    let mut cfg = config(&source);
    cfg.block_size = 8192;
    let mut src = HttpSource::open(cfg, Mode::Auto).unwrap();
    original.route("/media", 308, &target.url());
    assert_eq!(src.read_at(8192, &mut [0; 8192]).unwrap(), 8192);
    b.drop_times.store(1, Ordering::SeqCst);
    src.hint(TransportHint::Sequential);
    let mut pos = 16384;
    let mut buf = [0; 8192];
    while pos < b.data.len() {
        let n = src.read_at(pos as u64, &mut buf).unwrap();
        assert_ne!(n, 0);
        assert_eq!(&buf[..n], &b.data[pos..pos + n]);
        pos += n;
    }
    assert_eq!(src.stats().reconnects, 1);
    assert_eq!(b.seen_if_range.lock().unwrap().as_deref(), Some("\"v1\""));
    assert_eq!(
        *b.seen_ranges.lock().unwrap(),
        ["bytes=8192-16383", "bytes=16384-", "bytes=20480-"].map(|v| Some(v.into()))
    );
    original.check(4, true);
    foreign.check(3, false);
}

#[test]
fn redirect_spare_and_suffix_filter_app_headers() {
    for tail in [0, 8192] {
        let (b, foreign) = server();
        let target = TestServer::start(b.clone());
        let (a, original) = server();
        let source = TestServer::start(a);
        original.route("/media", 302, &target.url());
        let mut cfg = config(&source);
        cfg.reuse_open_response = true;
        cfg.warm_open_connection = true;
        cfg.open_tail_bytes = tail;
        let _src = HttpSource::open(cfg, Mode::Auto).unwrap();
        wait_for_cache(|| foreign.hops.lock().unwrap().len() >= 2);
        original.check(2, true);
        foreign.check(2, false);
        let expected = if tail == 0 {
            "bytes=0-0"
        } else {
            "bytes=-8192"
        };
        assert!(
            b.seen_ranges
                .lock()
                .unwrap()
                .contains(&Some(expected.into()))
        );
    }
}

#[test]
fn redirected_shared_login_stays_off() {
    let (mut b, _) = server();
    b.always_401 = true;
    let target = TestServer::start(b);
    let (a, original) = server();
    let source = TestServer::start(a);
    original.route("/media", 307, &target.url());
    let r = huitzil_transport_http::SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        config(&source),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    r.on_login(Duration::ZERO, move |_| {
        count.fetch_add(1, Ordering::Relaxed);
    });
    assert_eq!(r.open(), Err(HttpErrorKind::Unauthorized));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[test]
fn own_redirect_filters_headers() {
    let (b, foreign) = server();
    let target = TestServer::start(b);
    let (a, original) = server();
    original.route("/media", 302, &target.url());
    let source = TestServer::start(a);
    let mut cfg = config(&source);
    cfg.own_connections = true;
    cfg.warm_open_connection = false;
    cfg.headers.extend(Provider::default().headers());
    let r = huitzil_transport_http::SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        cfg,
    );
    r.open().unwrap();
    r.read_at(100000, &mut [0]).unwrap();
    wait_for_cache(|| foreign.hops.lock().unwrap().len() >= 2);
    original.check(2, true);
    foreign.check(2, false);
}

#[test]
fn final_url_after_relative_redirect() {
    let (behavior, script) = server();
    script.route("/media", 302, "folder/list?query");
    let server = TestServer::start(behavior);
    for mode in [Mode::Auto, Mode::Progressive] {
        let source = HttpSource::open(config(&server), mode).unwrap();
        assert_eq!(
            source.final_url(),
            server.url().replace("/media", "/folder/list?query")
        );
    }
}

#[test]
fn shared_part_follows_origin_policy() {
    let (b, foreign) = server();
    let target = TestServer::start(b);
    let (a, original) = server();
    original.route("/media", 302, &target.url());
    let source = TestServer::start(a);
    let reader = huitzil_transport_http::SharedReader::new(
        &HttpClient::new(&Default::default()).unwrap(),
        config(&source),
    );
    for url in [source.url(), target.url()] {
        let part = reader
            .part(
                &url,
                Mode::Progressive,
                true,
                huitzil_transport_http::Interrupter::new(),
            )
            .unwrap();
        let stats = part.monitor();
        let opened = part.open().unwrap();
        assert!(!opened.part_trusted());
        assert_eq!(stats.stats().requests, 1);
    }
    let hops = original.hops.lock().unwrap();
    assert!(hops[0].config && hops[0].agent && hops[0].cookie);
    let hops = foreign.hops.lock().unwrap();
    assert_eq!(hops.len(), 2);
    assert!(hops.iter().all(|h| !h.config && h.agent && !h.cookie));
}

/// Every try starts at the first address, and that one gets the login each time.
#[test]
fn a_part_that_asks_again_shows_its_login_again() {
    let cut = |b: &mut ServerBehavior| {
        b.drop_after_bytes = Some(4096);
        b.drop_times.store(1, Ordering::Release);
    };
    let busy = |b: &mut ServerBehavior| b.fail_503_times.store(1, Ordering::Release);
    let blocks = |_: &mut ServerBehavior| {};
    for (mode, trouble) in [
        (Mode::Progressive, &cut as &dyn Fn(&mut ServerBehavior)),
        (Mode::Progressive, &busy),
        (Mode::Auto, &busy),
        (Mode::Auto, &blocks),
    ] {
        let (mut b, foreign) = server();
        trouble(&mut b);
        let target = TestServer::start(b.clone());
        let (a, original) = server();
        original.route("/media", 302, &target.url());
        let source = TestServer::start(a);
        let mut cfg = config(&source);
        cfg.block_size = 32 << 10;
        cfg.headers.extend(Provider::default().headers());
        let client = HttpClient::new(&Default::default()).unwrap();
        let reader = huitzil_transport_http::SharedReader::new(&client, cfg);
        let interrupter = huitzil_transport_http::Interrupter::new();
        let mut part = reader.part(&source.url(), mode, true, interrupter).unwrap();
        part.resume_after_cut();
        let mut part = part.open().unwrap();
        let mut got = vec![0; b.data.len()];
        let mut at = 0;
        while at < got.len() {
            let n = part.read_at(at as u64, &mut got[at..]).unwrap();
            assert_ne!(n, 0);
            at += n;
        }
        assert!(got == *b.data);
        assert!(!part.part_trusted());
        let asked = original.hops.lock().unwrap().len();
        assert!(asked > 1);
        original.check(asked, true);
        foreign.check(asked, false);
    }
}

/// Only a part whose own address came from another host never shows it.
#[test]
fn a_restricted_part_never_shows_its_login() {
    let (b, script) = server();
    b.fail_503_times.store(1, Ordering::Release);
    let source = TestServer::start(b);
    let mut cfg = config(&source);
    cfg.headers.extend(Provider::default().headers());
    let client = HttpClient::new(&Default::default()).unwrap();
    let reader = huitzil_transport_http::SharedReader::new(&client, cfg);
    assert!(reader.shows_login_to(&source.url().replace("/media", "/other?a")));
    assert!(!reader.shows_login_to("http://other.test/media"));
    assert!(!reader.shows_login_to("media"));
    let interrupter = huitzil_transport_http::Interrupter::new();
    let part = reader.part(&source.url(), Mode::Progressive, true, interrupter);
    let part = part.unwrap();
    part.restrict_origin();
    assert!(!part.open().unwrap().part_trusted());
    script.check(2, false);
}
