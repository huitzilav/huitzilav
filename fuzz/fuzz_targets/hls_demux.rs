// SPDX-License-Identifier: MPL-2.0
#![no_main]

//! Input: control header, then parts as in [`HlsParts`]. The first part is the playlist,
//! the others are segments. With control bit 6 the last part is the reloaded playlist.

use huitzil_container::SeekOutcome;
use huitzil_core::{HeapAllocator, IoError, Limits, Packet};
use huitzil_fuzz::{Control, Demux, HlsParts, Host, MemSource, drive};
use huitzil_hls::{HlsDemuxer, OpenOptions, Playlist, SegmentFetcher, SegmentRequest, parse};
use libfuzzer_sys::fuzz_target;

struct MemFetcher {
    host: Host,
    parts: HlsParts,
}

impl SegmentFetcher for MemFetcher {
    type Source = MemSource;

    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<MemSource, IoError> {
        let data = self.parts.segment(req.uri, req.byte_range)?;
        Ok(self.host.source(data))
    }

    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        Ok(self.parts.reload.clone())
    }
}

struct Wrapped {
    demux: HlsDemuxer<MemFetcher, HeapAllocator>,
    tolerances: std::array::IntoIter<u64, 5>,
}

impl Demux for Wrapped {
    fn read(&mut self) -> Result<Option<Packet>, ()> {
        self.demux.read_packet().map_err(|e| drop(e.to_string()))
    }
    fn seek_to(&mut self, target_us: i64) -> Result<SeekOutcome, ()> {
        if let Some(tolerance) = self.tolerances.next() {
            self.demux.set_seek_tolerance_us(tolerance);
        }
        self.demux.seek(target_us).map_err(|e| drop(e.to_string()))
    }
    fn resume_at(&mut self, _time_us: i64) -> Result<(), ()> {
        unreachable!("HlsDemuxer::seek never asks for a reopen (HLS-D13)")
    }
    fn drain_diagnostics(&mut self) {
        self.demux.take_diagnostics();
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((control, rest)) = Control::split(data) else {
        return;
    };
    let Some(parts) = HlsParts::split(rest, control) else {
        return;
    };
    let Ok(Playlist::Media(playlist)) = parse(&parts.playlist, "https://example.com/v/index.m3u8")
    else {
        return;
    };
    let host = Host::new(control);
    let fetcher = MemFetcher {
        host: host.clone(),
        parts,
    };
    let mut options = OpenOptions::default();
    options.start_time_us = control.start_hint();
    options.seek_tolerance_us = control.seek_tolerance_us();
    if let Ok(demux) =
        HlsDemuxer::open_with(fetcher, HeapAllocator, Limits::default(), playlist, options)
    {
        host.set_opened();
        let mut wrapped = Wrapped {
            demux,
            tolerances: control.hls_tolerances().into_iter(),
        };
        // HLS-D28: a host that announced a resume position seeks there first.
        if let Some(hint) = control.start_hint().filter(|&t| t > 0) {
            let _ = wrapped.seek_to(wrapped.demux.start_us().saturating_add(hint));
        }
        drive(&mut wrapped, control);
    }
});
