// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust ISOBMFF box parsers for forward-only fragmented MP4.

use huitzil_core::{
    AudioParams, CodecConfig, CodecId, ColorInfo, ContentLightLevel, Diagnostic, Limits,
    MasteringDisplay, NalFormat, Rational, Track, TrackKind, VideoParams,
};

use super::stbl::{
    Composition, Layout, Plain, Table, composition_entries, finalize_table, load_chunks,
    load_times, parse_co64, parse_stco, parse_stss, parse_stsz, parse_stz2, run_data,
};
use super::{Error, packed_runs::List};

/// 4-byte box type (FourCC).
pub type FourCc = [u8; 4];

/// Parsed box header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxHeader {
    pub box_type: FourCc,
    /// Total box size in bytes, or `None` if `size == 0` (extends to EOF).
    pub total_size: Option<u64>,
    /// Header length in bytes (8, 16, 24, or 32).
    pub header_size: u64,
}

impl BoxHeader {
    /// Payload size in bytes, or `None` if the box extends to EOF.
    #[must_use]
    pub fn payload_size(&self) -> Option<u64> {
        self.total_size.map(|s| s.saturating_sub(self.header_size))
    }
}

/// Low-level big-endian cursor over an in-memory byte slice.
#[derive(Debug, Clone)]
pub struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    #[must_use]
    pub fn position(&self) -> usize {
        self.pos
    }

    #[must_use]
    pub fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        let new_pos = self.pos.checked_add(n)?;
        if new_pos > self.data.len() {
            return None;
        }
        self.pos = new_pos;
        Some(())
    }

    pub fn read_bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.data.len() {
            return None;
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Some(slice)
    }

    pub fn read_u8(&mut self) -> Option<u8> {
        self.read_bytes(1).map(|b| b[0])
    }

    pub fn read_u16(&mut self) -> Option<u16> {
        let b = self.read_bytes(2)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn read_i16(&mut self) -> Option<i16> {
        self.read_u16().map(|v| v as i16)
    }

    pub fn read_u24(&mut self) -> Option<u32> {
        let b = self.read_bytes(3)?;
        Some(u32::from_be_bytes([0, b[0], b[1], b[2]]))
    }

    pub fn read_u32(&mut self) -> Option<u32> {
        let b = self.read_bytes(4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_i32(&mut self) -> Option<i32> {
        self.read_u32().map(|v| v as i32)
    }

    pub fn read_u64(&mut self) -> Option<u64> {
        let b = self.read_bytes(8)?;
        Some(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn read_i64(&mut self) -> Option<i64> {
        self.read_u64().map(|v| v as i64)
    }

    pub fn read_fourcc(&mut self) -> Option<FourCc> {
        let b = self.read_bytes(4)?;
        Some([b[0], b[1], b[2], b[3]])
    }

    /// Reads a full-box header (`version: u8`, `flags: u24`).
    pub fn read_full_box_header(&mut self) -> Option<(u8, u32)> {
        let version = self.read_u8()?;
        let flags = self.read_u24()?;
        Some((version, flags))
    }

    /// Reads the next child box `(fourcc, payload)` from this cursor.
    pub fn next_box(&mut self) -> Option<(FourCc, &'a [u8])> {
        if self.remaining() < 8 {
            return None;
        }
        let start = self.pos;
        let size32 = self.read_u32()?;
        let box_type = self.read_fourcc()?;
        let total_size: usize = match size32 {
            0 => self.data.len() - start,
            1 => {
                let size64 = self.read_u64()?;
                usize::try_from(size64).ok()?
            }
            s => s as usize,
        };
        let mut header_len = self.pos - start;
        if &box_type == b"uuid" {
            self.skip(16)?;
            header_len += 16;
        }
        if total_size < header_len {
            return None;
        }
        let payload_len = total_size - header_len;
        let payload = self.read_bytes(payload_len)?;
        Some((box_type, payload))
    }
}

pub type MoovData = Movie<Plain>;
pub type ParsedTrack = MovieTrack<Plain>;

/// Movie-level metadata parsed from `moov`.
#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct Movie<L: Layout> {
    pub movie_timescale: u32,
    pub tracks: Vec<MovieTrack<L>>,
    pub trex_defaults: Vec<Trex>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Per-track metadata parsed from `trak`.
#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct MovieTrack<L: Layout> {
    pub track: Track,
    /// Presentation timestamp offset in track timescale derived from `elst`.
    pub edit_offset: i64,
    /// Compact sample table parsed from `stbl`.
    pub sample_table: Table<L>,
}

/// Track Extends (`trex`) default values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trex {
    pub track_id: u32,
    pub default_sample_description_index: u32,
    pub default_sample_duration: u32,
    pub default_sample_size: u32,
    pub default_sample_flags: u32,
}

/// Edit list entry (`elst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElstEntry {
    pub segment_duration: u64,
    pub media_time: i64,
    pub media_rate_integer: i16,
}

/// Movie fragment (`moof`) parsed data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoofData {
    pub sequence_number: u32,
    pub trafs: Vec<TrafData>,
}

/// Track fragment (`traf`) parsed data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrafData {
    pub tfhd: Tfhd,
    pub base_media_decode_time: Option<u64>,
    pub truns: Vec<Trun>,
}

/// Track Fragment Header (`tfhd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tfhd {
    pub track_id: u32,
    pub base_data_offset: Option<u64>,
    pub default_sample_description_index: Option<u32>,
    pub default_sample_duration: Option<u32>,
    pub default_sample_size: Option<u32>,
    pub default_sample_flags: Option<u32>,
    pub duration_is_empty: bool,
    pub default_base_is_moof: bool,
}

/// Track Run (`trun`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trun {
    pub version: u8,
    pub data_offset: Option<i32>,
    pub first_sample_flags: Option<u32>,
    pub samples: Vec<TrunSample>,
}

/// Single sample entry inside a `trun`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrunSample {
    pub duration: Option<u32>,
    pub size: Option<u32>,
    pub flags: Option<u32>,
    pub composition_time_offset: i64,
}

/// Parses a `moov` box payload.
pub fn parse_moov(payload: &[u8], limits: &Limits) -> Result<MoovData, &'static str> {
    parse_movie(payload, limits, &mut 0).map_err(|e| match e {
        Error::InvalidHeader(_) => "too many tracks in moov",
        _ => "out of memory allocating sample runs",
    })
}

pub(super) fn parse_movie<L: Layout>(
    payload: &[u8],
    limits: &Limits,
    remaining: &mut u64,
) -> Result<Movie<L>, Error> {
    let mut cur = Cursor::new(payload);
    let mut movie_timescale = 1000u32;
    let mut raw_traks: Vec<RawTrak<L>> = Vec::new();
    let mut trex_defaults = Vec::new();
    let mut diagnostics = Vec::new();

    while let Some((box_type, box_data)) = cur.next_box() {
        match &box_type {
            b"mvhd" => {
                if let Some(ts) = parse_mvhd_timescale(box_data) {
                    movie_timescale = ts;
                }
            }
            b"trak" => {
                if raw_traks.len() >= limits.max_tracks {
                    return Err(Error::InvalidHeader("too many tracks in moov".into()));
                }
                if let Some(t) =
                    parse_trak(box_data, &mut diagnostics, remaining, limits.max_box_size)?
                {
                    raw_traks.push(t);
                }
            }
            b"mvex" => {
                parse_mvex(box_data, &mut trex_defaults);
            }
            _ => {}
        }
    }

    let mut tracks = Vec::with_capacity(raw_traks.len());
    for mut rt in raw_traks {
        rt.sample_table.joined_bytes = joined_bytes(&rt.track.codec, limits);
        let edit_offset = compute_edit_offset(&rt.elst, movie_timescale, rt.track.time_base.den);
        tracks.push(MovieTrack {
            track: rt.track,
            edit_offset,
            sample_table: rt.sample_table,
        });
    }

    Ok(Movie {
        movie_timescale,
        tracks,
        trex_defaults,
        diagnostics,
    })
}

/// Computes the presentation/decode timestamp offset from `elst` entries (rule `MP4-D04`).
///
/// Matches ffprobe's convention: an initial empty edit (`media_time == -1`) adds a positive
/// delay converted from movie timescale to track timescale; the first media edit's
/// `media_time > 0` subtracts that media time so the first displayed sample starts at `delay`.
#[must_use]
pub fn compute_edit_offset(
    entries: &[ElstEntry],
    movie_timescale: u32,
    track_timescale: u32,
) -> i64 {
    if entries.is_empty() || track_timescale == 0 {
        return 0;
    }
    let mut delay: i64 = 0;
    for entry in entries {
        if entry.media_time == -1 {
            if movie_timescale > 0 {
                // Rounded to the nearest tick: a 1024/44100 s empty edit in a 1/15360 track is
                // 356.66 ticks, and ffprobe reports 357 (`huitzil-hls` `fmp4_vod` fixture).
                let num = (entry.segment_duration as i128) * (track_timescale as i128);
                let den = movie_timescale as i128;
                let scaled = (num + den / 2) / den;
                delay = delay.saturating_add(crate::sat_i64(scaled));
            }
        } else {
            return delay.saturating_sub(entry.media_time);
        }
    }
    delay
}

/// Parses `mvhd` timescale (QTFF, Movie Header Atom).
pub fn parse_mvhd_timescale(payload: &[u8]) -> Option<u32> {
    let mut cur = Cursor::new(payload);
    let (version, _flags) = cur.read_full_box_header()?;
    match version {
        0 => {
            cur.skip(8)?; // creation_time(4) + modification_time(4)
            cur.read_u32()
        }
        1 => {
            cur.skip(16)?; // creation_time(8) + modification_time(8)
            cur.read_u32()
        }
        _ => None,
    }
}

/// How large a packet of several PCM samples may get (`MP4-D53`).
fn joined_bytes(config: &CodecConfig, limits: &Limits) -> u32 {
    let (bits, Some(audio)) = (
        match config.codec {
            CodecId::Pcm { bits, .. } => bits,
            CodecId::PcmS8 => 8,
            _ => return 0,
        },
        &config.audio,
    ) else {
        return 0;
    };
    let frame = u64::from(audio.channels) * u64::from(bits / 8);
    (1024 * frame).min(64 * 1024).min(limits.max_packet_size) as u32
}

struct RawTrak<L: Layout> {
    track: Track,
    elst: Vec<ElstEntry>,
    sample_table: Table<L>,
}

fn parse_trak<L: Layout>(
    payload: &[u8],
    diagnostics: &mut Vec<Diagnostic>,
    remaining: &mut u64,
    limit: u64,
) -> Result<Option<RawTrak<L>>, Error> {
    let mut cur = Cursor::new(payload);
    let mut track_id: Option<u32> = None;
    let mut enabled = true;
    let mut elst = Vec::new();
    let mut timescale: u32 = 0;
    let mut duration: Option<i64> = None;
    let mut language: Option<String> = None;
    let mut kind = TrackKind::Other;
    let mut codec: Option<CodecConfig> = None;
    let mut sample_table = Table::<L>::default();

    while let Some((box_type, box_data)) = cur.next_box() {
        match &box_type {
            b"tkhd" => {
                if let Some((id, is_enabled)) = parse_tkhd(box_data) {
                    track_id = Some(id);
                    enabled = is_enabled;
                }
            }
            b"edts" => {
                let mut ecur = Cursor::new(box_data);
                while let Some((ebt, ebd)) = ecur.next_box() {
                    if &ebt == b"elst" {
                        elst = parse_elst(ebd);
                    }
                }
            }
            b"mdia" => {
                let mut mcur = Cursor::new(box_data);
                while let Some((mbt, mbd)) = mcur.next_box() {
                    match &mbt {
                        b"mdhd" => {
                            if let Some((ts, dur, lang)) = parse_mdhd(mbd) {
                                timescale = ts;
                                duration = dur;
                                language = lang;
                            }
                        }
                        b"hdlr" => {
                            if let Some(k) = parse_hdlr(mbd) {
                                kind = k;
                            }
                        }
                        b"minf" => {
                            let (c, stbl) =
                                parse_minf(mbd, track_id, diagnostics, remaining, limit)?;
                            if let Some(c) = c {
                                codec = Some(c);
                            }
                            sample_table = stbl;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let Some(id) = track_id else {
        return Ok(None);
    };
    let codec = codec.unwrap_or(CodecConfig {
        codec: CodecId::Unknown(*b"????"),
        extradata: Vec::new(),
        video: None,
        audio: None,
        nal_format: None,
    });
    let time_base = Rational::new(1, if timescale == 0 { 1 } else { timescale });

    Ok(Some(RawTrak {
        track: Track {
            block_addition_mappings: Vec::new(),
            id,
            kind,
            time_base,
            codec,
            language,
            default: enabled,
            duration,
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
        },
        elst,
        sample_table,
    }))
}

/// Parses `tkhd` (QTFF, Track Header Atom). Returns `(track_id, enabled)`.
pub fn parse_tkhd(payload: &[u8]) -> Option<(u32, bool)> {
    let mut cur = Cursor::new(payload);
    let (version, flags) = cur.read_full_box_header()?;
    let enabled = (flags & 0x000001) != 0;
    match version {
        0 => {
            cur.skip(8)?; // creation + modification
            let id = cur.read_u32()?;
            Some((id, enabled))
        }
        1 => {
            cur.skip(16)?; // creation + modification
            let id = cur.read_u32()?;
            Some((id, enabled))
        }
        _ => None,
    }
}

/// Parses `elst` (QTFF, Edit List Atom).
pub fn parse_elst(payload: &[u8]) -> Vec<ElstEntry> {
    let mut cur = Cursor::new(payload);
    let Some((version, _flags)) = cur.read_full_box_header() else {
        return Vec::new();
    };
    let Some(count) = cur.read_u32() else {
        return Vec::new();
    };
    let count = (count as usize).min(1024);
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = match version {
            0 => {
                let Some(seg) = cur.read_u32() else { break };
                let Some(mt) = cur.read_i32() else { break };
                let Some(rate) = cur.read_i16() else { break };
                if cur.skip(2).is_none() {
                    break;
                }
                ElstEntry {
                    segment_duration: u64::from(seg),
                    media_time: i64::from(mt),
                    media_rate_integer: rate,
                }
            }
            1 => {
                let Some(seg) = cur.read_u64() else { break };
                let Some(mt) = cur.read_i64() else { break };
                let Some(rate) = cur.read_i16() else { break };
                if cur.skip(2).is_none() {
                    break;
                }
                ElstEntry {
                    segment_duration: seg,
                    media_time: mt,
                    media_rate_integer: rate,
                }
            }
            _ => break,
        };
        entries.push(entry);
    }
    entries
}

/// Parses `mdhd` (QTFF, Media Header Atom). Returns `(timescale, duration, language)`.
pub fn parse_mdhd(payload: &[u8]) -> Option<(u32, Option<i64>, Option<String>)> {
    let mut cur = Cursor::new(payload);
    let (version, _flags) = cur.read_full_box_header()?;
    let (timescale, duration) = match version {
        0 => {
            cur.skip(8)?;
            let ts = cur.read_u32()?;
            let dur = cur.read_u32()?;
            let dur = if dur == 0 || dur == u32::MAX {
                None
            } else {
                Some(i64::from(dur))
            };
            (ts, dur)
        }
        1 => {
            cur.skip(16)?;
            let ts = cur.read_u32()?;
            let dur = cur.read_u64()?;
            let dur = if dur == 0 || dur == u64::MAX {
                None
            } else {
                i64::try_from(dur).ok()
            };
            (ts, dur)
        }
        _ => return None,
    };
    let lang_bits = cur.read_u16()?;
    let language = decode_iso639_lang(lang_bits);
    Some((timescale, duration, language))
}

fn decode_iso639_lang(bits: u16) -> Option<String> {
    let c1 = ((bits >> 10) & 0x1F) as u8;
    let c2 = ((bits >> 5) & 0x1F) as u8;
    let c3 = (bits & 0x1F) as u8;
    if c1 == 0 || c2 == 0 || c3 == 0 {
        return None;
    }
    let s = [c1 + 0x60, c2 + 0x60, c3 + 0x60];
    if s == *b"und" {
        return None;
    }
    String::from_utf8(s.to_vec()).ok()
}

/// Parses `hdlr` (QTFF, Handler Reference Atom).
pub fn parse_hdlr(payload: &[u8]) -> Option<TrackKind> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header()?;
    cur.skip(4)?; // pre_defined / component_type
    let handler_type = cur.read_fourcc()?;
    Some(match &handler_type {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        b"subt" | b"sbtl" | b"text" | b"clcp" => TrackKind::Subtitle,
        _ => TrackKind::Other,
    })
}

fn parse_minf<L: Layout>(
    minf_payload: &[u8],
    track_id: Option<u32>,
    diagnostics: &mut Vec<Diagnostic>,
    remaining: &mut u64,
    limit: u64,
) -> Result<(Option<CodecConfig>, Table<L>), Error> {
    let mut cur = Cursor::new(minf_payload);
    let mut codec = None;
    let mut table = Table::<L>::default();
    while let Some((bt, bd)) = cur.next_box() {
        if &bt == b"stbl" {
            let mut scur = Cursor::new(bd);
            while let Some((sbt, sbd)) = scur.next_box() {
                match &sbt {
                    b"stsd" => {
                        codec = parse_stsd(sbd);
                    }
                    b"stts" if sbd.len() >= 8 => {
                        table.stts = load_times(sbd, track_id, diagnostics, remaining, limit)?;
                    }
                    b"ctts" if sbd.len() >= 8 => {
                        let version = sbd[0];
                        let entries = L::Composition::load(
                            composition_entries(run_data(sbd, 8), version),
                            remaining,
                            limit,
                        )?;
                        table.ctts = Some(Composition { version, entries });
                    }
                    b"stsc" if sbd.len() >= 8 => {
                        table.stsc = load_chunks(sbd, track_id, diagnostics, remaining, limit)?;
                    }
                    b"stsz" => {
                        if let Ok(v) = parse_stsz(sbd) {
                            table.sizes = v;
                        }
                    }
                    b"stz2" => {
                        if let Ok(v) = parse_stz2(sbd) {
                            table.sizes = v;
                        }
                    }
                    b"stco" => {
                        if let Ok(v) = parse_stco(sbd) {
                            table.chunks = v;
                        }
                    }
                    b"co64" => {
                        if let Ok(v) = parse_co64(sbd) {
                            table.chunks = v;
                        }
                    }
                    b"stss" => {
                        if let Ok(v) = parse_stss(sbd) {
                            table.stss = Some(v);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let finalized = finalize_table(table, track_id, diagnostics);
    Ok((codec, finalized))
}

/// Parses `stsd` (QTFF, Sample Description Atom) and returns the first sample entry's `CodecConfig`.
pub fn parse_stsd(payload: &[u8]) -> Option<CodecConfig> {
    let mut cur = Cursor::new(payload);
    let (version, _flags) = cur.read_full_box_header()?;
    let entry_count = cur.read_u32()?;
    if entry_count == 0 {
        return None;
    }
    let (fourcc, entry_data) = cur.next_box()?;
    parse_sample_entry(version, fourcc, entry_data)
}

fn parse_sample_entry(box_version: u8, fourcc: FourCc, data: &[u8]) -> Option<CodecConfig> {
    let codec = match &fourcc {
        // MP4-D33. Dolby Vision entries use their base codec configuration.
        b"avc1" | b"avc3" | b"dva1" | b"dvav" => CodecId::H264,
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => CodecId::Hevc,
        b"av01" | b"dav1" => CodecId::Av1,
        b"vp09" => CodecId::Vp9,
        b"mp4v" | b"XVID" | b"DIVX" | b"DX50" | b"FMP4" | b"MP4V" => CodecId::Mpeg4Visual,
        b"vc-1" => CodecId::Vc1,
        // MP4-D32. DTS-UHD shares the DTS codec ID.
        b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" | b"dtsx" => CodecId::Dts,
        b"mlpa" => CodecId::TrueHd,
        b"mp4a" => CodecId::Aac,
        b"ac-3" => CodecId::Ac3,
        b"ec-3" => CodecId::Eac3,
        b"Opus" => CodecId::Opus,
        b"fLaC" => CodecId::Flac,
        b"alac" => CodecId::Alac,
        b"c608" => CodecId::Cea608, // MP4-D51
        b"lpcm" => lpcm(data).unwrap_or(CodecId::Unknown(fourcc)),
        b"sowt" | b"twos" => match *data.get(18..20)? {
            [0, 8] => CodecId::PcmS8,
            [0, bits @ (16 | 24 | 32)] => CodecId::Pcm {
                bits,
                float: false,
                big_endian: &fourcc == b"twos",
            },
            _ => CodecId::Unknown(fourcc),
        },
        b"in24" | b"in32" | b"fl32" | b"fl64" | b"raw " => CodecId::Pcm {
            bits: match &fourcc {
                b"in24" => 24,
                b"fl64" => 64,
                b"raw " => 8,
                _ => 32,
            },
            float: matches!(&fourcc, b"fl32" | b"fl64"),
            big_endian: true, // unless enda says otherwise
        },
        // MP4-D54. pcmC says what it is.
        b"ipcm" | b"fpcm" => CodecId::Pcm {
            bits: 0,
            float: &fourcc == b"fpcm",
            big_endian: true,
        },
        _ => CodecId::Unknown(fourcc),
    };

    let unknown = |codec| CodecConfig {
        codec,
        extradata: Vec::new(),
        video: None,
        audio: None,
        nal_format: None,
    };
    match codec {
        CodecId::H264 | CodecId::Hevc | CodecId::Av1 | CodecId::Vp9 => {
            parse_visual_sample_entry(codec, fourcc, data)
        }
        // Too short to describe a picture, or another codec in an `mp4v` entry: at least keep its name.
        CodecId::Mpeg4Visual | CodecId::Vc1 => parse_visual_sample_entry(codec, fourcc, data)
            .or_else(|| Some(unknown(CodecId::Unknown(fourcc)))),
        CodecId::Dts
        | CodecId::TrueHd
        | CodecId::Aac
        | CodecId::Ac3
        | CodecId::Eac3
        | CodecId::Opus
        | CodecId::Alac
        | CodecId::Pcm { .. }
        | CodecId::PcmS8
        | CodecId::Flac => parse_audio_sample_entry(codec, box_version, fourcc, data),
        _ => Some(unknown(codec)),
    }
}

fn parse_visual_sample_entry(
    mut codec: CodecId,
    entry_fourcc: FourCc,
    data: &[u8],
) -> Option<CodecConfig> {
    // VisualSampleEntry fixed header after box header is 78 bytes:
    // 6 reserved + 2 data_reference_index + 16 pre_defined/reserved + 2 width + 2 height
    // + 4 horizres + 4 vertres + 4 reserved + 2 frame_count + 32 compressorname + 2 depth + 2 pre_defined
    let mut cur = Cursor::new(data);
    cur.skip(24)?;
    let width = cur.read_u16()?;
    let height = cur.read_u16()?;
    cur.skip(50)?; // 78 - 28 = 50

    let mut extradata = Vec::new();
    let mut nal_format = None;
    let mut sample_aspect_ratio = None;
    let mut color = None;
    let mut mastering_display = None;
    let mut content_light = None;
    let mut field_order = None;
    let mut dolby_vision_config = None;

    while let Some((bt, bd)) = cur.next_box() {
        match &bt {
            // MP4-D31. QuickTime codes 9 and 14 differ from Matroska.
            b"fiel" => {
                field_order = match bd {
                    [1, _] => Some(huitzil_core::FieldOrder::Progressive),
                    [2, 1 | 14] => Some(huitzil_core::FieldOrder::TopFirst),
                    [2, 6 | 9] => Some(huitzil_core::FieldOrder::BottomFirst),
                    [2, _] => Some(huitzil_core::FieldOrder::Interlaced),
                    _ => None,
                }
            }
            b"avcC" => {
                extradata = bd.to_vec();
                if bd.len() >= 5 {
                    nal_format = Some(NalFormat::LengthPrefixed((bd[4] & 0x03) + 1));
                }
            }
            b"hvcC" => {
                extradata = bd.to_vec();
                if bd.len() >= 22 {
                    nal_format = Some(NalFormat::LengthPrefixed((bd[21] & 0x03) + 1));
                }
            }
            b"av1C" | b"vpcC" => {
                extradata = bd.to_vec();
            }
            b"esds" if codec == CodecId::Mpeg4Visual => {
                let (oti, dsi) = parse_esds(bd);
                // MP4-D57
                codec = match oti {
                    Some(0x20) | None => CodecId::Mpeg4Visual,
                    Some(0x60..=0x65) => CodecId::Mpeg2Video,
                    Some(0x6A) => CodecId::Mpeg1Video,
                    Some(0xA3) => CodecId::Vc1,
                    Some(_) => return None,
                };
                if let Some(d) = dsi {
                    extradata = d.to_vec();
                }
            }
            b"dvc1" if codec == CodecId::Vc1 => {
                // SMPTE RP 2025 VC1SpecificBox: 7-byte fixed header followed by raw sequence/entry-point headers.
                extradata = bd.get(7..).unwrap_or_default().to_vec();
            }
            // MP4-D40. Explicit pixel spacing takes priority over the SPS.
            b"pasp" => {
                let mut spacing = Cursor::new(bd);
                if let (Some(x), Some(y)) = (spacing.read_u32(), spacing.read_u32()) {
                    sample_aspect_ratio = crate::reduced_rate(x, y.into());
                }
            }
            b"colr" => {
                color = parse_colr(bd);
            }
            b"mdcv" => {
                mastering_display = parse_mdcv(bd);
            }
            b"clli" => {
                content_light = parse_clli(bd);
            }
            b"dvcC" | b"dvvC" => {
                dolby_vision_config = Some(bd.to_vec());
            }
            b"btrt" => {
                // Bitrate box recognized and skipped (no field in VideoParams).
            }
            _ => {}
        }
    }

    Some(CodecConfig {
        codec,
        extradata,
        video: Some(VideoParams {
            width,
            height,
            color,
            mastering_display,
            content_light,
            dolby_vision_config,
            frame_rate: None,
            field_order,
            sample_aspect_ratio,
            rotation_degrees: None,
            fourcc: Some(entry_fourcc),
        }),
        audio: None,
        nal_format,
    })
}

// MP4-D49. QTFF Sound Sample Description Version 2, LPCM flag values.
fn lpcm(data: &[u8]) -> Option<CodecId> {
    let mut cur = Cursor::new(data);
    cur.skip(8)?;
    if cur.read_u16()? != 2 {
        return None;
    }
    cur.skip(30)?;
    let channels = cur.read_u32()?;
    cur.skip(4)?;
    let bits = u8::try_from(cur.read_u32()?).ok()?;
    let flags = cur.read_u32()?;
    let bytes = cur.read_u32()?;
    let frames = cur.read_u32()?;
    const FLOAT: u32 = 1;
    const BIG_ENDIAN: u32 = 2;
    const SIGNED: u32 = 4;
    const PACKED: u32 = 8;
    if !(1..=u16::MAX as u32).contains(&channels)
        || frames != 1
        || bytes != channels * u32::from(bits / 8)
        || flags & !(FLOAT | BIG_ENDIAN | SIGNED) != PACKED
    {
        return None;
    }
    match (flags & (FLOAT | SIGNED), bits) {
        (SIGNED, 8) => Some(CodecId::PcmS8),
        (0, 8) | (SIGNED, 16 | 24 | 32) | (FLOAT, 32 | 64) => Some(CodecId::Pcm {
            bits,
            float: flags & FLOAT != 0,
            big_endian: flags & BIG_ENDIAN != 0,
        }),
        _ => None,
    }
}

/// A sample rate in the first `bits` bits after `pos`, unless it is zero.
fn rate_at(data: &[u8], pos: usize, bits: u32) -> Option<u32> {
    let bytes = data.get(pos..)?.first_chunk()?;
    Some(u32::from_be_bytes(*bytes) >> (32 - bits)).filter(|&rate| rate != 0)
}

fn parse_audio_sample_entry(
    mut codec: CodecId,
    box_version: u8,
    fourcc: FourCc,
    data: &[u8],
) -> Option<CodecConfig> {
    // MP4-D34. dtsh and OTI AA do not distinguish HRA from MA.
    use huitzil_core::AudioProfile::*;
    let mut profile = match &fourcc {
        b"dtsc" => Some(DtsCore),
        b"dtsl" => Some(DtsHdMa),
        b"dtse" => Some(DtsExpress),
        b"dtsx" => Some(DtsUhd),
        _ => None,
    };
    // AudioSampleEntry fixed header after box header:
    // 6 reserved + 2 data_reference_index + 2 version + 2 revision + 4 vendor
    // + 2 channelcount + 2 samplesize + 2 compression_id + 2 packet_size + 4 samplerate
    let mut cur = Cursor::new(data);
    cur.skip(8)?; // reserved(6) + data_ref_idx(2)
    let version = cur.read_u16()?;
    cur.skip(6)?; // revision(2) + vendor(4)
    let mut channels = cur.read_u16()?;
    cur.skip(6)?; // samplesize(2) + compression_id(2) + packet_size(2)
    let raw_rate = cur.read_u32()?;
    // MP4-D39. mlpa stores integer Hz. Above the TrueHD maximum, tolerate 16.16.
    let mut sample_rate = if &fourcc == b"mlpa" && raw_rate <= 192_000 {
        raw_rate
    } else {
        raw_rate >> 16
    };

    // QTFF Sound Sample Description version 1 adds 16 bytes; version 2 adds 36 bytes.
    // MP4-D55. In MP4, where the box around it has version 1 too, it adds none.
    if version == 1 && box_version == 0 {
        cur.skip(16)?;
    } else if version == 2 {
        // MP4-D47. The fields above only hold placeholders.
        cur.skip(4)?;
        sample_rate = f64::from_bits(cur.read_u64()?) as u32;
        channels = u16::try_from(cur.read_u32()?).unwrap_or(0);
        cur.skip(20)?;
    }

    let mut extradata = Vec::new();

    // QuickTime puts the boxes inside wave (MP4-D47).
    let mut open = vec![cur];
    while let Some(cur) = open.last_mut() {
        let Some((bt, bd)) = cur.next_box() else {
            open.pop();
            continue;
        };
        match &bt {
            b"wave" => open.push(Cursor::new(bd)),
            // MP4-D32. Only mp4a starts as AAC. An explicit unknown OTI
            // must not turn arbitrary decoder data into AudioSpecificConfig.
            b"esds" if codec == CodecId::Aac => {
                let (oti, dsi) = parse_esds(bd);
                profile = match oti {
                    Some(0xa9) => Some(DtsCore),
                    Some(0xab) => Some(DtsHdMa),
                    Some(0xac) => Some(DtsExpress),
                    Some(0xb2 | 0xb3) => Some(DtsUhd),
                    _ => None,
                };
                codec = match oti {
                    None | Some(0x40 | 0x66..=0x68) => CodecId::Aac,
                    Some(0x69 | 0x6b) => CodecId::Mp3,
                    Some(0xa5) => CodecId::Ac3,
                    Some(0xa6) => CodecId::Eac3,
                    Some(0xa9..=0xac | 0xb2 | 0xb3) => CodecId::Dts,
                    Some(_) => CodecId::Unknown(*b"mp4a"),
                };
                extradata = if codec == CodecId::Aac {
                    dsi.unwrap_or_default().to_vec()
                } else {
                    Vec::new()
                };
            }
            b"dac3" | b"dec3" | b"dfLa" | b"ddts" | b"udts" | b"dmlp" => {
                // MP4-D35: Dolby TrueHD in ISOBMFF §2.5 dmlp lacks substream_info.
                if codec == CodecId::Eac3 && &bt == b"dec3" {
                    profile = crate::audio_profile::dec3_profile(bd);
                }
                if matches!(
                    (codec, &bt),
                    (CodecId::Ac3, b"dac3") | (CodecId::Eac3, b"dec3")
                ) && let Some(n) =
                    crate::audio_profile::dolby_channels(bd, codec == CodecId::Eac3)
                {
                    channels = n;
                }
                if codec == CodecId::Dts && &bt == b"ddts" && bd.len() >= 20 {
                    // TS 102 114 Table E-2, StreamConstruction.
                    profile = match bd[13] >> 1 & 31 {
                        1 | 19 => Some(DtsCore),
                        2 | 3 | 5 | 20 => Some(DtsEs),
                        4 => Some(Dts9624),
                        6..=13 => Some(DtsHdHra),
                        14..=17 | 21 => Some(DtsHdMa),
                        18 => Some(DtsExpress),
                        _ => profile,
                    };
                }
                if &bt == b"dfLa" {
                    // MP4-D55. 20 bits in STREAMINFO, after two headers of 4 bytes.
                    sample_rate = rate_at(bd, 18, 20).unwrap_or(sample_rate);
                }
                extradata = bd.to_vec();
            }
            b"enda" if matches!(&fourcc, b"in24" | b"in32" | b"fl32" | b"fl64") => {
                if let CodecId::Pcm { big_endian, .. } = &mut codec {
                    *big_endian = bd.get(..2) != Some(&[0, 1]);
                }
            }
            // MP4-D55. The sample entry has no room for rates above 65,535 Hz.
            b"srat" => sample_rate = rate_at(bd, 4, 32).unwrap_or(sample_rate),
            b"pcmC" if matches!(&fourcc, b"ipcm" | b"fpcm") => {
                if let CodecId::Pcm {
                    bits,
                    float,
                    big_endian,
                } = &mut codec
                    && let Some(&[0, _, _, _, flags, size]) = bd.first_chunk::<6>()
                    && matches!((*float, size), (false, 16 | 24 | 32) | (true, 32 | 64))
                {
                    *bits = size;
                    *big_endian = flags & 1 == 0;
                }
            }
            b"alac" if codec == CodecId::Alac => {
                extradata = u32::try_from(bd.len() + 8).ok()?.to_be_bytes().to_vec();
                extradata.extend_from_slice(b"alac");
                sample_rate = rate_at(bd, 24, 32).unwrap_or(sample_rate);
                extradata.extend_from_slice(bd);
            }
            b"dOps" => {
                extradata = bd.to_vec();
                // Opus in ISOBMFF §4.3.2: version(1), OutputChannelCount(1), PreSkip(2), InputSampleRate(4)
                if bd.len() >= 8 {
                    channels = u16::from(bd[1]);
                    sample_rate = 48_000;
                }
            }
            b"btrt" => {}
            _ => {}
        }
    }

    if let CodecId::Pcm { bits: 0, .. } = codec {
        codec = CodecId::Unknown(fourcc);
    }

    Some(CodecConfig {
        codec,
        extradata,
        video: None,
        audio: Some(AudioParams {
            profile,
            sample_rate,
            channels,
            bits_per_sample: None,
        }),
        nal_format: None,
    })
}

/// Extracts the DecoderSpecificInfo (tag 0x05) payload from an `esds` box (QTFF, Elementary Stream Descriptor Atom).
pub fn parse_esds_dsi(payload: &[u8]) -> Option<Vec<u8>> {
    parse_esds(payload).1.map(<[u8]>::to_vec)
}

fn parse_esds(payload: &[u8]) -> (Option<u8>, Option<&[u8]>) {
    let descriptors = payload.get(4..).unwrap_or_default(); // FullBox header
    let oti = find_descriptor_tag(&mut Cursor::new(descriptors), 0x04, 2)
        .and_then(|body| body.first().copied());
    (
        oti,
        find_descriptor_tag(&mut Cursor::new(descriptors), 0x05, 2),
    )
}

fn read_descriptor_len(cur: &mut Cursor<'_>) -> Option<usize> {
    let mut len: usize = 0;
    for _ in 0..4 {
        let b = cur.read_u8()?;
        len = (len << 7) | usize::from(b & 0x7F);
        if (b & 0x80) == 0 {
            return Some(len);
        }
    }
    None
}

// At most ES_Descriptor -> DecoderConfigDescriptor -> DecoderSpecificInfo.
fn find_descriptor_tag<'a>(cur: &mut Cursor<'a>, target_tag: u8, depth: u8) -> Option<&'a [u8]> {
    while cur.remaining() > 0 {
        let tag = cur.read_u8()?;
        let len = read_descriptor_len(cur)?;
        let body = cur.read_bytes(len)?;
        if tag == target_tag {
            return Some(body);
        }
        if depth == 0 {
            continue;
        }
        let mut sub = Cursor::new(body);
        match tag {
            // ES_DescrTag (0x03): ES_ID(2), flags(1), optional fields, then nested descriptors
            0x03 => {
                sub.skip(2)?;
                let flags = sub.read_u8()?;
                if (flags & 0x80) != 0 {
                    sub.skip(2)?; // dependsOn_ES_ID
                }
                if (flags & 0x40) != 0 {
                    let url_len = usize::from(sub.read_u8()?);
                    sub.skip(url_len)?;
                }
                if (flags & 0x20) != 0 {
                    sub.skip(2)?; // OCR_ES_Id
                }
                if let Some(found) = find_descriptor_tag(&mut sub, target_tag, depth - 1) {
                    return Some(found);
                }
            }
            // DecoderConfigDescrTag (0x04): 13 fixed bytes, then nested DecoderSpecificInfo
            0x04 => {
                sub.skip(13)?;
                if let Some(found) = find_descriptor_tag(&mut sub, target_tag, depth - 1) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parses `colr` (nclx / nclc) colour information.
pub fn parse_colr(payload: &[u8]) -> Option<ColorInfo> {
    let mut cur = Cursor::new(payload);
    let colour_type = cur.read_fourcc()?;
    if &colour_type != b"nclx" && &colour_type != b"nclc" {
        return None;
    }
    let primaries = cur.read_u16()?;
    let transfer = cur.read_u16()?;
    let matrix = cur.read_u16()?;
    let full_range = if &colour_type == b"nclx" && cur.remaining() >= 1 {
        Some((cur.read_u8()? & 0x80) != 0)
    } else {
        None
    };
    Some(ColorInfo {
        primaries,
        transfer,
        matrix,
        full_range,
    })
}

/// Parses `mdcv` (Apple HDR Metadata for Apple Devices: Mastering Display Colour Volume).
pub fn parse_mdcv(payload: &[u8]) -> Option<MasteringDisplay> {
    let mut cur = Cursor::new(payload);
    let p0 = (cur.read_u16()?, cur.read_u16()?);
    let p1 = (cur.read_u16()?, cur.read_u16()?);
    let p2 = (cur.read_u16()?, cur.read_u16()?);
    let wp = (cur.read_u16()?, cur.read_u16()?);
    let max_luminance = cur.read_u32()?;
    let min_luminance = cur.read_u32()?;
    Some(MasteringDisplay {
        primaries_xy: [p0, p1, p2],
        white_point_xy: wp,
        max_luminance,
        min_luminance,
    })
}

/// Parses `clli` (Apple HDR Metadata for Apple Devices: Content Light Level Information).
pub fn parse_clli(payload: &[u8]) -> Option<ContentLightLevel> {
    let mut cur = Cursor::new(payload);
    let max_cll = cur.read_u16()?;
    let max_fall = cur.read_u16()?;
    Some(ContentLightLevel { max_cll, max_fall })
}

fn parse_mvex(payload: &[u8], out: &mut Vec<Trex>) {
    let mut cur = Cursor::new(payload);
    while let Some((bt, bd)) = cur.next_box() {
        if &bt == b"trex"
            && let Some(trex) = parse_trex(bd)
        {
            out.push(trex);
        }
    }
}

/// Parses `trex` (Track Extends Box).
pub fn parse_trex(payload: &[u8]) -> Option<Trex> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header()?;
    Some(Trex {
        track_id: cur.read_u32()?,
        default_sample_description_index: cur.read_u32()?,
        default_sample_duration: cur.read_u32()?,
        default_sample_size: cur.read_u32()?,
        default_sample_flags: cur.read_u32()?,
    })
}

/// Parses a `moof` box payload.
pub fn parse_moof(payload: &[u8], limits: &Limits) -> Result<MoofData, &'static str> {
    let mut cur = Cursor::new(payload);
    let mut sequence_number: Option<u32> = None;
    let mut trafs = Vec::new();
    let mut total_samples: usize = 0;

    while let Some((bt, bd)) = cur.next_box() {
        match &bt {
            b"mfhd" => {
                sequence_number = parse_mfhd(bd);
            }
            b"traf" => {
                let traf = parse_traf(bd, limits, &mut total_samples)?;
                trafs.push(traf);
            }
            _ => {}
        }
    }

    let sequence_number = sequence_number.ok_or("moof missing mfhd")?;
    Ok(MoofData {
        sequence_number,
        trafs,
    })
}

/// Parses `mfhd` (Movie Fragment Header Box).
pub fn parse_mfhd(payload: &[u8]) -> Option<u32> {
    let mut cur = Cursor::new(payload);
    let (_version, _flags) = cur.read_full_box_header()?;
    cur.read_u32()
}

fn parse_traf(
    payload: &[u8],
    limits: &Limits,
    total_samples: &mut usize,
) -> Result<TrafData, &'static str> {
    let mut cur = Cursor::new(payload);
    let mut tfhd: Option<Tfhd> = None;
    let mut base_media_decode_time: Option<u64> = None;
    let mut truns = Vec::new();

    while let Some((bt, bd)) = cur.next_box() {
        match &bt {
            b"tfhd" => {
                tfhd = Some(parse_tfhd(bd).ok_or("invalid tfhd")?);
            }
            b"tfdt" => {
                base_media_decode_time = Some(parse_tfdt(bd).ok_or("invalid tfdt")?);
            }
            b"trun" => {
                let trun = parse_trun(bd, limits, total_samples)?;
                truns.push(trun);
            }
            _ => {}
        }
    }

    let tfhd = tfhd.ok_or("traf missing tfhd")?;
    Ok(TrafData {
        tfhd,
        base_media_decode_time,
        truns,
    })
}

/// Parses `tfhd` (Track Fragment Header Box).
pub fn parse_tfhd(payload: &[u8]) -> Option<Tfhd> {
    let mut cur = Cursor::new(payload);
    let (_version, flags) = cur.read_full_box_header()?;
    let track_id = cur.read_u32()?;
    let base_data_offset = if (flags & 0x000001) != 0 {
        Some(cur.read_u64()?)
    } else {
        None
    };
    let default_sample_description_index = if (flags & 0x000002) != 0 {
        Some(cur.read_u32()?)
    } else {
        None
    };
    let default_sample_duration = if (flags & 0x000008) != 0 {
        Some(cur.read_u32()?)
    } else {
        None
    };
    let default_sample_size = if (flags & 0x000010) != 0 {
        Some(cur.read_u32()?)
    } else {
        None
    };
    let default_sample_flags = if (flags & 0x000020) != 0 {
        Some(cur.read_u32()?)
    } else {
        None
    };
    let duration_is_empty = (flags & 0x010000) != 0;
    let default_base_is_moof = (flags & 0x020000) != 0;

    Some(Tfhd {
        track_id,
        base_data_offset,
        default_sample_description_index,
        default_sample_duration,
        default_sample_size,
        default_sample_flags,
        duration_is_empty,
        default_base_is_moof,
    })
}

/// Parses `tfdt` (Track Fragment Base Media Decode Time Box).
pub fn parse_tfdt(payload: &[u8]) -> Option<u64> {
    let mut cur = Cursor::new(payload);
    let (version, _flags) = cur.read_full_box_header()?;
    match version {
        0 => cur.read_u32().map(u64::from),
        1 => cur.read_u64(),
        _ => None,
    }
}

/// Parses `trun` (Track Run Box).
pub fn parse_trun(
    payload: &[u8],
    limits: &Limits,
    total_samples: &mut usize,
) -> Result<Trun, &'static str> {
    let mut cur = Cursor::new(payload);
    let (version, flags) = cur.read_full_box_header().ok_or("truncated trun header")?;
    let sample_count = cur.read_u32().ok_or("truncated trun sample_count")? as usize;

    let new_total = total_samples
        .checked_add(sample_count)
        .ok_or("trun sample_count overflow")?;
    if new_total > limits.max_samples_per_fragment {
        return Err("trun sample_count exceeds limit");
    }
    *total_samples = new_total;

    let data_offset = if (flags & 0x000001) != 0 {
        Some(cur.read_i32().ok_or("truncated trun data_offset")?)
    } else {
        None
    };
    let first_sample_flags = if (flags & 0x000004) != 0 {
        Some(cur.read_u32().ok_or("truncated trun first_sample_flags")?)
    } else {
        None
    };

    let has_dur = (flags & 0x000100) != 0;
    let has_size = (flags & 0x000200) != 0;
    let has_flags = (flags & 0x000400) != 0;
    let has_cto = (flags & 0x000800) != 0;

    let mut samples = Vec::new();
    samples
        .try_reserve_exact(sample_count)
        .map_err(|_| "out of memory allocating trun samples")?;

    for _ in 0..sample_count {
        let duration = if has_dur {
            Some(cur.read_u32().ok_or("truncated trun sample duration")?)
        } else {
            None
        };
        let size = if has_size {
            Some(cur.read_u32().ok_or("truncated trun sample size")?)
        } else {
            None
        };
        let sample_flags = if has_flags {
            Some(cur.read_u32().ok_or("truncated trun sample flags")?)
        } else {
            None
        };
        let composition_time_offset = if has_cto {
            if version == 0 {
                i64::from(cur.read_u32().ok_or("truncated trun cto v0")?)
            } else {
                i64::from(cur.read_i32().ok_or("truncated trun cto v1")?)
            }
        } else {
            0
        };
        samples.push(TrunSample {
            duration,
            size,
            flags: sample_flags,
            composition_time_offset,
        });
    }

    Ok(Trun {
        version,
        data_offset,
        first_sample_flags,
        samples,
    })
}

/// Single subsegment reference inside a `sidx` box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidxReference {
    /// `true` if this entry points to a sub-`sidx`, `false` if it points to a media fragment (`moof`).
    pub is_sidx: bool,
    pub referenced_size: u32,
    pub subsegment_duration: u32,
    pub starts_with_sap: bool,
    pub sap_type: u8,
    pub sap_delta_time: u32,
    /// Absolute file offset of the referenced box.
    pub offset: u64,
    /// Presentation start time of this reference in `sidx.timescale`.
    pub start_time: u64,
}

/// Parsed Segment Index (`sidx`) box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidxBox {
    pub reference_id: u32,
    pub timescale: u32,
    pub earliest_presentation_time: u64,
    pub first_offset: u64,
    pub references: Vec<SidxReference>,
}

/// Parses a `sidx` (Segment Index) box payload.
/// `sidx_box_end` is the file offset immediately after this `sidx` box.
pub fn parse_sidx(payload: &[u8], sidx_box_end: u64) -> Result<SidxBox, &'static str> {
    let mut cur = Cursor::new(payload);
    let (version, _flags) = cur.read_full_box_header().ok_or("truncated sidx header")?;
    let reference_id = cur.read_u32().ok_or("truncated sidx reference_id")?;
    let timescale = cur.read_u32().ok_or("truncated sidx timescale")?;
    let (earliest_presentation_time, first_offset) = match version {
        0 => (
            u64::from(cur.read_u32().ok_or("truncated sidx ept v0")?),
            u64::from(cur.read_u32().ok_or("truncated sidx first_offset v0")?),
        ),
        1 => (
            cur.read_u64().ok_or("truncated sidx ept v1")?,
            cur.read_u64().ok_or("truncated sidx first_offset v1")?,
        ),
        _ => return Err("unsupported sidx version"),
    };
    cur.skip(2).ok_or("truncated sidx reserved")?;
    let ref_count = usize::from(cur.read_u16().ok_or("truncated sidx reference_count")?);
    let count = ref_count.min(cur.remaining() / 12);
    let mut references = Vec::new();
    references
        .try_reserve_exact(count)
        .map_err(|_| "out of memory allocating sidx references")?;

    let mut offset = sidx_box_end.saturating_add(first_offset);
    let mut start_time = earliest_presentation_time;
    for _ in 0..count {
        let w0 = cur.read_u32().ok_or("truncated sidx ref word0")?;
        let subsegment_duration = cur.read_u32().ok_or("truncated sidx ref duration")?;
        let w2 = cur.read_u32().ok_or("truncated sidx ref word2")?;
        let is_sidx = (w0 >> 31) != 0;
        let referenced_size = w0 & 0x7FFF_FFFF;
        let starts_with_sap = (w2 >> 31) != 0;
        let sap_type = ((w2 >> 28) & 0x07) as u8;
        let sap_delta_time = w2 & 0x0FFF_FFFF;
        references.push(SidxReference {
            is_sidx,
            referenced_size,
            subsegment_duration,
            starts_with_sap,
            sap_type,
            sap_delta_time,
            offset,
            start_time,
        });
        offset = offset.saturating_add(u64::from(referenced_size));
        start_time = start_time.saturating_add(u64::from(subsegment_duration));
    }

    Ok(SidxBox {
        reference_id,
        timescale,
        earliest_presentation_time,
        first_offset,
        references,
    })
}

/// Single entry in a `tfra` (Track Fragment Random Access) box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TfraEntry {
    pub time: u64,
    pub moof_offset: u64,
}

/// Parsed `tfra` box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TfraBox {
    pub track_id: u32,
    pub entries: Vec<TfraEntry>,
}

/// Parses the last 16 bytes of a file as an `mfro` (Movie Fragment Random Access Offset) box.
/// Returns the declared `mfra` box size if valid.
pub fn parse_mfro_tail(tail16: &[u8; 16]) -> Option<u32> {
    let size = u32::from_be_bytes([tail16[0], tail16[1], tail16[2], tail16[3]]);
    if size != 16 || &tail16[4..8] != b"mfro" {
        return None;
    }
    let mfra_size = u32::from_be_bytes([tail16[12], tail16[13], tail16[14], tail16[15]]);
    if mfra_size < 16 {
        return None;
    }
    Some(mfra_size)
}

/// Parses an `mfra` (Movie Fragment Random Access) box payload, returning all `tfra` children.
pub fn parse_mfra(payload: &[u8]) -> Result<Vec<TfraBox>, &'static str> {
    let mut cur = Cursor::new(payload);
    let mut tfras = Vec::new();
    while let Some((bt, bd)) = cur.next_box() {
        if &bt == b"tfra"
            && let Ok(tfra) = parse_tfra(bd)
        {
            tfras.push(tfra);
        }
    }
    Ok(tfras)
}

fn read_uint_be(cur: &mut Cursor<'_>, len: usize) -> Option<u32> {
    let bytes = cur.read_bytes(len)?;
    let mut val = 0u32;
    for &b in bytes {
        val = (val << 8) | u32::from(b);
    }
    Some(val)
}

/// Parses a `tfra` (Track Fragment Random Access) box payload.
pub fn parse_tfra(payload: &[u8]) -> Result<TfraBox, &'static str> {
    let mut cur = Cursor::new(payload);
    let (version, _flags) = cur.read_full_box_header().ok_or("truncated tfra header")?;
    let track_id = cur.read_u32().ok_or("truncated tfra track_id")?;
    let length_fields = cur.read_u32().ok_or("truncated tfra length_fields")?;
    let len_traf = (((length_fields >> 4) & 3) + 1) as usize;
    let len_trun = (((length_fields >> 2) & 3) + 1) as usize;
    let len_sample = ((length_fields & 3) + 1) as usize;
    let num_entries = cur.read_u32().ok_or("truncated tfra number_of_entry")? as usize;

    let time_offset_bytes = match version {
        0 => 8,
        1 => 16,
        _ => return Err("unsupported tfra version"),
    };
    let entry_size = time_offset_bytes + len_traf + len_trun + len_sample;
    let count = num_entries.min(cur.remaining() / entry_size);
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(count)
        .map_err(|_| "out of memory allocating tfra entries")?;

    for _ in 0..count {
        let (time, moof_offset) = if version == 0 {
            (
                u64::from(cur.read_u32().ok_or("truncated tfra time v0")?),
                u64::from(cur.read_u32().ok_or("truncated tfra offset v0")?),
            )
        } else {
            (
                cur.read_u64().ok_or("truncated tfra time v1")?,
                cur.read_u64().ok_or("truncated tfra offset v1")?,
            )
        };
        let _traf_num = read_uint_be(&mut cur, len_traf).ok_or("truncated tfra traf_num")?;
        let _trun_num = read_uint_be(&mut cur, len_trun).ok_or("truncated tfra trun_num")?;
        let _sample_num = read_uint_be(&mut cur, len_sample).ok_or("truncated tfra sample_num")?;
        entries.push(TfraEntry { time, moof_offset });
    }

    Ok(TfraBox { track_id, entries })
}

#[cfg(test)]
#[test]
fn empty_edit_rounds_and_saturates() {
    let mut entry = ElstEntry {
        segment_duration: 1,
        media_time: -1,
        media_rate_integer: 1,
    };
    assert_eq!(compute_edit_offset(&[entry], 2, 3), 2);
    entry.segment_duration = u64::MAX;
    assert_eq!(compute_edit_offset(&[entry], 1, u32::MAX), i64::MAX);
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    #[kani::proof]
    #[kani::unwind(2)]
    fn kani_empty_edit_offset() {
        let duration: u64 = kani::any();
        let boundary = i64::MAX as u64 / 2;
        kani::assume((boundary - 8..=boundary + 8).contains(&duration));
        let entry = ElstEntry {
            segment_duration: duration,
            media_time: -1,
            media_rate_integer: 1,
        };
        let expected = i128::from(duration) * 2;
        assert_eq!(
            compute_edit_offset(&[entry], 1, 2),
            expected.clamp(i64::MIN.into(), i64::MAX.into()) as i64
        );
    }
}

#[test]
fn quicktime_fields() {
    use huitzil_core::FieldOrder::*;
    let parse = |fields: &[u8]| {
        let mut entry = vec![0; 78];
        entry.extend_from_slice(b"\0\0\0\x0afiel");
        entry.extend_from_slice(fields);
        parse_visual_sample_entry(CodecId::H264, *b"avc1", &entry)
            .unwrap()
            .video
            .unwrap()
            .field_order
    };
    for (v, order) in [
        (1, TopFirst),
        (9, BottomFirst),
        (6, BottomFirst),
        (14, TopFirst),
        (0, Interlaced),
    ] {
        assert_eq!(parse(&[2, v]), Some(order));
    }
    assert_eq!(parse(&[1, 0]), Some(Progressive));
    assert_eq!(parse(&[2]), None);
    assert_eq!(parse(&[3, 1]), None);
}

#[cfg(test)]
fn append_box(entry: &mut Vec<u8>, kind: FourCc, body: &[u8]) {
    entry.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    entry.extend_from_slice(&kind);
    entry.extend_from_slice(body);
}

#[test]
fn mp4a_object_types() {
    let parse = |esds: &[u8]| {
        let mut entry = vec![0; 28];
        append_box(&mut entry, *b"esds", esds);
        parse_sample_entry(0, *b"mp4a", &entry).unwrap()
    };
    let mut esds = vec![0, 0, 0, 0, 3, 22, 0, 1, 0, 4, 17, 0x40, 0x15];
    esds.resize(24, 0);
    esds.extend_from_slice(&[5, 2, 0x11, 0x90]);
    for end in 0..esds.len() {
        assert_eq!(parse(&esds[..end]).codec, CodecId::Aac);
    }
    for (oti, expected) in [
        (0x40, CodecId::Aac),
        (0x67, CodecId::Aac),
        (0xa9, CodecId::Dts),
        (0xac, CodecId::Dts),
        (0x6b, CodecId::Mp3),
        (0xa5, CodecId::Ac3),
        (0xa6, CodecId::Eac3),
        (0xff, CodecId::Unknown(*b"mp4a")),
    ] {
        esds[11] = oti;
        let cfg = parse(&esds);
        assert_eq!(cfg.codec, expected);
        assert_eq!(
            cfg.extradata,
            if expected == CodecId::Aac {
                vec![0x11, 0x90]
            } else {
                vec![]
            }
        );
    }
}

/// MP4-D57. MJPEG and PNG come in `mp4v` entries too.
#[test]
fn mp4v_object_types() {
    let parse = |boxes: &[u8]| {
        let mut entry = vec![0; 78];
        entry.extend(boxes);
        parse_sample_entry(0, *b"mp4v", &entry).unwrap()
    };
    let unknown = CodecId::Unknown(*b"mp4v");
    assert_eq!(parse(&[]).codec, CodecId::Mpeg4Visual);
    for (oti, expected) in [
        (0x20, CodecId::Mpeg4Visual),
        (0x21, unknown),
        (0x60, CodecId::Mpeg2Video),
        (0x61, CodecId::Mpeg2Video),
        (0x65, CodecId::Mpeg2Video),
        (0x6a, CodecId::Mpeg1Video),
        (0x6c, unknown),
        (0x6d, unknown),
        (0xa3, CodecId::Vc1),
        (0xff, unknown),
    ] {
        let mut esds = vec![0, 0, 0, 0, 3, 22, 0, 1, 0, 4, 17, oti, 0x11];
        esds.resize(24, 0);
        esds.extend([5, 2, 1, 2]);
        let mut boxes = Vec::new();
        append_box(&mut boxes, *b"esds", &esds);
        let cfg = parse(&boxes);
        assert_eq!(cfg.codec, expected, "{oti:#x}");
        let known = expected != unknown;
        assert_eq!(cfg.video.is_some(), known);
        assert_eq!(cfg.extradata.is_empty(), !known);
    }
}

#[test]
fn mlpa_sample_rate() {
    let parse = |kind, raw: u32| {
        let mut entry = [0; 28];
        entry[24..28].copy_from_slice(&raw.to_be_bytes());
        parse_sample_entry(0, kind, &entry)
            .unwrap()
            .audio
            .unwrap()
            .sample_rate
    };
    for rate in [48_000, 96_000, 192_000, 44_100, 0] {
        assert_eq!(parse(*b"mlpa", rate), rate);
    }
    for rate in [48_000, 44_100] {
        assert_eq!(parse(*b"mlpa", rate << 16), rate);
        assert_eq!(parse(*b"ac-3", rate << 16), rate);
    }
    assert_eq!(parse(*b"ac-3", 48_000), 0);
}

#[test]
fn dedicated_audio_entries() {
    for (kind, config, expected) in [
        (b"dtsc", b"ddts", CodecId::Dts),
        (b"dtsh", b"ddts", CodecId::Dts),
        (b"dtsl", b"ddts", CodecId::Dts),
        (b"dtse", b"ddts", CodecId::Dts),
        (b"dtsx", b"udts", CodecId::Dts),
        (b"mlpa", b"dmlp", CodecId::TrueHd),
    ] {
        let mut entry = vec![0; 28];
        entry[17] = 6;
        entry[24..26].copy_from_slice(&48000u16.to_be_bytes());
        append_box(&mut entry, *config, &[1, 2]);
        let cfg = parse_sample_entry(0, *kind, &entry).unwrap();
        assert_eq!(cfg.codec, expected);
        assert_eq!(cfg.extradata, [1, 2]);
        let audio = cfg.audio.unwrap();
        assert_eq!((audio.sample_rate, audio.channels), (48000, 6));
    }
}

#[test]
fn dolby_vision_entries() {
    for (kind, codec, config, len, nal) in [
        (
            b"dvh1",
            CodecId::Hevc,
            b"hvcC",
            22,
            Some(NalFormat::LengthPrefixed(2)),
        ),
        (
            b"dvhe",
            CodecId::Hevc,
            b"hvcC",
            22,
            Some(NalFormat::LengthPrefixed(2)),
        ),
        (
            b"dva1",
            CodecId::H264,
            b"avcC",
            5,
            Some(NalFormat::LengthPrefixed(2)),
        ),
        (
            b"dvav",
            CodecId::H264,
            b"avcC",
            5,
            Some(NalFormat::LengthPrefixed(2)),
        ),
        (b"dav1", CodecId::Av1, b"av1C", 4, None),
    ] {
        let mut entry = vec![0; 78];
        entry[24..28].copy_from_slice(&[7, 128, 4, 56]);
        let mut extra = vec![0; len];
        extra[len - 1] = 1;
        append_box(&mut entry, *config, &extra);
        append_box(
            &mut entry,
            if kind == b"dav1" { *b"dvvC" } else { *b"dvcC" },
            &[1, 0, 10, 0],
        );
        append_box(&mut entry, *b"pasp", &[0, 0, 0, 8, 0, 0, 0, 6]);
        append_box(&mut entry, *b"fiel", &[1, 0]);
        let cfg = parse_sample_entry(0, *kind, &entry).unwrap();
        assert_eq!(cfg.codec, codec);
        assert_eq!(cfg.extradata, extra);
        assert_eq!(cfg.nal_format, nal);
        let video = cfg.video.unwrap();
        assert_eq!((video.width, video.height), (1920, 1080));
        assert_eq!(
            video.field_order,
            Some(huitzil_core::FieldOrder::Progressive)
        );
        assert_eq!(
            video.sample_aspect_ratio,
            Some(huitzil_core::Rational::new(4, 3))
        );
        assert_eq!(video.dolby_vision_config, Some(vec![1, 0, 10, 0]));
    }
}

#[test]
fn dts_stream_construction() {
    use huitzil_core::AudioProfile::*;
    for (kind, construction, expected) in [
        (b"dtsc", 0, Some(DtsCore)),
        (b"dtsh", 0, None),
        (b"dtsh", 3, Some(DtsEs)),
        (b"dtsc", 4, Some(Dts9624)),
        (b"dtsh", 6, Some(DtsHdHra)),
        (b"dtsh", 14, Some(DtsHdMa)),
        (b"dtsl", 0, Some(DtsHdMa)),
        (b"dtse", 0, Some(DtsExpress)),
        (b"dtsx", 0, Some(DtsUhd)),
    ] {
        let mut entry = vec![0; 28];
        let mut ddts = [0; 20];
        ddts[13] = construction << 1;
        append_box(&mut entry, *b"ddts", &ddts);
        assert_eq!(
            parse_sample_entry(0, *kind, &entry)
                .unwrap()
                .audio
                .unwrap()
                .profile,
            expected
        );
    }
}
