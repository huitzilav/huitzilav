// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::env;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::process;
use std::sync::{Arc, Mutex};

use huitzil_container::isobmff::{Error, Mp4Demuxer, SeekOutcome, Timeline};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, TrackKind, TransportHint};

#[derive(Default)]
struct TraceLog {
    hints: Vec<(usize, TransportHint)>, // (read_index_at_hint, hint)
    reads: Vec<(u64, u64)>,             // (offset, len)
}

struct TracingFileSource {
    file: File,
    size: Option<u64>,
    pos: u64,
    seekable: bool,
    log: Arc<Mutex<TraceLog>>,
}

impl TracingFileSource {
    fn open(path: &str, seekable: bool) -> Result<(Self, Arc<Mutex<TraceLog>>), std::io::Error> {
        let file = File::open(path)?;
        let size = if seekable {
            file.metadata().ok().map(|m| m.len())
        } else {
            None
        };
        let log = Arc::new(Mutex::new(TraceLog::default()));
        Ok((
            Self {
                file,
                size,
                pos: 0,
                seekable,
                log: log.clone(),
            },
            log,
        ))
    }
}

impl ByteSource for TracingFileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable && offset < self.pos {
            panic!(
                "backwards read in forward-only mode: {offset} < {}",
                self.pos
            );
        }
        if offset != self.pos {
            self.file.seek(SeekFrom::Start(offset))?;
            self.pos = offset;
        }
        let n = self.file.read(buf)?;
        if n > 0 {
            self.log.lock().unwrap().reads.push((offset, n as u64));
        }
        self.pos += n as u64;
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        self.size
    }

    fn seekable(&self) -> bool {
        self.seekable
    }

    fn hint(&mut self, hint: TransportHint) {
        let mut g = self.log.lock().unwrap();
        let idx = g.reads.len();
        g.hints.push((idx, hint));
    }
}

fn merge_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (s, e) in ranges {
        if e <= s {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged
}

fn overlap_len(a: &[(u64, u64)], b: &[(u64, u64)]) -> u64 {
    let mut total = 0u64;
    let mut i = 0;
    let mut j = 0;
    while i < a.len() && j < b.len() {
        let s = a[i].0.max(b[j].0);
        let e = a[i].1.min(b[j].1);
        if e > s {
            total += e - s;
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    total
}

fn run_trace(path: &str, seekable: bool) {
    let (src, log) = TracingFileSource::open(path, seekable).expect("open file");
    let mut demux = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("open mp4");
    let mut packets = 0u64;
    while let Some(_pkt) = demux.read_packet().expect("read_packet") {
        packets += 1;
    }
    drop(demux);

    let g = log.lock().unwrap();
    let total_hints = g.hints.len();
    let first_will_read_idx = g
        .hints
        .iter()
        .find(|(_, h)| matches!(h, TransportHint::WillRead { .. }))
        .map(|(idx, _)| *idx);

    let will_read_ranges: Vec<(u64, u64)> = g
        .hints
        .iter()
        .filter_map(|(_, h)| match *h {
            TransportHint::WillRead { offset, len, .. } => Some((offset, offset + len)),
            _ => None,
        })
        .collect();
    let merged_hinted = merge_ranges(will_read_ranges);
    let hinted_bytes: u64 = merged_hinted.iter().map(|(s, e)| e - s).sum();

    let all_read_ranges: Vec<(u64, u64)> = g.reads.iter().map(|&(o, l)| (o, o + l)).collect();
    let merged_all_reads = merge_ranges(all_read_ranges);
    let hinted_read_bytes = overlap_len(&merged_hinted, &merged_all_reads);
    let pct_hinted_read = if hinted_bytes > 0 {
        (hinted_read_bytes as f64) * 100.0 / (hinted_bytes as f64)
    } else {
        100.0
    };

    let unhinted_after_first = if let Some(first_idx) = first_will_read_idx {
        let after_reads: Vec<(u64, u64)> = g.reads[first_idx..]
            .iter()
            .map(|&(o, l)| (o, o + l))
            .collect();
        let merged_after = merge_ranges(after_reads);
        let after_total: u64 = merged_after.iter().map(|(s, e)| e - s).sum();
        let after_covered = overlap_len(&merged_hinted, &merged_after);
        after_total.saturating_sub(after_covered)
    } else {
        0
    };

    println!(
        "TRACE file={path} seekable={seekable} packets={packets} reads={} total_hints={total_hints} hinted_bytes={hinted_bytes} hinted_read_bytes={hinted_read_bytes} pct_hinted_read={pct_hinted_read:.2}% unhinted_after_first_will_read={unhinted_after_first}",
        g.reads.len()
    );
    for (i, (ridx, h)) in g.hints.iter().enumerate() {
        if i < 15 || i + 5 >= g.hints.len() {
            println!("  hint[{i}] (at read {ridx}): {h:?}");
        } else if i == 15 {
            println!("  ... ({} more hints) ...", g.hints.len() - 20);
        }
    }
}

fn ticks_to_us(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    ((i128::from(ticks) * 1_000_000) / i128::from(timescale)) as i64
}

fn run_reopen(orig_path: &str, remux_path: &str, mode: &str, wrong_path: &str) {
    let timeline = match mode {
        "continues" => Timeline::Continues,
        "starts_at_300s" => Timeline::StartsAt(300_000_000),
        _ => panic!("unknown timeline mode: {mode}"),
    };
    let (src, _) = TracingFileSource::open(orig_path, false).expect("open orig");
    let mut demux = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("open mp4");
    let tracks = demux.tracks().to_vec();
    let vid = tracks.iter().find(|t| t.kind == TrackKind::Video).unwrap();
    let aud = tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap();

    // Read a few packets first.
    let _ = demux.read_packet().expect("read").expect("pkt");
    let outcome = demux.seek(300_000_000).expect("seek");
    assert_eq!(
        outcome,
        SeekOutcome::NeedsReopen {
            time_us: 300_000_000
        }
    );

    // Check NotContinuation on wrong_path.
    let (wrong_src, _) = TracingFileSource::open(wrong_path, false).expect("open wrong");
    let err = demux.resume(wrong_src, timeline);
    assert!(
        matches!(err, Err(Error::NotContinuation)),
        "expected NotContinuation, got {err:?}"
    );
    assert_eq!(demux.tracks(), tracks.as_slice());

    // Now resume on remux_path.
    let (remux_src, _) = TracingFileSource::open(remux_path, false).expect("open remux");
    demux.resume(remux_src, timeline).expect("resume");

    let mut first_vid: Option<(i64, i64, bool)> = None;
    let mut first_aud: Option<(i64, i64)> = None;
    for _ in 0..200 {
        let Some(pkt) = demux.read_packet().expect("read") else {
            break;
        };
        if pkt.track_id == vid.id && first_vid.is_none() {
            first_vid = Some((
                ticks_to_us(pkt.pts.expect("video pts"), vid.time_base.den),
                ticks_to_us(pkt.dts.expect("video dts"), vid.time_base.den),
                pkt.keyframe,
            ));
        } else if pkt.track_id == aud.id && first_aud.is_none() {
            first_aud = Some((
                ticks_to_us(pkt.pts.expect("audio pts"), aud.time_base.den),
                ticks_to_us(pkt.dts.expect("audio dts"), aud.time_base.den),
            ));
        }
        if first_vid.is_some() && first_aud.is_some() {
            break;
        }
    }
    println!(
        "REOPEN mode={mode} remux={remux_path} first_vid={first_vid:?} first_aud={first_aud:?}"
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: mp4_hint_trace trace [--forward-only] <path>");
        eprintln!("       mp4_hint_trace reopen <orig> <remux> <continues|starts_at_300s> <wrong>");
        process::exit(2);
    }
    match args[0].as_str() {
        "trace" => {
            if args.len() == 3 && args[1] == "--forward-only" {
                run_trace(&args[2], false);
            } else if args.len() == 2 {
                run_trace(&args[1], true);
            } else {
                process::exit(2);
            }
        }
        "reopen" => {
            if args.len() != 5 {
                process::exit(2);
            }
            run_reopen(&args[1], &args[2], &args[3], &args[4]);
        }
        _ => process::exit(2),
    }
}
