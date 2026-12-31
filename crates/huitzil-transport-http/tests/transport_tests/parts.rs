// SPDX-License-Identifier: MPL-2.0
//! HTTP-D116: a part whose answer was cut goes on with the first byte that is missing. The same over
//! HTTP/2 is in `h2::tests::reader::parts`.
use super::*;
use huitzil_transport_http::{Interrupter, SharedReader, TransportMonitor};

const SIZE: usize = 300_000;
const CUT: usize = 70_001;

fn data(size: usize) -> Vec<u8> {
    (0..size).map(|n| (n ^ (n >> 9)) as u8).collect()
}

/// The first `times` answers stop after `CUT` bytes.
fn cut(times: usize) -> ServerBehavior {
    let mut b = ServerBehavior::new(data(SIZE));
    b.drop_after_bytes = Some(CUT);
    b.drop_times.store(times, Ordering::Release);
    b
}

struct Part {
    reader: Arc<SharedReader>,
    source: HttpSource,
    monitor: TransportMonitor,
    interrupter: Interrupter,
}

fn open_with(server: &TestServer, retry: RetryPolicy) -> Part {
    let mut cfg = HttpConfig::new(server.url());
    cfg.retry = retry;
    let client = HttpClient::new(&Default::default()).unwrap();
    let reader = Arc::new(SharedReader::new(&client, cfg));
    let interrupter = Interrupter::new();
    let mut part = reader
        .part(&server.url(), Mode::Progressive, true, interrupter.clone())
        .unwrap();
    part.resume_after_cut();
    Part {
        reader,
        monitor: part.monitor(),
        source: part.open().unwrap(),
        interrupter,
    }
}
fn open(server: &TestServer) -> Part {
    open_with(server, fast_retry())
}

impl Part {
    /// Everything up to the end or the error.
    fn rest(&mut self, at: usize) -> (Vec<u8>, Option<IoError>) {
        let (mut all, mut chunk) = (Vec::new(), [0; 7919]);
        loop {
            match self.source.read_at((at + all.len()) as u64, &mut chunk) {
                Ok(0) => return (all, None),
                Ok(n) => all.extend_from_slice(&chunk[..n]),
                Err(e) => return (all, Some(e)),
            }
        }
    }
}

fn ranges(b: &ServerBehavior) -> Vec<Option<String>> {
    b.seen_ranges.lock().unwrap().clone()
}

#[test]
fn a_cut_part_asks_only_for_the_rest() {
    let mut b = cut(2);
    b.etag = Some("\"one\"".into());
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let from = |n: usize| Some(format!("bytes={n}-"));
    assert_eq!(ranges(&b), [None, from(CUT), from(2 * CUT)]);
    let tag = b.seen_if_range.lock().unwrap().clone();
    assert_eq!(tag.as_deref(), Some("\"one\""));
    let stats = part.monitor.stats();
    assert_eq!((stats.bytes_received, stats.reconnects), (SIZE as u64, 2));
    assert_eq!(part.monitor.last_error(), None);
}

/// A playlist may have changed since, so whoever reads one has to ask for all of it again.
#[test]
fn a_part_goes_on_only_if_it_may() {
    let b = cut(1);
    let s = TestServer::start(b.clone());
    let client = HttpClient::new(&Default::default()).unwrap();
    let reader = SharedReader::new(&client, HttpConfig::new(s.url()));
    let part = reader
        .part(&s.url(), Mode::Progressive, true, Interrupter::new())
        .unwrap();
    let monitor = part.monitor();
    let mut part = Part {
        reader: Arc::new(reader),
        source: part.open().unwrap(),
        monitor,
        interrupter: Interrupter::new(),
    };
    assert_eq!(part.rest(0).0, b.data[..CUT]);
    let lost = HttpErrorKind::StreamLost { at: CUT as u64 };
    assert_eq!(part.monitor.last_error(), Some(lost));
    assert_eq!(s.requests(), 1);
}

/// A server that makes its segments as they are asked for may know neither ranges nor the length.
#[test]
fn without_ranges_the_beginning_is_passed_over() {
    let mut b = cut(2);
    b.range_supported = false;
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let received = part.monitor.stats().bytes_received;
    // The second answer ends where the first one did.
    assert_eq!(received, (SIZE + 2 * CUT) as u64);
}

#[test]
fn a_part_without_a_length_goes_on() {
    let mut b = ServerBehavior::new(data(SIZE));
    b.chunked_cut_after_bytes = Some(CUT);
    b.chunked_cut_times.store(2, Ordering::Release);
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.source.size(), None);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    // Only the end mark was missing.
    let mut b = ServerBehavior::new(data(CUT));
    b.chunked_cut_after_bytes = Some(CUT);
    b.chunked_cut_times.store(1, Ordering::Release);
    let s = TestServer::start(b.clone());
    assert_eq!(open(&s).rest(0), (b.data.to_vec(), None));
    assert_eq!(s.requests(), 2);
}

/// Such an answer doesn't say that the file ends with it.
#[test]
fn a_rest_that_comes_in_pieces_is_not_the_end() {
    let mut b = ServerBehavior::new(data(SIZE));
    b.chunked_cut_after_bytes = Some(CUT);
    b.chunked_cut_times.store(1, Ordering::Release);
    b.unknown_total = true;
    b.range_cap = Some(50_000);
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let from = |n: usize| Some(format!("bytes={n}-"));
    let places = [
        CUT,
        CUT + 50_000,
        CUT + 100_000,
        CUT + 150_000,
        CUT + 200_000,
    ];
    assert_eq!(ranges(&b)[1..6], places.map(from));
    assert_eq!(ranges(&b)[6..], [from(SIZE)]);
    // Only the cut was a failure.
    assert_eq!(part.monitor.stats().reconnects, 1);
}

/// Bytes of two files must not become one segment.
#[test]
fn another_file_at_the_same_address_is_an_error() {
    for ranged in [true, false] {
        let longer = |b: &mut ServerBehavior| {
            b.data_v2 = Some(Arc::new(data(SIZE + 1)));
            b.data_change_after = Some(1);
        };
        let tag = |b: &mut ServerBehavior| {
            b.etag = Some("\"one\"".into());
            b.etag_v2 = Some("\"two\"".into());
            b.etag_change_after = Some(1);
        };
        for change in [&longer as &dyn Fn(&mut ServerBehavior), &tag] {
            let mut b = cut(1);
            b.range_supported = ranged;
            change(&mut b);
            let s = TestServer::start(b.clone());
            let mut part = open(&s);
            let (got, error) = part.rest(0);
            assert!(got == b.data[..CUT] && error.is_some(), "{ranged}");
            let last = part.monitor.last_error();
            assert_eq!(last, Some(HttpErrorKind::SourceChanged), "{ranged}");
            assert_eq!(s.requests(), 2);
        }
    }
}

#[test]
fn a_range_from_another_place_is_an_error() {
    let mut b = cut(1);
    b.wrong_range_start_after = Some((1, 100));
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    assert_eq!(part.rest(0).0, b.data[..CUT]);
    let last = part.monitor.last_error();
    assert_eq!(last, Some(HttpErrorKind::UnexpectedRange));
}

/// First the server is busy, and then it doesn't take the old login any more.
#[test]
fn the_rest_waits_for_the_server_and_a_new_login() {
    let mut b = cut(1);
    let gate = Arc::new(AtomicBool::new(false));
    b.mid_body_stall_after = Some(1000);
    b.mid_body_stall_times.store(1, Ordering::Release);
    b.release_body = Some(gate.clone());
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    let reader = Arc::downgrade(&part.reader);
    part.reader.on_login(Duration::from_secs(5), move |_| {
        let login = vec![("Authorization".into(), "next".into())];
        reader.upgrade().unwrap().set_headers(login);
    });
    b.fail_503_times.store(2, Ordering::Release);
    *b.required_auth.lock().unwrap() = Some("next".into());
    gate.store(true, Ordering::Release);
    assert_eq!(part.rest(0), (b.data.to_vec(), None));
    let next = Some("next".to_owned());
    // Refused, then busy twice.
    let logins = [None, None, next.clone(), next.clone(), next];
    assert_eq!(*b.seen_auths.lock().unwrap(), logins);
}

#[test]
fn a_cut_part_gives_up_in_time_and_stays_lost() {
    let mut b = cut(1);
    b.fixed_status = Some(503);
    b.fixed_status_after = 1;
    let s = TestServer::start(b.clone());
    let mut part = open(&s);
    let (got, error) = part.rest(0);
    assert!(got == b.data[..CUT] && error.is_some());
    let last = Some(HttpErrorKind::RetryExhausted {
        last_status: Some(503),
    });
    assert_eq!(part.monitor.last_error(), last);
    let asked = s.requests();
    assert_eq!(part.rest(CUT), (Vec::new(), error));
    assert_eq!(s.requests(), asked);
}

/// HTTP-D57. The bytes that are here stay readable, an interrupt ends the wait, and the next read goes on.
#[cfg(any(debug_assertions, feature = "outage"))]
#[test]
fn a_part_survives_an_outage() {
    let mut b = ServerBehavior::new(data(SIZE));
    let gate = Arc::new(AtomicBool::new(false));
    b.mid_body_stall_after = Some(CUT);
    b.mid_body_stall_times.store(1, Ordering::Release);
    b.release_body = Some(gate.clone());
    let s = TestServer::start(b.clone());
    let mut part = open_with(&s, Default::default());
    wait_for_cache(|| part.monitor.stats().bytes_received == CUT as u64);
    part.reader.set_outage(true);
    gate.store(true, Ordering::Release);
    let mut got = vec![0; CUT];
    let mut at = 0;
    while at < CUT {
        at += part.source.read_at(at as u64, &mut got[at..]).unwrap();
    }
    let interrupter = part.interrupter.clone();
    let stop = thread::spawn(move || {
        thread::sleep(Duration::from_millis(600));
        let now = Instant::now();
        interrupter.interrupt();
        now
    });
    let read = part.source.read_at(CUT as u64, &mut [0]);
    assert_eq!(read, Err(IoError::Interrupted));
    assert!(stop.join().unwrap().elapsed() < Duration::from_millis(300));
    assert_eq!(s.requests(), 1);
    part.interrupter.rearm();
    part.reader.set_outage(false);
    let (rest, error) = part.rest(CUT);
    assert_eq!(error, None);
    got.extend(rest);
    assert!(got == *b.data);
    assert_eq!(ranges(&b), [None, Some(format!("bytes={CUT}-"))]);
}

/// Nobody waits for a part that was dropped, also not in the pause before the next try.
#[test]
fn a_dropped_part_asks_no_more() {
    let mut b = cut(1);
    b.fixed_status = Some(503);
    b.fixed_status_after = 1;
    let s = TestServer::start(b);
    let part = open_with(&s, Default::default());
    wait_for_cache(|| s.requests() == 2);
    let cancel = part.source.cancel_handle();
    drop(part);
    wait_for_cache(|| cancel.is_idle());
    let asked = s.requests();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(s.requests(), asked);
}
