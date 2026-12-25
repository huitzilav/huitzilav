// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use huitzil_container::mpegts::{SeekOutcome, Timeline, TsDemuxer};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, TrackKind};

struct CountingFileSource {
    file: File,
    size: u64,
    pos: u64,
    seekable: bool,
    read_calls: usize,
    read_bytes: u64,
}

impl CountingFileSource {
    fn open(path: &str, seekable: bool) -> Self {
        let file = File::open(path).expect("open file");
        let size = file.metadata().expect("meta").len();
        Self {
            file,
            size,
            pos: 0,
            seekable,
            read_calls: 0,
            read_bytes: 0,
        }
    }
}

impl ByteSource for CountingFileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable && offset < self.pos {
            panic!("backward read in forward-only mode");
        }
        if offset != self.pos {
            self.file.seek(SeekFrom::Start(offset))?;
            self.pos = offset;
        }
        let n = self.file.read(buf)?;
        self.pos += n as u64;
        self.read_calls += 1;
        self.read_bytes += n as u64;
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.size)
    }

    fn seekable(&self) -> bool {
        self.seekable
    }
}

struct SharedCounterSource {
    inner: CountingFileSource,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ByteSource for SharedCounterSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let n = self.inner.read_at(offset, buf)?;
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.bytes
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        self.inner.size()
    }
    fn seekable(&self) -> bool {
        self.inner.seekable()
    }
}

struct MemSource {
    data: Vec<u8>,
    seekable: bool,
    high_water: u64,
}

impl ByteSource for MemSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable && offset < self.high_water {
            panic!("backward read");
        }
        let off = offset as usize;
        if off >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - off);
        buf[..n].copy_from_slice(&self.data[off..off + n]);
        self.high_water = self.high_water.max(offset + n as u64);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }
    fn seekable(&self) -> bool {
        self.seekable
    }
}

fn ticks_to_us(t: i64) -> i64 {
    ((i128::from(t) * 1_000_000) / 90_000) as i64
}

fn run_seeks(path: &str) {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let src = SharedCounterSource {
        inner: CountingFileSource::open(path, true),
        calls: calls.clone(),
        bytes: bytes.clone(),
    };
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open");
    let vid_id = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .expect("vid")
        .id;
    let aud_id = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Audio)
        .expect("aud")
        .id;

    let targets_s = [
        0.0, 5.0, 30.0, 120.0, 240.0, 300.0, 420.0, 540.0, 595.0, 700.0,
    ];
    println!("target_s\tlanded_s\tfirst_vid_kf\tnext_kf_s\tfirst_aud_s\tread_calls\tread_bytes");
    for t_s in targets_s {
        let target_us = (t_s * 1_000_000.0) as i64;
        let c0 = calls.load(std::sync::atomic::Ordering::Relaxed);
        let b0 = bytes.load(std::sync::atomic::Ordering::Relaxed);
        let SeekOutcome::Done { landed_us } = d.seek(target_us).expect("seek") else {
            panic!("expected Done");
        };
        let c1 = calls.load(std::sync::atomic::Ordering::Relaxed);
        let b1 = bytes.load(std::sync::atomic::Ordering::Relaxed);

        let mut first_vid: Option<(bool, i64)> = None;
        let mut next_kf: Option<i64> = None;
        let mut first_aud: Option<i64> = None;
        for _ in 0..500 {
            let Some(p) = d.read_packet().expect("read") else {
                break;
            };
            if p.track_id == vid_id {
                if let Some(pts) = p.pts {
                    let us = ticks_to_us(pts);
                    if first_vid.is_none() {
                        first_vid = Some((p.keyframe, us));
                    } else if p.keyframe && next_kf.is_none() {
                        next_kf = Some(us);
                    }
                }
            } else if p.track_id == aud_id
                && first_aud.is_none()
                && let Some(pts) = p.pts
            {
                first_aud = Some(ticks_to_us(pts));
            }
            if first_vid.is_some() && next_kf.is_some() && first_aud.is_some() {
                break;
            }
        }
        let (kf, _) = first_vid.unwrap_or((false, 0));
        let nk_s = next_kf.map_or_else(|| "EOF".into(), |u| format!("{:.3}", u as f64 / 1e6));
        let fa_s = first_aud.map_or_else(|| "EOF".into(), |u| format!("{:.3}", u as f64 / 1e6));
        println!(
            "{t_s:.1}\t{:.3}\t{kf}\t{nk_s}\t{fa_s}\t{}\t{}",
            landed_us as f64 / 1e6,
            c1 - c0,
            b1 - b0
        );
    }
}

fn run_reopen(orig_path: &str, cut_path: &str, timeline: Timeline, label: &str) {
    let src = CountingFileSource::open(orig_path, false);
    let mut d = TsDemuxer::open(src, HeapAllocator, Limits::default()).expect("open fwd");
    let vid_id = d.tracks()[0].id;
    let out = d.seek(300_000_000).expect("seek fwd");
    assert_eq!(
        out,
        SeekOutcome::NeedsReopen {
            time_us: 300_000_000
        }
    );

    let src2 = CountingFileSource::open(cut_path, false);
    d.resume(src2, timeline).expect("resume");
    let first_vid = loop {
        let p = d.read_packet().expect("read").expect("pkt");
        if p.track_id == vid_id {
            break p;
        }
    };
    let pts_s = first_vid.pts.map(|t| ticks_to_us(t) as f64 / 1e6);
    println!(
        "reopen[{label}]: keyframe={} pts_s={:?} pos={}",
        first_vid.keyframe, pts_s, first_vid.pos
    );
}

fn run_stress(fixtures_dir: &str) {
    let mut inputs: Vec<Vec<u8>> = Vec::new();
    for entry in fs::read_dir(fixtures_dir).expect("read_dir") {
        let p = entry.expect("entry").path();
        if matches!(p.extension().and_then(|e| e.to_str()), Some("ts" | "m2ts")) {
            inputs.push(fs::read(&p).expect("read"));
        }
    }
    let mut seed: u64 = 0x5EED_CAFE_BABE_1234;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let mut total_runs = 0usize;
    let mut open_ok = 0usize;
    let mut open_err = 0usize;
    let mut read_err = 0usize;
    let mut diag_counts: HashMap<&'static str, usize> = HashMap::new();

    for i in 0..800 {
        let base = &inputs[i % inputs.len()];
        let mut copy = base.clone();
        let mode = next_u64() % 4;
        match mode {
            0 => {
                // Truncate at random point
                let len = (next_u64() as usize) % (copy.len() + 1);
                copy.truncate(len);
            }
            1 => {
                // Flip random bytes
                for _ in 0..((next_u64() % 32) + 1) {
                    if !copy.is_empty() {
                        let idx = (next_u64() as usize) % copy.len();
                        copy[idx] ^= (next_u64() & 0xFF) as u8;
                    }
                }
            }
            2 => {
                // Splice random garbage
                let idx = (next_u64() as usize) % (copy.len() + 1);
                let glen = ((next_u64() % 64) + 1) as usize;
                let mut g = vec![0u8; glen];
                for b in &mut g {
                    *b = (next_u64() & 0xFF) as u8;
                }
                copy.splice(idx..idx, g);
            }
            _ => {
                // Delete random slice
                if copy.len() > 16 {
                    let a = (next_u64() as usize) % copy.len();
                    let b = (a + ((next_u64() as usize) % 256)).min(copy.len());
                    copy.drain(a..b);
                }
            }
        }

        for seekable in [true, false] {
            total_runs += 1;
            let src = MemSource {
                data: copy.clone(),
                seekable,
                high_water: 0,
            };
            match TsDemuxer::open(src, HeapAllocator, Limits::default()) {
                Ok(mut d) => {
                    open_ok += 1;
                    loop {
                        match d.read_packet() {
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(_) => {
                                read_err += 1;
                                break;
                            }
                        }
                    }
                    for diag in d.take_diagnostics() {
                        *diag_counts.entry(diag.rule).or_insert(0) += 1;
                    }
                }
                Err(_) => {
                    open_err += 1;
                }
            }
        }
    }

    println!(
        "stress: copies=800 total_runs={total_runs} open_ok={open_ok} open_err={open_err} read_err={read_err} panics=0"
    );
    let mut sorted: Vec<_> = diag_counts.into_iter().collect();
    sorted.sort_by_key(|(k, _)| *k);
    for (k, v) in sorted {
        println!("  diag {k}: {v}");
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("seeks") => run_seeks(&args[1]),
        Some("reopen") => {
            let mode = args.get(3).map(String::as_str).unwrap_or("starts_at");
            let tl = if mode == "continues" {
                Timeline::Continues
            } else {
                Timeline::StartsAt(300_000_000)
            };
            run_reopen(&args[1], &args[2], tl, mode);
        }
        Some("stress") => run_stress(&args[1]),
        _ => {
            eprintln!("usage: ts_seek_check <seeks PATH | reopen ORIG CUT | stress FIXTURES_DIR>");
            let _ = Path::new(".");
            std::process::exit(2);
        }
    }
}
