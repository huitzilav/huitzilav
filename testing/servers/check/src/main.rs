// SPDX-License-Identifier: MPL-2.0
//! Reads files through the shared reader and compares every byte with the local copy.
//! server-check <base url> <local folder> <h1|h2|h3> <test> [file] [numbers..], see `main`. CA names the root certificate (DER).
use huitzil_transport_http::{
    Http3Server, HttpClient, HttpClientConfig, HttpConfig, HttpErrorKind, SharedReader, TlsRoots,
};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Check {
    base: String,
    folder: PathBuf,
    http2: bool,
    /// Servers that are known to have HTTP/3. With h3 this one.
    http3: Vec<Http3Server>,
    client: HttpClient,
}

/// A film that is open, its local copy, and what the reads had to wait.
struct Film {
    reader: SharedReader,
    local: File,
    size: u64,
    opened: Duration,
    waits: Vec<Duration>,
    wrong: u64,
    buf: Vec<u8>,
    copy: Vec<u8>,
}

fn client() -> HttpClient {
    let roots = match std::env::var("CA") {
        Ok(path) => TlsRoots::Custom(vec![std::fs::read(path).unwrap()]),
        Err(_) => TlsRoots::WebPki,
    };
    HttpClient::new(&HttpClientConfig {
        tls_roots: roots,
        ..Default::default()
    })
    .unwrap()
}

impl Check {
    /// A client without any connections.
    fn fresh(&mut self) {
        self.client = client();
        self.client.restore_http3_servers(self.http3.clone());
    }

    /// The first film finds out that the server has HTTP/3.
    fn learn_http3(&mut self) {
        std::fs::write(self.folder.join("first"), vec![1; 1 << 20]).unwrap();
        let mut cfg = HttpConfig::new(format!("{}/first", self.base));
        (cfg.own_connections, cfg.http2, cfg.http3) = (true, true, true);
        let reader = SharedReader::new(&self.client, cfg);
        reader.open().unwrap();
        let start = Instant::now();
        while self.http3.is_empty() {
            assert!(start.elapsed().as_secs() < 3, "the server has no HTTP/3");
            std::thread::sleep(Duration::from_millis(5));
            self.http3 = self.client.http3_servers();
        }
        reader.close();
        self.fresh();
    }

    fn open(&self, name: &str) -> Result<Film, HttpErrorKind> {
        let mut cfg = HttpConfig::new(format!("{}/{name}", self.base));
        cfg.own_connections = true;
        cfg.http2 = self.http2;
        cfg.http3 = !self.http3.is_empty();
        cfg.stream_buffer = 32 << 20;
        let reader = SharedReader::new(&self.client, cfg);
        let start = Instant::now();
        let size = reader.open()?;
        Ok(Film {
            reader,
            local: File::open(self.folder.join(name)).unwrap(),
            size,
            opened: start.elapsed(),
            waits: vec![],
            wrong: 0,
            buf: vec![0; 64 << 10],
            copy: vec![0; 64 << 10],
        })
    }
}

impl Film {
    fn read(&mut self, at: u64, most: usize) -> Result<u64, HttpErrorKind> {
        let most = most.min(self.buf.len());
        let n = self.reader.read_at(at, &mut self.buf[..most])?;
        self.local.read_exact_at(&mut self.copy[..n], at).unwrap();
        self.wrong += u64::from(self.buf[..n] != self.copy[..n]);
        Ok(n as u64)
    }
    fn range(&mut self, mut at: u64, end: u64) -> Result<(), HttpErrorKind> {
        while at < end {
            match self.read(at, (end - at).min(1 << 20) as usize)? {
                0 => return Err(HttpErrorKind::Truncated { at }),
                n => at += n,
            }
        }
        Ok(())
    }
    fn report(mut self, test: &str, error: Option<HttpErrorKind>) {
        self.waits.sort();
        let ms = |part: f64| {
            let i = (self.waits.len() as f64 * part) as usize;
            self.waits
                .get(i.min(self.waits.len().saturating_sub(1)))
                .map_or(0, |w| w.as_millis())
        };
        let s = self.reader.stats();
        println!(
            "{test} wrong={} error={error:?} open={} median={} p90={} worst={} requests={} retries={} mib={} http3={}",
            self.wrong,
            self.opened.as_millis(),
            ms(0.5),
            ms(0.9),
            ms(1.),
            s.requests,
            s.retries,
            s.bytes_received >> 20,
            s.http3_bytes >> 20
        );
        self.reader.close();
    }
}

struct Random(u64);
impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 20) % n.max(1)
    }
}

/// Files from 0 bytes to 8 MiB, around every power of two. Makes them if needed.
fn small(c: &mut Check, kept: bool) {
    let mut sizes = vec![0u64, 1, 2];
    sizes.extend((12..24).flat_map(|p| [(1 << p) - 1, 1 << p, (1 << p) + 1]));
    sizes.extend((9..12).flat_map(|n| [(n << 16) - 1, n << 16, (n << 16) + 1]));
    let mut failed = 0;
    for size in sizes {
        let name = format!("small-{size}");
        let path = c.folder.join(&name);
        if !path.exists() {
            let mut r = Random(size);
            std::fs::write(
                path,
                (0..size).map(|_| r.below(256) as u8).collect::<Vec<_>>(),
            )
            .unwrap();
        }
        if !kept {
            c.fresh();
        }
        let result = c.open(&name).and_then(|mut f| {
            let known = f.size;
            f.range(known.saturating_sub(100), known)?;
            f.range(0, known)?;
            let end = f.read(known, 10)?;
            f.reader.close();
            Ok((known, f.wrong, end))
        });
        if result != Ok((size, 0, 0)) {
            failed += 1;
            println!("small {size}: {result:?}");
        }
    }
    println!("small kept={kept} failed={failed}");
}

fn skips(c: &Check, name: &str, count: u64, seed: u64) {
    let mut f = c.open(name).unwrap();
    let mut r = Random(seed);
    let mut error = None;
    for _ in 0..count {
        let at = r.below(f.size);
        let long = [1, 5000, 256 << 10, 2 << 20][r.below(4) as usize];
        let end = (at + 1 + r.below(long)).min(f.size);
        let t = Instant::now();
        let n = match f.read(at, (end - at) as usize) {
            Ok(n) => n,
            Err(e) => {
                error = Some(e);
                break;
            }
        };
        f.waits.push(t.elapsed());
        if let Err(e) = f.range(at + n, end) {
            error = Some(e);
            break;
        }
    }
    f.report("skips", error);
}

fn resumes(c: &mut Check, name: &str, count: u64, kept: bool) {
    let mut r = Random(count);
    let (mut waits, mut wrong) = (vec![], 0);
    for _ in 0..count {
        if !kept {
            c.fresh();
        }
        let t = Instant::now();
        let mut f = c.open(name).unwrap();
        let at = r.below(f.size - (1 << 20));
        f.range(0, 100_000).unwrap();
        f.range(at, at + (1 << 20)).unwrap();
        waits.push(t.elapsed().as_millis());
        f.range(f.size - 5000, f.size).unwrap();
        wrong += f.wrong;
        f.reader.close();
    }
    waits.sort();
    println!("resumes kept={kept} wrong={wrong} ms={waits:?}");
}

/// Plays at so many Mbit/s for so many seconds. AT and DO run a shell command in the middle, PAUSE
/// stops reading for some seconds there. SKIP=1 skips right after it.
fn play(c: &Check, name: &str, rate: u64, secs: u64) {
    let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<f64>().ok());
    let mut command = num("AT").map(|s| (s, std::env::var("DO").unwrap_or_default()));
    let mut f = c.open(name).unwrap();
    let mut at = f.size / 3;
    let (mut stopped, mut error) = (Duration::ZERO, f.range(at, at + (1 << 20)).err());
    let (mut start, mut base) = (Instant::now(), at);
    let begin = start;
    while error.is_none() && begin.elapsed().as_secs() < secs && at < f.size {
        if let Some((_, script)) = command.take_if(|(s, _)| begin.elapsed().as_secs_f64() > *s) {
            let done = std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .status();
            assert!(done.unwrap().success());
            std::thread::sleep(Duration::from_secs_f64(num("PAUSE").unwrap_or(0.)));
            if num("SKIP").is_some() {
                at = f.size / 4 * 3;
                let t = Instant::now();
                error = f.range(at, at + (256 << 10)).err();
                println!("play skip={}", t.elapsed().as_millis());
            }
            (start, base) = (Instant::now(), at);
            stopped = Duration::ZERO;
            continue;
        }
        let due = Duration::from_secs_f64((at - base) as f64 / (rate as f64 * 125_000.)) + stopped;
        if let Some(early) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(early.max(Duration::from_millis(1)));
        }
        let t = Instant::now();
        match f.read(at, 64 << 10) {
            Ok(n) => at += n,
            Err(e) => error = Some(e),
        }
        let late = t.elapsed();
        f.waits.push(late);
        if late > Duration::from_millis(5) {
            stopped += late;
        }
    }
    f.report("play", error);
}

/// Another file takes the place of the one that is open. Every byte must be from the old one, or the
/// read has to fail, and a new reader must get the new one.
fn changed(c: &Check, only: &str) {
    let body = |seed: u64, size: usize| {
        let mut r = Random(seed);
        (0..size).map(|_| r.below(256) as u8).collect::<Vec<_>>()
    };
    let size = 40 << 20;
    let old = body(1, size);
    let now = std::time::SystemTime::now();
    // What the new one is like: name, size, age difference in ms, whether it is the same inode.
    for (what, new_size, later, in_place) in [
        ("later", size, 60_000, false),
        ("same second", size, 10, false),
        ("longer", size + 1000, 60_000, false),
        ("shorter", size / 2, 60_000, false),
        ("in place", size, 60_000, true),
        ("grows", size + (4 << 20), 60_000, true),
        ("gone", 0, 0, false),
    ] {
        // This one takes half a minute, so it only runs when asked for.
        if (what == "gone") != (only == "gone") {
            continue;
        }
        let path = c.folder.join("changing");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, &old).unwrap();
        // A whole second, so that 10 ms later is still the same one.
        let secs = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 3600;
        let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(time)
            .unwrap();
        let mut f = c.open("changing").unwrap();
        f.range(0, 1 << 20).unwrap();
        let new = if what == "grows" {
            old.iter().copied().chain(body(2, 4 << 20)).collect()
        } else {
            body(3, new_size)
        };
        if what == "gone" {
            std::fs::remove_file(&path).unwrap();
        } else {
            let target = if in_place {
                path.clone()
            } else {
                c.folder.join("changing.new")
            };
            std::fs::write(&target, &new).unwrap();
            let file = File::options().write(true).open(&target).unwrap();
            file.set_modified(time + Duration::from_millis(later))
                .unwrap();
            std::fs::rename(&target, &path).unwrap();
        }
        let start = Instant::now();
        let mut mixed = 0u64;
        let mut error = None;
        for at in [35 << 20, 1 << 20, 15 << 20, 2 << 20] {
            let mut b = vec![0; 1 << 20];
            let mut n = 0;
            while n < b.len() && error.is_none() {
                match f.reader.read_at((at + n) as u64, &mut b[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) => error = Some(e),
                }
            }
            mixed += b[..n]
                .iter()
                .zip(&old[at..])
                .filter(|(a, b)| a != b)
                .count() as u64;
        }
        let took = start.elapsed().as_millis();
        let tried = (f.reader.stats().requests, f.reader.stats().retries);
        f.reader.close();
        let again = match c.open("changing") {
            Ok(mut g) => g
                .range(0, g.size)
                .map(|_| (g.size == new.len() as u64, g.wrong)),
            Err(e) => Err(e),
        };
        println!(
            "changed {what}: {error:?} after {took} ms, bytes not from the old file {mixed}, (requests, retries) {tried:?}, opened again {again:?}"
        );
    }
    let _ = std::fs::remove_file(c.folder.join("changing"));
}

/// Opens files that were written about a second ago, when some servers change their ETag.
fn young(c: &Check) {
    let body: Vec<u8> = (0..2u32 << 20).map(|i| (i >> 9) as u8).collect();
    let open = |wait: u64| {
        let name = format!("young-{wait}");
        let path = c.folder.join(&name);
        std::fs::write(&path, &body).unwrap();
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        let due = Duration::from_millis(wait);
        std::thread::sleep(due.saturating_sub(written.elapsed().unwrap()));
        let result = c.open(&name).and_then(|mut f| f.range(0, f.size));
        std::fs::remove_file(path).unwrap();
        result
            .inspect_err(|e| println!("young after {wait} ms: {e:?}"))
            .is_err()
    };
    let mut failed = 0;
    // A few at a time, so that they don't disturb each other much.
    for part in (900..1100).collect::<Vec<_>>().chunks(8) {
        failed += std::thread::scope(|s| {
            let all: Vec<_> = part
                .iter()
                .map(|&wait| {
                    s.spawn({
                        let open = &open;
                        move || open(wait)
                    })
                })
                .collect();
            all.into_iter()
                .map(|t| t.join().unwrap())
                .filter(|&f| f)
                .count()
        });
    }
    println!("young failed={failed} of 200");
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize, or: u64| a.get(i).map_or(or, |v| v.parse().unwrap());
    let mut c = Check {
        base: a[1].clone(),
        folder: a[2].clone().into(),
        http2: a[3] != "h1",
        http3: vec![],
        client: client(),
    };
    if a[3] == "h3" {
        c.learn_http3();
    }
    let name = a.get(5).cloned().unwrap_or_default();
    match a[4].as_str() {
        "small" => {
            small(&mut c, false);
            small(&mut c, true);
        }
        "whole" => {
            let mut f = c.open(&name).unwrap();
            let t = Instant::now();
            let error = f.range(0, f.size).err();
            println!("whole took {} ms", t.elapsed().as_millis());
            f.report("whole", error);
        }
        "skips" => skips(&c, &name, num(6, 200), num(7, 1)),
        "resumes" => {
            resumes(&mut c, &name, num(6, 8), false);
            resumes(&mut c, &name, num(6, 8), true);
        }
        "play" => play(&c, &name, num(6, 30), num(7, 20)),
        "changed" => changed(&c, &name),
        "young" => young(&c),
        other => panic!("no test {other}"),
    }
}
