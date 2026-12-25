// SPDX-License-Identifier: MPL-2.0
use super::*;

const TAIL: usize = 128 * 1024;

#[test]
fn open_tail_joins_index() {
    let b = ServerBehavior::new(synthetic_data(2 * 1024 * 1024 + 123));
    let (_server, mut src) = open(&b, |_| {});
    let offset = (b.data.len() - OPEN_G) as u64;
    src.hint(TransportHint::IndexAt {
        offset,
        len: OPEN_G as u64,
    });
    let mut buf = [0; 1];
    assert_eq!(src.read_at(offset, &mut buf).unwrap(), 1);
    assert_eq!(buf[0], b.data[offset as usize]);
    assert_eq!(src.stats().requests, 2);
    assert_eq!(src.stats().warmup_requests, 0);
    assert_eq!(src.stats().bytes_received, (OPEN_G + TAIL) as u64);
    assert_eq!(
        src.stats().cached_bytes,
        (OPEN_G + TAIL - 16384 + 123) as u64
    );
    assert!(
        b.seen_ranges
            .lock()
            .unwrap()
            .contains(&Some(format!("bytes=-{TAIL}")))
    );
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Fault {
    Status(u16),
    Start,
    Total,
    Etag,
    Modified,
    Short,
    Close,
    Redirect,
}

pub(super) fn fault_response(
    stream: &mut TcpStream,
    b: &ServerBehavior,
    fault: Fault,
) -> std::io::Result<()> {
    let total = b.data.len();
    let start = total - TAIL;
    let mut first = start;
    let mut size = total;
    let mut tag = "\"one\"";
    let mut date = "Mon, 01 Jan 2024 00:00:00 GMT";
    let mut count = TAIL;
    match fault {
        Fault::Status(status) => {
            return write!(
                stream,
                "HTTP/1.1 {status} response\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        Fault::Start => first -= 1,
        Fault::Total => size += 1,
        Fault::Etag => tag = "\"two\"",
        Fault::Modified => date = "Tue, 02 Jan 2024 00:00:00 GMT",
        Fault::Short => count = TAIL - 1,
        Fault::Close => return Ok(()),
        Fault::Redirect => {
            return write!(
                stream,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    }
    write!(
        stream,
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {first}-{}/{size}\r\nETag: {tag}\r\nLast-Modified: {date}\r\nContent-Length: {TAIL}\r\nConnection: close\r\n\r\n",
        total - 1
    )?;
    stream.write_all(&vec![0xff; count])
}

fn open(b: &ServerBehavior, configure: impl FnOnce(&mut HttpConfig)) -> (TestServer, HttpSource) {
    let server = TestServer::scripted(b.clone());
    let mut cfg = HttpConfig::new(server.url());
    cfg.open_tail_bytes = TAIL as u32;
    configure(&mut cfg);
    (server, HttpSource::open(cfg, Mode::Auto).unwrap())
}

fn read_index(src: &mut HttpSource, b: &ServerBehavior, len: usize) {
    let start = b.data.len() - len;
    let offset = start as u64;
    src.hint(TransportHint::IndexAt {
        offset,
        len: len as u64,
    });
    src.hint(TransportHint::WillRead {
        offset,
        len: len as u64,
        priority: HintPriority::Now,
    });
    let mut data = vec![0; len];
    let mut pos = 0;
    while pos < len {
        let n = src.read_at(offset + pos as u64, &mut data[pos..]).unwrap();
        assert_ne!(n, 0);
        pos += n;
    }
    assert_eq!(data, b.data[start..]);
}

#[test]
fn suffix_fallback_and_redirect() {
    use Fault::*;
    for fault in [
        Status(200),
        Status(401),
        Status(416),
        Status(503),
        Start,
        Total,
        Etag,
        Modified,
        Short,
        Close,
        Redirect,
    ] {
        let mut b = ServerBehavior::new(synthetic_data(24 * OPEN_G));
        b.suffix_fault = Some(fault);
        b.etag = Some("\"one\"".into());
        b.last_modified = Some("Mon, 01 Jan 2024 00:00:00 GMT".into());
        let auth = Arc::new(TestAuth {
            token: Default::default(),
            refresh_calls: AtomicUsize::new(0),
            allow_refresh: AtomicBool::new(true),
            refresh_delay: Duration::ZERO,
        });
        let (_server, mut src) = open(&b, |cfg| cfg.auth = Some(auth.clone()));
        read_index(&mut src, &b, OPEN_G);
        assert_eq!(auth.refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(src.monitor().last_error(), None);
        let ranges = b.seen_ranges.lock().unwrap();
        let fallback = ranges
            .iter()
            .flatten()
            .any(|r| !r.starts_with("bytes=-") && !r.starts_with("bytes=0-"));
        assert_eq!(fallback, !matches!(fault, Redirect), "{fault:?} {ranges:?}");
        assert_eq!(src.stats().retries, 0);
    }
}

#[test]
fn suffix_larger_index_and_short_files() {
    let b = ServerBehavior::new(synthetic_data(32 * OPEN_G));
    let (_server, mut src) = open(&b, |_| {});
    wait_for_cache(|| src.stats().cached_bytes == (OPEN_G + TAIL) as u64);
    read_index(&mut src, &b, TAIL + OPEN_G);
    assert_eq!(src.stats().requests, 3);
    assert_eq!(
        b.seen_ranges.lock().unwrap()[2],
        Some(format!("bytes={}-{}", 29 * OPEN_G, 30 * OPEN_G - 1))
    );
    for size in [123, OPEN_G, OPEN_G + 123, TAIL + 1] {
        let mut b = ServerBehavior::new(synthetic_data(size));
        b.await_second = true;
        let (_server, mut src) = open(&b, |cfg| cfg.open_tail_bytes = u32::MAX);
        assert_eq!(src.stats().bytes_received, size.min(OPEN_G) as u64);
        read_index(&mut src, &b, size);
        assert_eq!(src.stats().bytes_received, size as u64);
        assert!(
            b.seen_ranges
                .lock()
                .unwrap()
                .contains(&Some("bytes=-1048576".into()))
        );
    }
}

#[test]
fn suffix_in_flight() {
    for action in ["seek", "stall", "interrupt", "cancel", "drop"] {
        let b = ServerBehavior::new(synthetic_data(32 * OPEN_G));
        let release = Arc::new(AtomicBool::new(false));
        b.gates
            .lock()
            .unwrap()
            .push((b.data.len() - TAIL, release.clone()));
        let (_server, mut src) = open(&b, |cfg| cfg.stall_timeout_ms = 300);
        wait_for_cache(|| src.stats().bytes_received == (OPEN_G + 123) as u64);
        let monitor = src.monitor();
        let offset = (b.data.len() - OPEN_G) as u64;
        src.hint(TransportHint::IndexAt {
            offset,
            len: OPEN_G as u64,
        });
        match action {
            "drop" => drop(src),
            "interrupt" => {
                let interrupt = src.interrupter();
                interrupt.interrupt();
                assert_eq!(
                    src.read_at(offset, &mut [0]).unwrap_err(),
                    IoError::Interrupted
                );
                interrupt.rearm();
                read_index(&mut src, &b, OPEN_G);
                release.store(true, Ordering::SeqCst);
                assert!(src.stats().requests > 2);
            }
            "cancel" => {
                src.cancel_handle().cancel();
                assert_eq!(src.read_at(offset, &mut [0]).unwrap_err(), IoError::Aborted);
            }
            "stall" => {
                read_index(&mut src, &b, OPEN_G);
                assert!(src.stats().requests > 2);
            }
            _ => {
                src.hint(TransportHint::SeekTarget { offset: 0, len: 0 });
                let worker = thread::spawn(move || src.read_at(offset, &mut [0]));
                wait_for_cache(|| monitor.stats().cache_misses > 0);
                release.store(true, Ordering::SeqCst);
                assert_eq!(worker.join().unwrap().unwrap(), 1);
                assert_eq!(monitor.stats().requests, 2);
            }
        }
        release.store(true, Ordering::SeqCst);
    }
}

// Fixed-width element sizes keep SeekHead and CueClusterPosition offsets stable.
fn element(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_be_bytes()[(id.leading_zeros() / 8) as usize..].to_vec();
    out.extend((0x1000_0000 | payload.len() as u32).to_be_bytes());
    out.extend(payload);
    out
}

fn mkv() -> Vec<u8> {
    let uint = |id, v: u32| element(id, &v.to_be_bytes());
    let head = |pos| {
        element(
            0x114d9b74,
            &element(
                0x4dbb,
                &[uint(0x53ab, 0x1c53bb6b), uint(0x53ac, pos)].concat(),
            ),
        )
    };
    let track = [uint(0xd7, 1), uint(0x83, 2), element(0x86, b"A_AC3")].concat();
    let mut seg = head(0);
    seg.extend(element(0x1549a966, &uint(0x2ad7b1, 1_000_000)));
    seg.extend(element(0x1654ae6b, &element(0xae, &track)));
    let mut cues = Vec::new();
    for i in 0..16 {
        let pos = seg.len() as u32;
        let block = element(0xa3, &[0x81, 0, 0, 0x80, i]);
        let ts = u32::from(i) * 1000;
        seg.extend(element(0x1f43b675, &[uint(0xe7, ts), block].concat()));
        seg.extend(element(0xec, &vec![0; TAIL]));
        let location = element(0xb7, &[uint(0xf7, 1), uint(0xf1, pos)].concat());
        cues.extend(element(0xbb, &[uint(0xb3, ts), location].concat()));
    }
    let index = head(seg.len() as u32);
    seg[..index.len()].copy_from_slice(&index);
    seg.extend(element(0x1c53bb6b, &cues));
    [
        element(0x1a45dfa3, &element(0x4282, b"matroska")),
        element(0x18538067, &seg),
    ]
    .concat()
}

fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = (body.len() as u32 + 8).to_be_bytes().to_vec();
    out.extend(kind);
    out.extend(body);
    out
}

fn fmp4() -> Vec<u8> {
    let mut data = include_bytes!("../../../huitzil-hls/tests/fixtures/fmp4_vod/init.mp4").to_vec();
    let words = |v: &[u32]| v.iter().flat_map(|n| n.to_be_bytes()).collect::<Vec<_>>();
    let mut index = words(&[0, 1, 0, 16]);
    for i in 0..16 {
        index.extend(words(&[i * 15360, data.len() as u32]));
        index.extend([1, 1, 1]);
        let mut traf = mp4_box(b"tfhd", &words(&[0x20038, 1, 15360, 1, 0]));
        traf.extend(mp4_box(b"tfdt", &words(&[0, i * 15360])));
        traf.extend(mp4_box(b"trun", &words(&[1, 1, 104])));
        let mut moof = mp4_box(b"mfhd", &words(&[0, i + 1]));
        moof.extend(mp4_box(b"traf", &traf));
        data.extend(mp4_box(b"moof", &moof));
        data.extend(mp4_box(b"mdat", &vec![i as u8; TAIL]));
    }
    let mut body = mp4_box(b"tfra", &index);
    body.extend(mp4_box(b"mfro", &words(&[0, body.len() as u32 + 24])));
    data.extend(mp4_box(b"mfra", &body));
    data
}

#[test]
fn resume_generated_indexes() {
    for (is_mkv, data) in [(true, mkv()), (false, fmp4())] {
        let resume = |tail| {
            let mut b = ServerBehavior::new(data.clone());
            // Neither open can complete until both requests arrive.
            b.await_second = true;
            let (server, src) = open(&b, |cfg| cfg.open_tail_bytes = tail);
            let result = if is_mkv {
                let mut d = MkvDemuxer::open(src, HeapAllocator, Limits::default()).unwrap();
                (
                    d.seek(7_000_000).unwrap(),
                    d.read_packet().unwrap().unwrap(),
                )
            } else {
                let mut d =
                    FragmentedMp4Demuxer::open(src, HeapAllocator, Limits::default()).unwrap();
                (
                    d.seek(7_000_000).unwrap(),
                    d.read_packet().unwrap().unwrap(),
                )
            };
            let ranges = b.seen_ranges.lock().unwrap().clone();
            eprintln!("mkv={is_mkv} tail={tail} {ranges:?} {:?}", result.0);
            let index = data.len() - OPEN_G;
            let fetched = ranges[2..].iter().flatten().any(|r| {
                let (first, _) = parse_range_header(r, data.len()).unwrap();
                first >= index - OPEN_G
            });
            assert_eq!(fetched, tail == 0);
            if tail != 0 {
                assert!(ranges[..2].contains(&Some(format!("bytes=-{tail}"))));
            }
            (result, server.requests())
        };
        let (expected, count) = resume(0);
        let (actual, with_tail) = resume(TAIL as u32);
        assert_eq!(actual, expected);
        assert!(with_tail <= count);
    }
}

#[test]
fn suffix_requires_extended_auto_probe() {
    for mode in [Mode::Auto, Mode::Progressive] {
        let b = ServerBehavior::new(synthetic_data(16 * OPEN_G));
        let server = TestServer::scripted(b.clone());
        let mut cfg = HttpConfig::new(server.url());
        cfg.open_tail_bytes = TAIL as u32;
        cfg.reuse_open_response = false;
        let mut src = HttpSource::open(cfg, mode).unwrap();
        assert_eq!(src.read_at(0, &mut [0]).unwrap(), 1);
        assert_eq!(src.stats().requests, 1);
    }
}

#[test]
fn suffix_reuses_spare() {
    let mut b = ServerBehavior::new(synthetic_data(32 * OPEN_G));
    b.keep_alive_idle = Some(Duration::from_secs(2));
    let server = TestServer::scripted(b.clone());
    let client = HttpClient::new(&HttpClientConfig::default()).unwrap();
    let mut cfg = HttpConfig::new(server.url());
    cfg.open_tail_bytes = TAIL as u32;
    let mut src = HttpSource::open_with_client(&client, cfg, Mode::Auto).unwrap();
    wait_for_cache(|| src.stats().cached_bytes == (OPEN_G + TAIL) as u64);
    assert_eq!(src.read_at(16 * OPEN_G as u64, &mut [0]).unwrap(), 1);
    assert_eq!(server.requests(), 3);
    assert_eq!(server.connections(), 2);
}
