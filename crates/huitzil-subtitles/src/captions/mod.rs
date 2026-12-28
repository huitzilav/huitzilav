// SPDX-License-Identifier: MPL-2.0
//! Line 21 captions carried in video packets.
use crate::{
    Error, Format, Image, Page, Subtitles, TextRenderer, TextStyle, Waiting, text::script,
};
use huitzil_core::{CodecId, NalFormat, Packet, SideData, Track};

mod cea608;
mod chars;
mod find;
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

/// The caption channels that this video packet has commands for. Channels can repeat.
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
    /// For captions inside the video. `track` is the video track, and `push` takes its packets.
    pub fn captions(
        track: &Track,
        channel: CaptionChannel,
        renderer: Box<dyn TextRenderer>,
        style: TextStyle,
    ) -> Result<Self, Error> {
        use CaptionChannel::*;
        let codec = track.codec.codec;
        if !matches!(codec, CodecId::H264 | CodecId::Hevc | CodecId::Mpeg2Video) {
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
                renderer,
                style,
                script: String::new(),
                images: vec![],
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
    renderer: Box<dyn TextRenderer>,
    style: TextStyle,
    script: String,
    images: Vec<Image>,
}

impl Format for Captions {
    fn keep(
        &self,
        packet: &Packet,
        pts: Option<i64>,
        _: Option<i64>,
    ) -> Result<Option<Waiting>, Error> {
        // CC-D10: a second field may have no timestamp of its own.
        let Some(start) = pts.or(self.times.previous) else {
            return Ok(None);
        };
        let data: Vec<_> = find::pairs(self.codec, self.framing, packet.data.as_slice())
            .filter(|&(field, [a, b])| field == self.field && (a | b) & 127 != 0)
            .take(4096)
            .flat_map(|(_, pair)| pair)
            .collect();
        Ok((!data.is_empty()).then_some(Waiting {
            start,
            end: None,
            data,
            side_data: vec![],
        }))
    }

    fn accepted(&mut self, pts: Option<i64>, dts: Option<i64>) {
        let t = &mut self.times;
        t.previous = pts.or(t.previous);
        if pts > t.latest {
            if dts.is_none() {
                t.complete = t.complete.max(t.latest)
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
        for &pair in data.as_chunks::<2>().0 {
            self.decoder.pair(pair, start, self.field, self.second);
        }
        Ok(())
    }

    fn show(&mut self, time: i64, size: (u32, u32)) -> Result<Page, Error> {
        let end = self.decoder.expire(time);
        let (cues, blink) = layout::cues(
            &self.decoder.screen,
            time,
            size.1,
            script::line_height(&self.style, size.1),
        );
        // CC-D13: even a whole new caption can leave the displayed memory unchanged.
        let script = if cues.is_empty() || size.0 == 0 || size.1 == 0 {
            String::new()
        } else {
            script::build(&cues, &self.style, size)
        };
        if self.script != script {
            self.images = if script.is_empty() {
                vec![]
            } else {
                self.renderer.draw(&script, size)?
            };
            self.script = script;
        }
        Ok(Page {
            canvas: size,
            images: self.images.clone(),
            until: end.into_iter().chain(blink).min(),
        })
    }

    fn scales(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.decoder = cea608::Decoder::new();
        self.times = Times::default();
        self.script.clear();
        self.images.clear();
    }
}
