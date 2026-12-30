// SPDX-License-Identifier: MPL-2.0
//! HLS-D46. Where the time of an opening goes, and what was repaired on the way.
use super::*;
use std::time::Instant;

/// Microseconds from [`OpenOptions::asked_at`] until each step of the opening was done.
/// `None` means that it wasn't reached, or that the stream has no such step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenTimings {
    /// All lists were read and the reader opened. `None` without `asked_at`.
    pub playlist_us: Option<u64>,
    /// The first setup segment (EXT-X-MAP) was read to its end.
    pub init_us: Option<u64>,
    /// The first byte of the first media segment arrived.
    pub first_segment_byte_us: Option<u64>,
    /// The first packet was handed over.
    pub first_packet_us: Option<u64>,
}

pub(super) struct Marks {
    from: Instant,
    lists: Option<Instant>,
    pub(super) init: Option<Instant>,
    pub(super) first_byte: Option<Instant>,
    pub(super) first_packet: Option<Instant>,
}

impl Marks {
    pub(super) fn new(asked: Option<Instant>) -> Self {
        let now = Instant::now();
        Self {
            from: asked.unwrap_or(now),
            lists: asked.map(|_| now),
            init: None,
            first_byte: None,
            first_packet: None,
        }
    }

    /// Only the first time counts.
    pub(super) fn set(mark: &mut Option<Instant>) {
        if mark.is_none() {
            *mark = Some(Instant::now());
        }
    }
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// HLS-D46. With separate sound the segments are those of the picture.
    #[must_use]
    pub fn open_timings(&self) -> OpenTimings {
        let marks = &self.shared.borrow().marks;
        let us = |at: Option<Instant>| {
            at.map(|t| {
                u64::try_from(t.saturating_duration_since(marks.from).as_micros())
                    .unwrap_or(u64::MAX)
            })
        };
        OpenTimings {
            playlist_us: us(marks.lists),
            init_us: us(marks.init),
            first_segment_byte_us: us(marks.first_byte),
            first_packet_us: us(marks.first_packet),
        }
    }

    /// HLS-D46. Repairs in all runs so far.
    #[must_use]
    pub fn repair_stats(&self) -> RepairStats {
        self.shared.borrow().repairs
    }
}
