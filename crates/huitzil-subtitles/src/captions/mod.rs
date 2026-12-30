// SPDX-License-Identifier: MPL-2.0
//! Line 21 captions carried in video packets or in a QuickTime track of their own.
use crate::{
    Error, Format, Page, Subtitles, TextRenderer, TextStyle, Waiting,
    text::{LastPicture, script},
};
use huitzil_core::{CodecId, NalFormat, Packet, SideData, Track};
use std::any::Any;

mod cea608;
mod cea708;
mod chars;
pub(crate) mod find;
mod layout;
#[cfg(test)]
mod tests;

/// One of the four caption channels of CEA-608.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CaptionChannel {
    Cc1,
    Cc2,
    Cc3,
    Cc4,
}

/// The caption channels that this packet of a video or [`Cea608`](CodecId::Cea608) track has commands for. Channels can
/// repeat.
pub fn caption_channels(track: &Track, packet: &Packet) -> impl Iterator<Item = CaptionChannel> {
    use CaptionChannel::*;
    find::pairs(
        track.codec.codec,
        track.codec.nal_format,
        packet.data.as_slice(),
    )
    .filter_map(|(field, [a, b])| {
        // CC-D03: a text service can send addresses and letters too.
        let (a, b) = (odd(a)?, odd(b)?);
        let misc = a & !8;
        if (misc == 0x14 || field == 1 && misc == 0x15)
            && matches!(b, 0x20 | 0x25..=0x27 | 0x29 | 0x2f)
        {
            Some([[Cc1, Cc2], [Cc3, Cc4]][field as usize][(a >> 3 & 1) as usize])
        } else {
            None
        }
    })
}

fn odd(byte: u8) -> Option<u8> {
    (byte.count_ones() % 2 == 1).then_some(byte & 127)
}

impl Subtitles {
    /// For captions inside the video, or in a [`Cea608`](CodecId::Cea608) track. `push` takes the packets of `track`.
    pub fn captions(
        track: &Track,
        channel: CaptionChannel,
        renderer: Box<dyn TextRenderer>,
        style: TextStyle,
    ) -> Result<Self, Error> {
        use CaptionChannel::*;
        let codec = track.codec.codec;
        if !matches!(
            codec,
            CodecId::H264 | CodecId::Hevc | CodecId::Mpeg2Video | CodecId::Cea608
        ) {
            return Err(Error::Unsupported);
        }
        Self::with(
            track,
            Box::new(Captions {
                codec,
                framing: track.codec.nal_format,
                field: u8::from(matches!(channel, Cc3 | Cc4)),
                second: matches!(channel, Cc2 | Cc4),
                decoder: cea608::Decoder::new(),
                times: Times::default(),
                picture: LastPicture::new(renderer),
                style,
            }),
        )
    }

    /// For CEA-708 (DTVCC) captions inside H.264, HEVC, or MPEG-2 video packets.
    /// `service` selects the CEA-708 service number (`1..=63`, normally `1`).
    pub fn captions_708(
        track: &Track,
        service: u8,
        renderer: Box<dyn TextRenderer>,
        style: TextStyle,
    ) -> Result<Self, Error> {
        let codec = track.codec.codec;
        if !(1..=63).contains(&service)
            || !matches!(codec, CodecId::H264 | CodecId::Hevc | CodecId::Mpeg2Video)
        {
            return Err(Error::Unsupported);
        }
        Self::with(
            track,
            Box::new(Captions708 {
                codec,
                framing: track.codec.nal_format,
                assembler: cea708::DtvccAssembler::default(),
                decoder: cea708::Decoder::new(service),
                times: Times::default(),
                picture: LastPicture::new(renderer),
                style,
            }),
        )
    }
}

#[derive(Default)]
struct Times {
    previous: Option<i64>,
    latest: Option<i64>,
    complete: Option<i64>,
}

struct Captions {
    codec: CodecId,
    framing: Option<NalFormat>,
    field: u8,
    second: bool,
    decoder: cea608::Decoder,
    times: Times,
    picture: LastPicture,
    style: TextStyle,
}

/// CC-D12
const HALF_SECOND: i64 = 500_000;

/// As many pairs of one packet count.
const MOST: usize = 4096;

/// CC-D15. How long a pair of a QuickTime sample lasts, in microseconds: one picture of the film. A sample can be longer
/// than its pairs, and then the rate of American television counts.
fn step(sample: i64, pairs: usize) -> i64 {
    let step = sample / (pairs as i64).max(1);
    if (1..=1_000_000 / 23).contains(&step) {
        step
    } else {
        33_367
    }
}

impl Format for Captions {
    fn keep(
        &self,
        packet: &Packet,
        pts: Option<i64>,
        end: Option<i64>,
    ) -> Result<Vec<Waiting>, Error> {
        // CC-D10: a second field may have no timestamp of its own.
        let Some(start) = pts.or(self.times.previous) else {
            return Ok(vec![]);
        };
        let pairs = find::pairs(self.codec, self.framing, packet.data.as_slice());
        let said = |[a, b]: &[u8; 2]| (a | b) & 127 != 0;
        if self.codec == CodecId::Cea608 {
            let (second, first): (Vec<_>, Vec<_>) = pairs.take(MOST).partition(|p| p.0 == 1);
            let length = end.map_or(0, |end| end.saturating_sub(start));
            let step = step(length, first.len().max(second.len()));
            let pairs = if self.field == 1 { second } else { first };
            return Ok((0..)
                .zip(pairs)
                .filter(|(_, (_, pair))| said(pair))
                .map(|(i, (_, pair))| {
                    Waiting::new(start.saturating_add(i * step), None, pair.to_vec())
                })
                .collect());
        }
        let data: Vec<_> = pairs
            .filter(|(field, pair)| *field == self.field && said(pair))
            .take(MOST)
            .flat_map(|(_, pair)| pair)
            .collect();
        Ok(if data.is_empty() {
            vec![]
        } else {
            vec![Waiting::new(start, None, data)]
        })
    }

    fn accepted(&mut self, pts: Option<i64>, dts: Option<i64>, end: Option<i64>) {
        let t = &mut self.times;
        t.previous = pts.or(t.previous);
        if pts > t.latest {
            if dts.is_none() {
                t.complete = t.complete.max(t.latest)
            }
            t.latest = pts;
        }
        t.complete = t.complete.max(dts);
        if self.codec == CodecId::Cea608 {
            // In a track of its own the next sample begins where this one ends.
            t.complete = t.complete.max(end.map(|end| end - 1));
        }
    }

    fn complete(&self, time: i64) -> bool {
        Some(time) <= self.times.complete
    }

    fn read(
        &mut self,
        data: &[u8],
        _: &[SideData],
        start: i64,
        _: Option<i64>,
    ) -> Result<(), Error> {
        for &pair in data.as_chunks::<2>().0 {
            self.decoder.pair(pair, start, self.field, self.second);
        }
        Ok(())
    }

    fn show(&mut self, time: i64, size: (u32, u32)) -> Result<Page, Error> {
        // CC-D12
        let silence = self.decoder.silence();
        if silence.is_some_and(|end| end <= time) {
            return Ok(Page {
                canvas: size,
                since: silence,
                ..Page::default()
            });
        }
        let (cues, flashes) = layout::cues(
            &self.decoder.screen,
            time,
            size,
            script::line_height(&self.style, size.1),
        );
        let blink = flashes.then(|| time.saturating_sub(time.rem_euclid(HALF_SECOND)));
        Ok(Page {
            canvas: size,
            images: self.picture.draw(&cues, &self.style, size)?,
            since: blink,
            until: silence
                .into_iter()
                .chain(blink.map(|t| t.saturating_add(HALF_SECOND)))
                .min(),
        })
    }

    fn scales(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.rewind();
        self.times = Times::default();
        self.picture.forget();
    }

    // CC-D10: how far the captions are complete has nothing to do with the clock.
    fn rewind(&mut self) {
        self.decoder = cea608::Decoder::new();
    }

    fn save(&self) -> Option<Box<dyn Any + Send>> {
        Some(Box::new(self.decoder.clone()))
    }

    fn restore(&mut self, state: &dyn Any) {
        if let Some(decoder) = state.downcast_ref::<cea608::Decoder>() {
            self.decoder = decoder.clone();
        }
    }
}

struct Captions708 {
    codec: CodecId,
    framing: Option<NalFormat>,
    assembler: cea708::DtvccAssembler,
    decoder: cea708::Decoder,
    times: Times,
    picture: LastPicture,
    style: TextStyle,
}

impl Format for Captions708 {
    fn keep(
        &self,
        packet: &Packet,
        pts: Option<i64>,
        end: Option<i64>,
    ) -> Result<Vec<Waiting>, Error> {
        let Some(start) = pts else {
            return Ok(Vec::new());
        };
        let mut data = Vec::new();
        for (is_start, [a, b]) in
            find::dtvcc_triplets(self.codec, self.framing, packet.data.as_slice())
        {
            data.push(u8::from(is_start));
            data.push(a);
            data.push(b);
        }
        if data.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![Waiting::new(start, end, data)])
    }

    fn accepted(&mut self, pts: Option<i64>, dts: Option<i64>, _end: Option<i64>) {
        let t = &mut self.times;
        t.previous = pts.or(t.previous);
        if pts > t.latest {
            if dts.is_none() {
                t.complete = t.complete.max(t.latest);
            }
            t.latest = pts;
        }
        t.complete = t.complete.max(dts);
    }

    fn complete(&self, time: i64) -> bool {
        Some(time) <= self.times.complete
    }

    fn read(
        &mut self,
        data: &[u8],
        _: &[SideData],
        start: i64,
        _: Option<i64>,
    ) -> Result<(), Error> {
        for &[is_start, a, b] in data.as_chunks::<3>().0 {
            let (gap, packet) = self.assembler.push(is_start != 0, [a, b]);
            if gap {
                self.decoder.reset();
            }
            if let Some(pkt) = packet {
                self.decoder.feed_packet(&pkt, start);
            }
        }
        Ok(())
    }

    fn show(&mut self, time: i64, size: (u32, u32)) -> Result<Page, Error> {
        // CC-D18
        let silence = self.decoder.silence();
        let font = script::line_height(&self.style, size.1);
        let cues = self.decoder.cues(time, size, font);
        Ok(Page {
            canvas: size,
            images: self.picture.draw(&cues, &self.style, size)?,
            since: silence.filter(|&end| end <= time),
            until: silence.filter(|&end| time < end),
        })
    }

    fn scales(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.rewind();
        self.times = Times::default();
        self.picture.forget();
    }

    fn rewind(&mut self) {
        self.assembler.reset();
        self.decoder.reset();
    }

    fn save(&self) -> Option<Box<dyn Any + Send>> {
        Some(Box::new((self.assembler.clone(), self.decoder.clone())))
    }

    fn restore(&mut self, state: &dyn Any) {
        if let Some((assembler, decoder)) =
            state.downcast_ref::<(cea708::DtvccAssembler, cea708::Decoder)>()
        {
            self.assembler = assembler.clone();
            self.decoder = decoder.clone();
        }
    }
}
