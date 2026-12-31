// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_container::SeekOutcome;
use huitzil_container::any::{AnyDemuxer, OpenOptions};
use huitzil_container::matroska::{Error, MkvDemuxer};
use huitzil_core::{
    ByteSource, HeapAllocator, HintPriority, IoError, Limits, Packet, TrackKind, TransportHint,
};
use huitzil_fuzz::{Control, Demux, Host, MemSource, drive, timeline_for};
use libfuzzer_sys::fuzz_target;
use std::rc::Rc;

/// Packets compared after open and after each seek.
const COMPARED_PACKETS: usize = 100;

fn open<S: ByteSource>(
    source: S,
    start_time_us: Option<i64>,
) -> Result<MkvDemuxer<S, HeapAllocator>, Error> {
    let mut options = OpenOptions::default();
    options.start_time_us = start_time_us;
    MkvDemuxer::open_with(source, HeapAllocator, Limits::default(), &options)
}

/// MKV-D49: an announced start position never changes what the demuxer returns.
fn compare_with_unhinted(input: &[u8]) {
    let Some((control, data)) = Control::split(input) else {
        return;
    };
    if control.start_hint().is_none() || control.interrupts() {
        return;
    }
    let host = Host::new(control);
    let run = |hint| open(host.source(data.into()), hint);
    let (mut plain, mut hinted) = match (run(None), run(control.start_hint())) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => return assert_eq!(a.is_ok(), b.is_ok(), "open differs"),
    };
    assert_eq!(plain.tracks(), hinted.tracks());
    assert_eq!(plain.attachments(), hinted.attachments());
    let first = (!control.seeks_first()).then_some(None);
    for seek in first
        .into_iter()
        .chain(control.seek_targets().into_iter().map(Some))
    {
        if let Some(time) = seek {
            assert_eq!(plain.seek(time).ok(), hinted.seek(time).ok());
        }
        for _ in 0..COMPARED_PACKETS {
            let (a, b) = (plain.read_packet().ok(), hinted.read_packet().ok());
            assert_eq!(a, b);
            if a.flatten().is_none() {
                break;
            }
        }
    }
}

/// Opens the file as an app does that shows all subtitles, and returns their ids.
fn with_subtitles<S: ByteSource>(
    source: S,
    start_time_us: Option<i64>,
) -> Option<(AnyDemuxer<S, HeapAllocator>, Vec<u32>)> {
    let mut options = OpenOptions::default();
    options.start_time_us = start_time_us;
    // MKV-D57. The packets have to be the same as with them.
    options.skip_attachments = true;
    let limits = Limits::default();
    let mut d = AnyDemuxer::open_with("mkv", source, HeapAllocator, limits, &options).ok()?;
    let subtitles = d.tracks().iter().filter(|t| t.kind == TrackKind::Subtitle);
    let ids: Vec<_> = subtitles.map(|t| t.id).collect();
    d.deliver_earlier_subtitles(ids.clone());
    Some((d, ids))
}

/// MKV-D54: after a seek, earlier subtitles only add packets, and none before the first one.
fn compare_with_earlier(input: &[u8]) {
    let Some((control, data)) = Control::split(input) else {
        return;
    };
    if control.start_hint().is_some() || control.interrupts() {
        return;
    }
    let host = Host::new(control);
    let source = || host.source(data.into());
    let Some((mut with, subtitles)) = with_subtitles(source(), None) else {
        return;
    };
    // Attachments can go beyond a limit.
    let Ok(mut plain) = open(source(), None) else {
        return;
    };
    if subtitles.is_empty() {
        return;
    }
    for time in control.seek_targets() {
        assert_eq!(plain.seek(time).ok(), with.seek(time).ok());
        for i in 0..COMPARED_PACKETS {
            let expected = plain.read_packet().ok().flatten();
            loop {
                let found = with.read_packet().ok().flatten();
                if found == expected {
                    break;
                }
                let more = found.is_some_and(|p| subtitles.contains(&p.track_id));
                assert!(more && i > 0, "packet {i} after {time} differs");
            }
            if expected.is_none() {
                break;
            }
        }
    }
}

/// Says that nothing but the bytes read last has arrived, so that part of the cues decides
/// (MKV-D48).
struct Distant {
    source: MemSource,
    last: std::ops::Range<u64>,
}

impl ByteSource for Distant {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        // Short reads, so that the buffer does not hide what is missing.
        let n = buf.len().min(64);
        let n = self.source.read_at(offset, &mut buf[..n])?;
        self.last = offset..offset + n as u64;
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        self.source.size()
    }
    fn seekable(&self) -> bool {
        self.source.seekable()
    }
    fn resident(&self, offset: u64, len: u64) -> bool {
        self.last.start <= offset && offset.saturating_add(len) <= self.last.end
    }
    fn hint(&mut self, hint: TransportHint) {
        if let TransportHint::WillRead {
            offset,
            len,
            priority: HintPriority::Now,
        }
        | TransportHint::Landing { offset, len }
        | TransportHint::Keep { offset, len } = hint
        {
            assert!(len > 0 && offset.checked_add(len).is_some(), "{hint:?}");
            assert!(
                self.size().is_none_or(|size| offset + len <= size),
                "{hint:?}"
            );
        }
    }
}

struct Remote {
    inner: AnyDemuxer<Distant, HeapAllocator>,
    host: Host,
    data: Rc<[u8]>,
}

fn distant(host: &Host, data: &Rc<[u8]>) -> Distant {
    Distant {
        source: host.source(data.clone()),
        last: 0..0,
    }
}

impl Demux for Remote {
    fn read(&mut self) -> Result<Option<Packet>, ()> {
        self.inner.read_packet().map_err(drop)
    }
    fn seek_to(&mut self, target_us: i64) -> Result<SeekOutcome, ()> {
        self.inner.seek(target_us).map_err(drop)
    }
    fn resume_at(&mut self, time_us: i64) -> Result<(), ()> {
        let source = distant(&self.host, &self.data);
        self.inner
            .resume(source, timeline_for(time_us))
            .map_err(drop)
    }
    fn drain_diagnostics(&mut self) {
        self.inner.take_diagnostics();
    }
}

fn drive_distant(input: &[u8]) {
    let Some((control, data)) = Control::split(input) else {
        return;
    };
    let host = Host::new(control);
    let data: Rc<[u8]> = data.into();
    if let Some((inner, _)) = with_subtitles(distant(&host, &data), control.start_hint()) {
        host.set_opened();
        drive(&mut Remote { inner, host, data }, control);
    }
}

fuzz_target!(|data: &[u8]| {
    huitzil_fuzz::container_target!(MkvDemuxer, data, open);
    compare_with_unhinted(data);
    compare_with_earlier(data);
    drive_distant(data);
});
