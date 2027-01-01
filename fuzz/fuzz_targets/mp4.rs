// SPDX-License-Identifier: MPL-2.0
#![no_main]

use huitzil_container::any::OpenOptions;
use huitzil_container::isobmff::{Error, Mp4Demuxer};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits, Packet, TransportHint};
use huitzil_fuzz::{Control, Host, MemSource};
use libfuzzer_sys::fuzz_target;

/// Packets compared after open and after each seek.
const COMPARED_PACKETS: usize = 100;

type Demuxer = Mp4Demuxer<MemSource, HeapAllocator>;

fn open(source: MemSource, start_time_us: Option<i64>) -> Result<Demuxer, Error> {
    let mut options = OpenOptions::default();
    options.start_time_us = start_time_us;
    Mp4Demuxer::open_with(source, HeapAllocator, Limits::default(), &options)
}

/// MP4-D38: an announced start position never changes what the demuxer returns.
fn compare_with_unhinted(input: &[u8]) {
    let Some((control, data)) = Control::split(input) else {
        return;
    };
    if control.start_hint().is_none() || control.interrupts() {
        return;
    }
    let host = Host::new(control);
    let run = |hint| open(host.source(data.into()), hint);
    compare(control, run(None), run(control.start_hint()));
}

/// A page and the box headers around it.
const SHORT_READ: u64 = 96;

struct Distant {
    source: MemSource,
    known: Vec<std::ops::Range<u64>>,
}

impl ByteSource for Distant {
    fn size(&self) -> Option<u64> {
        self.source.size()
    }
    fn seekable(&self) -> bool {
        self.source.seekable()
    }
    fn resident(&self, offset: u64, len: u64) -> bool {
        self.known
            .iter()
            .any(|r| r.start <= offset && offset.saturating_add(len) <= r.end)
    }
    fn hint(&mut self, hint: TransportHint) {
        // Long tables take longer, so the landing is guessed before they are there (MP4-D45).
        if let TransportHint::WillRead { offset, len, .. } = hint
            && len <= SHORT_READ
        {
            self.known.push(offset..offset.saturating_add(len));
        }
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        let n = self.source.read_at(offset, buf)?;
        if let Some(last) = self.known.last_mut()
            && last.end == offset
        {
            last.end += n as u64;
        } else {
            self.known.push(offset..offset + n as u64);
        }
        Ok(n)
    }
}

fn compare_with_distant(input: &[u8]) {
    let Some((control, data)) = Control::split(input) else {
        return;
    };
    let host = Host::new(control);
    let source = host.source(data.into());
    if control.interrupts() || !source.seekable() {
        return;
    }
    let plain = open(source, control.start_hint());
    let mut options = OpenOptions::default();
    options.start_time_us = control.start_hint();
    let remote = Mp4Demuxer::open_with(
        Distant {
            source: host.source(data.into()),
            known: vec![],
        },
        HeapAllocator,
        Limits::default(),
        &options,
    );
    compare(control, plain, remote);
}

fn compare<S: ByteSource>(
    control: Control,
    plain: Result<Demuxer, Error>,
    other: Result<Mp4Demuxer<S, HeapAllocator>, Error>,
) {
    let (mut plain, mut hinted) = match (plain, other) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => return assert_eq!(a.is_ok(), b.is_ok(), "open differs"),
    };
    assert_eq!(plain.tracks(), hinted.tracks());
    let same_packets = |plain: &mut Demuxer, hinted: &mut Mp4Demuxer<S, HeapAllocator>| {
        for _ in 0..COMPARED_PACKETS {
            let (a, b) = (plain.read_packet().ok(), hinted.read_packet().ok());
            assert_eq!(a, b);
            if !matches!(a, Some(Some(_))) {
                break;
            }
        }
    };
    if !control.seeks_first() {
        same_packets(&mut plain, &mut hinted);
    }
    for target in control.seek_targets() {
        assert_eq!(plain.seek(target).ok(), hinted.seek(target).ok());
        same_packets(&mut plain, &mut hinted);
    }
}

/// MP4-D64: sound that comes from elsewhere first never changes the packets of a track.
fn compare_with_beside(input: &[u8]) {
    let Some((control, data)) = Control::split(input) else {
        return;
    };
    let host = Host::new(control);
    let source = host.source(data.into());
    if control.interrupts() || control.repeats() > 1 || source.seekable() {
        return;
    }
    let (Ok(mut plain), Ok(mut other)) = (open(source, None), open(host.source(data.into()), None))
    else {
        return;
    };
    let mut expected = Vec::new();
    while let Ok(p) = plain.read_packet() {
        let Some(p) = p else {
            let step = [1, 100, usize::MAX][data.len() % 3];
            let mut packets = with_beside(&mut other, data, step);
            // The order within a track stays.
            expected.sort_by_key(|p: &Packet| p.track_id);
            packets.sort_by_key(|p| p.track_id);
            return assert!(packets == expected, "{} {}", packets.len(), expected.len());
        };
        expected.push(p);
        if expected.len() > 50 * COMPARED_PACKETS {
            return;
        }
    }
}

fn with_beside(d: &mut Demuxer, data: &[u8], step: usize) -> Vec<Packet> {
    let (mut packets, mut rest) = (Vec::new(), (0, &data[..0]));
    loop {
        if let Some(r) = d.sound_behind() {
            let (at, end) = (r.start as usize, (r.end as usize).min(data.len()));
            rest = (r.start, data.get(at..end).unwrap_or_default());
        }
        let (now, later) = rest.1.split_at(step.min(rest.1.len()));
        rest = match d.add_beside(rest.0, now) {
            Ok(true) => (rest.0 + now.len() as u64, later),
            _ => (0, &data[..0]),
        };
        match d.read_packet().expect("the plain run had no error") {
            Some(p) => packets.push(p),
            None => return packets,
        }
    }
}

fuzz_target!(|data: &[u8]| {
    compare_with_unhinted(data);
    compare_with_distant(data);
    compare_with_beside(data);
    huitzil_fuzz::container_target!(Mp4Demuxer, data, open);
});
