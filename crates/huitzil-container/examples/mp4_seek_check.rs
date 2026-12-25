// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

use std::env;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use huitzil_container::isobmff::{Mp4Demuxer, SeekOutcome};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, TrackKind};

struct CountingFileSource {
    file: File,
    size: u64,
    reads: Arc<AtomicUsize>,
}

impl CountingFileSource {
    fn open(path: &str) -> Result<(Self, Arc<AtomicUsize>), std::io::Error> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let reads = Arc::new(AtomicUsize::new(0));
        Ok((
            Self {
                file,
                size,
                reads: reads.clone(),
            },
            reads,
        ))
    }
}

impl ByteSource for CountingFileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if offset >= self.size {
            return Ok(0);
        }
        self.file.seek(SeekFrom::Start(offset))?;
        Ok(self.file.read(buf)?)
    }

    fn size(&self) -> Option<u64> {
        Some(self.size)
    }

    fn seekable(&self) -> bool {
        true
    }
}

fn ticks_to_us(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    ((i128::from(ticks) * 1_000_000) / i128::from(timescale)) as i64
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: mp4_seek_check <path> <target_us> [target_us ...]");
        process::exit(2);
    }
    let path = &args[0];
    let targets: Vec<i64> = args[1..]
        .iter()
        .map(|s| s.parse::<i64>().expect("target_us must be integer"))
        .collect();

    let (src, reads) = CountingFileSource::open(path).expect("open file");
    let mut demuxer = Mp4Demuxer::open(src, HeapAllocator, Limits::default()).expect("open mp4");
    let open_reads = reads.swap(0, Ordering::Relaxed);
    let tracks = demuxer.tracks().to_vec();
    let video_track = tracks.iter().find(|t| t.kind == TrackKind::Video);
    let audio_track = tracks.iter().find(|t| t.kind == TrackKind::Audio);
    println!(
        "file={path} open_reads={open_reads} tracks={}",
        tracks.len()
    );

    let mut all_ok = true;
    for target_us in targets {
        reads.store(0, Ordering::Relaxed);
        let SeekOutcome::Done { landed_us } = demuxer.seek(target_us).expect("seek failed") else {
            panic!("unexpected NeedsReopen on seekable source");
        };
        let seek_reads = reads.load(Ordering::Relaxed);

        let mut first_vid: Option<(i64, bool)> = None;
        let mut next_kf_us: Option<i64> = None;
        let mut first_aud_us: Option<i64> = None;

        for _ in 0..5000 {
            let Some(pkt) = demuxer.read_packet().expect("read_packet failed") else {
                break;
            };
            if let Some(vt) = video_track
                && pkt.track_id == vt.id
            {
                let pts_us = ticks_to_us(pkt.pts.expect("video pts"), vt.time_base.den);
                if first_vid.is_none() {
                    first_vid = Some((pts_us, pkt.keyframe));
                } else if pkt.keyframe && next_kf_us.is_none() {
                    next_kf_us = Some(pts_us);
                }
            }
            if let Some(at) = audio_track
                && pkt.track_id == at.id
                && first_aud_us.is_none()
            {
                first_aud_us = Some(ticks_to_us(pkt.pts.expect("audio pts"), at.time_base.den));
            }
            if first_vid.is_some()
                && (audio_track.is_none() || first_aud_us.is_some())
                && next_kf_us.is_some()
            {
                break;
            }
        }

        let vid_ok = match first_vid {
            Some((pts_us, kf)) => {
                kf && (pts_us <= target_us || target_us <= pts_us && landed_us == pts_us)
                    && next_kf_us.is_none_or(|nk| nk > target_us)
            }
            None => false,
        };
        let aud_ok = match first_aud_us {
            Some(a_us) => a_us >= landed_us,
            None => audio_track.is_none() || target_us > 590_000_000,
        };
        if !vid_ok || !aud_ok {
            all_ok = false;
        }
        println!(
            "  target_us={target_us} landed_us={landed_us} seek_reads={seek_reads} first_vid={first_vid:?} next_kf_us={next_kf_us:?} first_aud_us={first_aud_us:?} ok={}",
            vid_ok && aud_ok
        );
    }

    if !all_ok {
        process::exit(1);
    }
}
