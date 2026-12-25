// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::process;

use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits};
use huitzil_hls::{HlsDemuxer, Playlist, SegmentFetcher, SegmentRequest, parse};

struct RangeFileSource {
    file: File,
    base: u64,
    len: u64,
    pos: u64,
}

impl RangeFileSource {
    fn open(path: &str, byte_range: Option<(u64, u64)>) -> Result<Self, IoError> {
        let path_clean = path.split('?').next().unwrap_or(path);
        let mut file = File::open(path_clean).map_err(IoError::from)?;
        let file_len = file.metadata().map_err(IoError::from)?.len();
        let (base, len) = match byte_range {
            Some((off, l)) => (off, l.min(file_len.saturating_sub(off))),
            None => (0, file_len),
        };
        if base > 0 {
            file.seek(SeekFrom::Start(base))?;
        }
        Ok(Self {
            file,
            base,
            len,
            pos: 0,
        })
    }
}

impl ByteSource for RangeFileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        if offset >= self.len {
            return Ok(0);
        }
        let abs = self.base.saturating_add(offset);
        if self.pos != offset {
            self.file.seek(SeekFrom::Start(abs))?;
            self.pos = offset;
        }
        let remaining = (self.len - offset) as usize;
        let to_read = buf.len().min(remaining);
        let n = self.file.read(&mut buf[..to_read])?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }

    fn size(&self) -> Option<u64> {
        Some(self.len)
    }

    fn seekable(&self) -> bool {
        true
    }
}

struct LocalFetcher;

impl SegmentFetcher for LocalFetcher {
    type Source = RangeFileSource;

    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError> {
        RangeFileSource::open(req.uri, req.byte_range)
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
    let Some(path) = args.next() else {
        eprintln!("usage: hls_dump <playlist.m3u8> [playlist-uri]");
        process::exit(2);
    };
    let playlist_uri = args.next().unwrap_or_else(|| path.clone());

    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("failed to read {path}: {e}");
            process::exit(1);
        }
    };

    let playlist = match parse(&bytes, &playlist_uri) {
        Ok(Playlist::Media(m)) => m,
        Ok(Playlist::Multivariant(_)) => {
            eprintln!("expected media playlist, got multivariant");
            process::exit(1);
        }
        Err(e) => {
            eprintln!("failed to parse playlist: {e}");
            process::exit(1);
        }
    };

    let mut demuxer =
        match HlsDemuxer::open(LocalFetcher, HeapAllocator, Limits::default(), playlist) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("failed to open HLS demuxer: {e}");
                process::exit(1);
            }
        };

    let track_ids: Vec<u32> = demuxer.tracks().iter().map(|t| t.id).collect();

    loop {
        match demuxer.read_packet() {
            Ok(Some(pkt)) => {
                let stream_idx = track_ids
                    .iter()
                    .position(|&id| id == pkt.track_id)
                    .unwrap_or(0);
                let hash = adler32(pkt.data.as_slice());
                let kf = if pkt.keyframe { 1 } else { 0 };
                let pts_s = pkt.pts.map_or_else(|| "N/A".to_string(), |v| v.to_string());
                let dts_s = pkt.dts.map_or_else(|| "N/A".to_string(), |v| v.to_string());
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\tadler32:{:08x}",
                    stream_idx,
                    pts_s,
                    dts_s,
                    pkt.duration,
                    pkt.data.len(),
                    kf,
                    hash,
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
