// SPDX-License-Identifier: MPL-2.0
//! In-memory text subtitle tracks. Packet positions identify the timing line in the original file.
#[cfg(feature = "ass")]
pub(crate) mod ass;
#[cfg(feature = "ass")]
pub type AssDemuxer<S, A> = TextDemuxer<S, A, false, true>;
mod parse;
mod text;
use crate::{
    SeekOutcome, Timeline,
    any::{Error, OpenOptions},
};
use huitzil_core::{
    Allocator, ByteSource, CodecConfig, CodecId, Diagnostic, Limits, Packet, Rational, Track,
    TrackKind,
};
pub(crate) use parse::detect;
use text::Text;

#[cfg(feature = "srt")]
pub type SrtDemuxer<S, A> = TextDemuxer<S, A, false>;
#[cfg(feature = "webvtt")]
pub type WebVttDemuxer<S, A> = TextDemuxer<S, A, true>;

fn oom(_: std::collections::TryReserveError) -> Error {
    Error::Alloc("subtitle storage".into())
}

struct Event {
    addition: Vec<u8>,
    start: i64,
    end: i64,
    pos: u64,
    data: Vec<u8>,
}
#[derive(Default)]
struct Parsed {
    events: Vec<Event>,
    extra: Vec<u8>,
    #[cfg(feature = "ass")]
    fonts: ass::Fonts,
    diagnostics: Vec<Diagnostic>,
}
impl Parsed {
    fn diagnostic(&mut self, rule: &'static str, offset: u64) -> Result<(), Error> {
        if self.diagnostics.len() < 1024 {
            self.diagnostics.try_reserve(1).map_err(oom)?;
            self.diagnostics.push(Diagnostic {
                rule,
                offset,
                track: Some(1),
            });
        }
        Ok(())
    }
}

pub struct TextDemuxer<S, A, const VTT: bool, const ASS: bool = false> {
    _source: std::marker::PhantomData<fn(S)>,
    alloc: A,
    tracks: [Track; 1],
    events: Vec<Event>,
    #[cfg(feature = "ass")]
    fonts: ass::Fonts,
    diagnostics: Vec<Diagnostic>,
    next: usize,
    target: i64,
}
impl<S: ByteSource, A: Allocator, const VTT: bool, const ASS: bool> TextDemuxer<S, A, VTT, ASS> {
    pub fn open(source: S, alloc: A, limits: Limits) -> Result<Self, Error> {
        Self::open_with(source, alloc, limits, &OpenOptions::default())
    }
    pub fn open_with(
        mut source: S,
        alloc: A,
        limits: Limits,
        options: &OpenOptions,
    ) -> Result<Self, Error> {
        let bytes = text::load(&mut source, limits.max_text_subtitle_bytes)?;
        let text = Text::decode(&bytes, VTT, options.text_code_page)?;
        let Parsed {
            mut events,
            extra,
            #[cfg(feature = "ass")]
            fonts,
            diagnostics,
        } = {
            #[cfg(feature = "ass")]
            if ASS {
                ass::parse(&text, limits)?
            } else {
                parse::parse(&text, VTT, limits)?
            }
            #[cfg(not(feature = "ass"))]
            parse::parse(&text, VTT, limits)?
        };
        // File offset breaks ties without allocating a stable-sort scratch buffer.
        events.sort_unstable_by_key(|e| (e.start, e.pos));
        let track = Track {
            block_addition_mappings: Vec::new(),
            id: 1,
            kind: TrackKind::Subtitle,
            time_base: Rational::new(1, 1000),
            codec: CodecConfig {
                codec: if ASS {
                    CodecId::Ass
                } else if VTT {
                    CodecId::WebVtt
                } else {
                    CodecId::SubRip
                },
                extradata: extra,
                video: None,
                audio: None,
                nal_format: None,
            },
            language: None,
            default: true,
            duration: events.iter().map(|e| e.end).max(),
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
        };
        Ok(Self {
            _source: std::marker::PhantomData,
            alloc,
            tracks: [track],
            events,
            #[cfg(feature = "ass")]
            fonts,
            diagnostics,
            next: 0,
            target: i64::MIN,
        })
    }
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        while let Some(e) = self.events.get(self.next) {
            if i128::from(e.end) * 1000 <= i128::from(self.target) {
                self.next += 1;
                continue;
            }
            let data = self
                .alloc
                .alloc_copy(&e.data)
                .map_err(|_| Error::Alloc("subtitle packet".into()))?;
            let mut side_data = Vec::new();
            if !e.addition.is_empty() {
                side_data.try_reserve_exact(1).map_err(oom)?;
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(e.addition.len()).map_err(oom)?;
                bytes.extend_from_slice(&e.addition);
                side_data.push(huitzil_core::SideData {
                    kind: huitzil_core::SideDataKind::BlockAdditional,
                    id: 1,
                    mapping_type: 0,
                    data: bytes,
                });
            }
            self.next += 1;
            return Ok(Some(Packet {
                side_data,
                track_id: 1,
                pts: Some(e.start),
                dts: Some(e.start),
                duration: e.end - e.start,
                keyframe: true,
                pos: e.pos,
                data,
                trim_start_samples: 0,
                trim_end_samples: 0,
            }));
        }
        Ok(None)
    }
    /// The landing time is the exact requested display time, even in gaps or past EOF.
    /// Active packets retain their original (possibly earlier) timestamps.
    pub fn seek(&mut self, time_us: i64) -> Result<SeekOutcome, Error> {
        self.next = 0;
        self.target = time_us;
        Ok(SeekOutcome::Done { landed_us: time_us })
    }
    /// Text is fully resident and never requests a source reopen.
    pub fn resume(&mut self, _source: S, _timeline: Timeline) -> Result<(), Error> {
        Err(Error::NotContinuation)
    }
}
