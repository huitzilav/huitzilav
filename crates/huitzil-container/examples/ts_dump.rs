// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::env;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::process;

use huitzil_container::mpegts::TsDemuxer;
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, TransportHint};

struct FileByteSource {
    file: File,
    size: Option<u64>,
    pos: u64,
    seekable: bool,
    record_hints: bool,
    hints: Vec<TransportHint>,
    reads: Vec<(u64, u64)>,
}

impl FileByteSource {
    fn open(path: &str, seekable: bool, record_hints: bool) -> Result<Self, std::io::Error> {
        let file = File::open(path)?;
        let size = file.metadata().ok().map(|m| m.len());
        Ok(Self {
            file,
            size,
            pos: 0,
            seekable,
            record_hints,
            hints: Vec::new(),
            reads: Vec::new(),
        })
    }
}

impl ByteSource for FileByteSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if !self.seekable && offset < self.pos {
            panic!(
                "backwards read in --forward-only mode: {offset} < {}",
                self.pos
            );
        }
        if offset != self.pos {
            self.file.seek(SeekFrom::Start(offset))?;
            self.pos = offset;
        }
        let n = self.file.read(buf)?;
        if self.record_hints && n > 0 {
            self.reads.push((offset, n as u64));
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
        if self.record_hints {
            self.hints.push(hint);
        }
    }
}

fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

fn main() {
    let mut args = env::args().skip(1);
    let mut forward_only = false;
    let mut record_hints = false;
    let mut path: Option<String> = None;
    for arg in &mut args {
        if arg == "--forward-only" {
            forward_only = true;
        } else if arg == "--record-hints" {
            record_hints = true;
        } else if path.is_none() {
            path = Some(arg);
        }
    }
    let Some(path) = path else {
        eprintln!("usage: ts_dump [--forward-only] [--record-hints] <path>");
        process::exit(2);
    };

    let source = match FileByteSource::open(&path, !forward_only, record_hints) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to open {path}: {e}");
            process::exit(1);
        }
    };

    let mut demuxer = match TsDemuxer::open(source, HeapAllocator, Limits::default()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("failed to demux {path}: {e}");
            process::exit(1);
        }
    };

    loop {
        match demuxer.read_packet() {
            Ok(Some(pkt)) => {
                let hash = adler32(pkt.data.as_slice());
                let kf = if pkt.keyframe { 1 } else { 0 };
                let pts_s = pkt.pts.map_or_else(|| "N/A".to_string(), |v| v.to_string());
                let dts_s = pkt.dts.map_or_else(|| "N/A".to_string(), |v| v.to_string());
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\tadler32:{:08x}\t{}",
                    pkt.track_id,
                    pts_s,
                    dts_s,
                    pkt.duration,
                    pkt.data.len(),
                    kf,
                    hash,
                    pkt.pos
                );
            }
            Ok(None) => break,
            Err(e) => {
                eprintln!("read_packet error: {e}");
                process::exit(1);
            }
        }
    }

    for diag in demuxer.take_diagnostics() {
        match diag.track {
            Some(t) => eprintln!(
                "diag: rule={} offset={} track={}",
                diag.rule, diag.offset, t
            ),
            None => eprintln!("diag: rule={} offset={} track=none", diag.rule, diag.offset),
        }
    }
}
