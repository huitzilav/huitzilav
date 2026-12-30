// SPDX-License-Identifier: MPL-2.0
//! Standalone VobSub (`.idx` + `.sub`) sidecar pair parser and loader.
use crate::{Error, Subtitles, captions::find::start_code, timeline::*};
use huitzil_core::{CodecConfig, CodecId, Rational, Track, TrackKind};

/// Maximum combined `.idx` + `.sub` size accepted by [`Subtitles::from_vobsub`] (128 MiB).
const MAX_VOBSUB_BYTES: usize = 128 << 20;
/// Maximum size of a single `.idx` index file (16 MiB).
const MAX_IDX_BYTES: usize = 16 << 20;
/// Maximum number of tracks parsed from one `.idx` file.
const MAX_TRACKS: usize = 64;
/// Maximum number of cues per track.
const MAX_CUES: usize = MAX_WAITING_PACKETS;
/// DVD-D10. How far a cue is looked for: 32 streams side by side, each with the 33 packs of the longest packet.
const MAX_CUE_SPAN: usize = 32 * 33 * 2048;

/// Metadata for one subtitle language track listed in a VobSub `.idx` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VobSubTrackInfo {
    /// Track index from `id: <lang>, index: <index>`.
    pub index: u32,
    /// Two-letter language code from `id: <lang>` (e.g. `"en"`, `"ja"`, or `"--"`).
    pub language: String,
    /// Number of timestamp cues listed for this track.
    pub cue_count: usize,
}

#[derive(Debug, Clone)]
struct CueEntry {
    time_us: i64,
    filepos: usize,
}

#[derive(Debug, Clone)]
struct ParsedTrack {
    index: u32,
    language: String,
    cues: Vec<CueEntry>,
}

struct ParsedIdx {
    header: Vec<u8>,
    langidx: Option<u32>,
    tracks: Vec<ParsedTrack>,
}

/// Parses a VobSub timestamp (`[+-]HH:MM:SS:mmm` or `[+-]HH:MM:SS.mmm`) into microseconds.
fn parse_timestamp_us(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let mut parts = rest.split([':', '.']);
    let h: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let sec: i64 = parts.next()?.trim().parse().ok()?;
    let ms: i64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some()
        || h < 0
        || !(0..60).contains(&m)
        || !(0..60).contains(&sec)
        || !(0..1000).contains(&ms)
    {
        return None;
    }
    let total_ms = h
        .checked_mul(3_600_000)?
        .checked_add(m * 60_000)?
        .checked_add(sec * 1_000)?
        .checked_add(ms)?;
    let us = total_ms.checked_mul(1_000)?;
    Some(if neg { -us } else { us })
}

fn parse_idx(idx: &[u8]) -> Result<ParsedIdx, Error> {
    if idx.len() > MAX_IDX_BYTES {
        return Err(Error::Full);
    }
    let text = String::from_utf8_lossy(idx);
    let mut header = Vec::new();
    let mut langidx = None;
    let mut tracks: Vec<ParsedTrack> = Vec::new();
    let mut in_tracks = false;
    let mut current_delay_us: i64 = 0;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key_raw, val_raw)) = line.split_once(':') else {
            continue;
        };
        let key = key_raw.trim();
        let val = val_raw.trim();

        if key.eq_ignore_ascii_case("id") {
            in_tracks = true;
            current_delay_us = 0;
            // Format: `id: en, index: 0`
            let mut lang = String::new();
            let mut idx_num: Option<u32> = None;
            for part in val.split(',') {
                let p = part.trim();
                if let Some((k, v)) = p.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("index") {
                        idx_num = v.trim().parse().ok();
                    }
                } else if lang.is_empty() {
                    lang = p.to_owned();
                }
            }
            if let Some(index) = idx_num {
                if tracks.len() >= MAX_TRACKS {
                    return Err(Error::Full);
                }
                tracks.push(ParsedTrack {
                    index,
                    language: lang,
                    cues: Vec::new(),
                });
            }
            continue;
        }

        if !in_tracks {
            if key.eq_ignore_ascii_case("langidx") {
                langidx = val.parse().ok();
            }
            header.extend_from_slice(line.as_bytes());
            header.push(b'\n');
            continue;
        }

        if key.eq_ignore_ascii_case("delay") {
            if let Some(d) = parse_timestamp_us(val) {
                current_delay_us = current_delay_us.saturating_add(d);
            }
        } else if key.eq_ignore_ascii_case("timestamp") {
            let Some(track) = tracks.last_mut() else {
                continue;
            };
            // Format: `timestamp: 00:00:01:500, filepos: 000000000`
            let Some((ts_part, fp_part)) = val.split_once(',') else {
                continue;
            };
            let Some(ts_us) = parse_timestamp_us(ts_part) else {
                continue;
            };
            let Some((fp_key, fp_val)) = fp_part.split_once(':') else {
                continue;
            };
            if !fp_key.trim().eq_ignore_ascii_case("filepos") {
                continue;
            }
            let hex = fp_val
                .trim()
                .strip_prefix("0x")
                .or_else(|| fp_val.trim().strip_prefix("0X"))
                .unwrap_or(fp_val.trim());
            let Ok(filepos) = usize::from_str_radix(hex, 16) else {
                continue;
            };
            if track.cues.len() >= MAX_CUES {
                return Err(Error::Full);
            }
            track.cues.push(CueEntry {
                time_us: ts_us.saturating_add(current_delay_us).max(0),
                filepos,
            });
        }
    }

    Ok(ParsedIdx {
        header,
        langidx,
        tracks,
    })
}

struct PesPacket<'a> {
    next_pos: usize,
    substream: Option<(u8, &'a [u8])>,
}

/// Parses one MPEG-2/MPEG-1 PES packet starting at `data[pos..]` (where `data[pos..pos+3] == [0, 0, 1]`).
fn parse_pes(data: &[u8], pos: usize) -> Option<PesPacket<'_>> {
    let stream_id = *data.get(pos + 3)?;
    let pes_len = usize::from(u16::from_be_bytes([
        *data.get(pos + 4)?,
        *data.get(pos + 5)?,
    ]));
    let body_start = pos + 6;
    let body_end = body_start.saturating_add(pes_len).min(data.len());

    if stream_id != 0xBD {
        return Some(PesPacket {
            next_pos: body_end,
            substream: None,
        });
    }

    let body = data.get(body_start..body_end)?;
    if body.is_empty() {
        return Some(PesPacket {
            next_pos: body_end,
            substream: None,
        });
    }

    let payload_offset = if (body[0] & 0xC0) == 0x80 {
        // MPEG-2 PES optional header
        let hdr_len = usize::from(*body.get(2)?);
        3usize.checked_add(hdr_len)?
    } else {
        // MPEG-1 PES header
        let mut p = 0usize;
        while p < body.len() && body[p] == 0xFF {
            p += 1;
        }
        if p < body.len() && (body[p] & 0xC0) == 0x40 {
            p += 2; // STD buffer scale + size
        }
        if p < body.len() {
            match body[p] & 0xF0 {
                0x20 => p += 5,  // PTS
                0x30 => p += 10, // PTS + DTS
                _ => p += 1,     // 0x0F marker
            }
        }
        p
    };

    let payload = body.get(payload_offset..)?;
    let (&substream_id, spu_chunk) = payload.split_first()?;
    Some(PesPacket {
        next_pos: body_end,
        substream: Some((substream_id, spu_chunk)),
    })
}

/// Extracts one assembled DVD SPU packet from a `.sub` MPEG-PS slice starting at `start_pos`
/// and bounded by `end_pos`. Also says how many bytes were read for it.
fn extract_spu(
    sub: &[u8],
    start_pos: usize,
    end_pos: usize,
    preferred_substream: u8,
) -> (Option<Vec<u8>>, usize) {
    let end = end_pos
        .min(sub.len())
        .min(start_pos.saturating_add(MAX_CUE_SPAN));
    let mut pos = start_pos;
    let mut spu = Vec::new();
    let mut expected_size: Option<usize> = None;
    let mut active_substream: Option<u8> = None;

    loop {
        let Some(at) = sub.get(pos..end).and_then(start_code) else {
            pos = end;
            break;
        };
        pos += at;
        let Some(&code) = sub[..end].get(pos + 3) else {
            break;
        };
        match code {
            0xBA => {
                // Pack header
                if pos + 5 > end {
                    break;
                }
                if (sub[pos + 4] & 0xC0) == 0x40 {
                    // MPEG-2 pack header: 14 bytes + stuffing
                    if pos + 14 > end {
                        break;
                    }
                    let stuffing = usize::from(sub[pos + 13] & 0x07);
                    pos = pos.saturating_add(14 + stuffing);
                } else if (sub[pos + 4] & 0xF0) == 0x20 {
                    // MPEG-1 pack header: 12 bytes
                    pos = pos.saturating_add(12);
                } else {
                    pos += 4;
                }
            }
            0xB9 => break, // MPEG program end code
            0xBB..=0xFF => {
                let Some(PesPacket {
                    next_pos,
                    substream: priv1,
                }) = parse_pes(&sub[..end], pos)
                else {
                    pos = end;
                    break;
                };
                let at = std::mem::replace(&mut pos, next_pos);
                if let Some((substream_id, chunk)) = priv1
                    && (0x20..=0x3F).contains(&substream_id)
                {
                    let target = match active_substream {
                        Some(t) => t,
                        None if substream_id == preferred_substream
                            || at < start_pos.saturating_add(2048) =>
                        {
                            active_substream = Some(substream_id);
                            substream_id
                        }
                        None => continue,
                    };
                    if substream_id == target {
                        spu.extend_from_slice(chunk);
                        if expected_size.is_none() && spu.len() >= 2 {
                            let sz = usize::from(u16::from_be_bytes([spu[0], spu[1]]));
                            if sz >= 4 {
                                expected_size = Some(sz);
                                spu.reserve(sz.saturating_sub(spu.len()));
                            }
                        }
                        if let Some(sz) = expected_size
                            && spu.len() >= sz
                        {
                            break;
                        }
                    }
                }
            }
            _ => {
                pos += 3;
            }
        }
    }

    if let Some(sz) = expected_size
        && spu.len() >= sz
    {
        spu.truncate(sz);
    }
    let read = pos.min(end).saturating_sub(start_pos);
    ((spu.len() >= 4).then_some(spu), read)
}

/// Lists the subtitle language tracks declared in a VobSub `.idx` file.
pub fn vobsub_tracks(idx: &[u8]) -> Result<Vec<VobSubTrackInfo>, Error> {
    let parsed = parse_idx(idx)?;
    Ok(parsed
        .tracks
        .into_iter()
        .map(|t| VobSubTrackInfo {
            index: t.index,
            language: t.language,
            cue_count: t.cues.len(),
        })
        .collect())
}

/// Streaming iterator over a VobSub `.idx` + `.sub` track, yielding `(timestamp_us, spu_bytes)`
/// for each cue without loading all decoded packets into memory at once.
pub struct VobSubIter<'a> {
    sub: &'a [u8],
    header: Vec<u8>,
    preferred_substream: u8,
    cues: Vec<CueEntry>,
    all_positions: Vec<usize>,
    cursor: usize,
    /// How many bytes may still be read for all cues together (DVD-D10).
    budget: usize,
}

impl<'a> VobSubIter<'a> {
    /// Creates an iterator for one track of a VobSub `.idx` + `.sub` pair.
    /// When `track_index` is `None`, selects the `.idx` file's `langidx` (if valid) or the first
    /// track with cues.
    pub fn new(idx: &[u8], sub: &'a [u8], track_index: Option<u32>) -> Result<Self, Error> {
        let parsed = parse_idx(idx)?;
        let selected = if let Some(wanted) = track_index {
            parsed
                .tracks
                .iter()
                .find(|t| t.index == wanted)
                .ok_or(Error::Unsupported)?
        } else if let Some(def) = parsed.langidx
            && let Some(t) = parsed.tracks.iter().find(|t| t.index == def)
        {
            t
        } else {
            parsed
                .tracks
                .iter()
                .find(|t| !t.cues.is_empty())
                .or_else(|| parsed.tracks.first())
                .ok_or(Error::Unsupported)?
        };

        let mut all_positions: Vec<usize> = parsed
            .tracks
            .iter()
            .flat_map(|t| t.cues.iter().map(|c| c.filepos))
            .collect();
        all_positions.sort_unstable();
        all_positions.dedup();

        let preferred_substream = 0x20u8.saturating_add((selected.index & 0x1F) as u8);
        Ok(Self {
            sub,
            header: parsed.header,
            preferred_substream,
            cues: selected.cues.clone(),
            all_positions,
            cursor: 0,
            budget: sub.len().saturating_mul(4).saturating_add(64 << 10),
        })
    }

    /// Returns the `.idx` header bytes (`size:`, `palette:`, etc.) suitable as `CodecConfig.extradata`
    /// for a [`CodecId::DvdSubtitle`] track.
    #[must_use]
    pub fn extradata(&self) -> &[u8] {
        &self.header
    }
}

impl Iterator for VobSubIter<'_> {
    type Item = (i64, Vec<u8>);

    fn next(&mut self) -> Option<Self::Item> {
        while self.cursor < self.cues.len() && self.budget > 0 {
            let cue = &self.cues[self.cursor];
            self.cursor += 1;
            let start = cue.filepos;
            // Find the next filepos strictly greater than start across all tracks, or EOF.
            let next_pos = self
                .all_positions
                .partition_point(|&p| p <= start)
                .checked_sub(0)
                .and_then(|i| self.all_positions.get(i).copied())
                .unwrap_or(self.sub.len());
            // Allow reading past an interleaved track's pack if needed, bounded by the next cue
            // of the *same* track (or EOF).
            let same_track_next = self
                .cues
                .get(self.cursor)
                .map(|c| c.filepos)
                .filter(|&p| p > start)
                .unwrap_or(self.sub.len());
            let end = same_track_next.max(next_pos).min(self.sub.len());
            let (spu, read) = extract_spu(self.sub, start, end, self.preferred_substream);
            self.budget = self.budget.saturating_sub(read);
            if let Some(spu) = spu {
                return Some((cue.time_us, spu));
            }
        }
        None
    }
}

impl Subtitles {
    /// Loads a standalone VobSub (`.idx` + `.sub`) sidecar pair into a DVD [`Subtitles`] instance
    /// (up to 128 MiB combined). When `track_index` is `None`, uses the `.idx` file's `langidx`
    /// or the first available track. For streaming large `.sub` files, use [`VobSubIter`].
    pub fn from_vobsub(idx: &[u8], sub: &[u8], track_index: Option<u32>) -> Result<Self, Error> {
        if idx.len().saturating_add(sub.len()) > MAX_VOBSUB_BYTES {
            return Err(Error::Full);
        }
        let iter = VobSubIter::new(idx, sub, track_index)?;
        let track = Track {
            id: 0,
            kind: TrackKind::Subtitle,
            time_base: Rational::new(1, 1_000_000),
            codec: CodecConfig {
                codec: CodecId::DvdSubtitle,
                extradata: iter.extradata().to_vec(),
                video: None,
                audio: None,
                nal_format: None,
            },
            language: None,
            default: true,
            duration: None,
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
            block_addition_mappings: Vec::new(),
        };
        let mut subs = Self::new(&track)?;
        let mut cues = vec![];
        let mut bytes = 0;
        for (start, data) in iter {
            bytes += data.len();
            if bytes > MAX_VOBSUB_BYTES {
                return Err(Error::Full);
            }
            cues.push(Waiting::new(start, None, data));
        }
        subs.timeline = Timeline::own(cues);
        Ok(subs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Pixels;

    /// Wraps a raw SPU payload slice into a 2048-byte MPEG-2 PS pack for `substream_id`.
    fn mpeg2_ps_pack(substream_id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(2048);
        // MPEG-2 pack header (14 bytes, 0 stuffing)
        out.extend_from_slice(&[
            0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04, 0x00, 0x04, 0x01, 0x01, 0x89, 0xC3, 0xF8,
        ]);
        // PES header: Private Stream 1 (0xBD)
        let pes_len = (3 + 1 + payload.len()) as u16;
        out.extend_from_slice(&[0x00, 0x00, 0x01, 0xBD]);
        out.extend_from_slice(&pes_len.to_be_bytes());
        out.extend_from_slice(&[0x80, 0x00, 0x00]); // MPEG-2 PES flags, header_data_len = 0
        out.push(substream_id);
        out.extend_from_slice(payload);
        // Pad to 2048 bytes with a padding stream (0xBE) if room permits
        if out.len() + 6 <= 2048 {
            let pad_len = (2048 - out.len() - 6) as u16;
            out.extend_from_slice(&[0x00, 0x00, 0x01, 0xBE]);
            out.extend_from_slice(&pad_len.to_be_bytes());
            out.resize(2048, 0xFF);
        }
        out
    }

    /// Builds a minimal valid 2x2 DVD SPU packet with colour index 1 (opaque) shown at 0 and
    /// hidden after ~1s (delay = 90 -> 90*1024*100/9 = 1_024_000 us).
    fn minimal_spu(colour_idx: u8) -> Vec<u8> {
        // 2x2 image: top field (line 0) = 2 pixels of pixel index 1 (`p`), bottom field = same.
        // RLE 2 pixels of pixel 1: 4-bit nibble = (2 << 2) | 1, then 0x00 end-of-line.
        let rle_byte = ((2u8 << 2) | 1) << 4;
        let top_field = [rle_byte, 0x00];
        let bot_field = [rle_byte, 0x00];
        let top_off = 4u16;
        let bot_off = top_off + top_field.len() as u16;
        let ctrl_off = bot_off + bot_field.len() as u16;

        // First control sequence at ctrl_off (delay 0): show, colours, alphas, area (0..1, 0..1), fields
        let mut ctrl1 = Vec::new();
        ctrl1.extend_from_slice(&0u16.to_be_bytes()); // delay = 0
        let next_off_pos = ctrl1.len();
        ctrl1.extend_from_slice(&0u16.to_be_bytes()); // placeholder for next_ctrl
        ctrl1.push(0x01); // STA_DSP (show)
        // SET_COLOR: e2=0, e1=0, p=colour_idx, b=0 -> nibble mapping
        ctrl1.extend_from_slice(&[0x03, 0x00, (colour_idx & 0xF) << 4]);
        // SET_CONTR: p = 0xF (opaque), others 0
        ctrl1.extend_from_slice(&[0x04, 0x00, 0xF0]);
        // SET_DAREA: x1=10, x2=11, y1=20, y2=21
        let (x1, x2, y1, y2) = (10u16, 11u16, 20u16, 21u16);
        ctrl1.extend_from_slice(&[
            0x05,
            (x1 >> 4) as u8,
            (((x1 & 0xF) << 4) | (x2 >> 8)) as u8,
            (x2 & 0xFF) as u8,
            (y1 >> 4) as u8,
            (((y1 & 0xF) << 4) | (y2 >> 8)) as u8,
            (y2 & 0xFF) as u8,
        ]);
        // SET_DSPXA
        ctrl1.push(0x06);
        ctrl1.extend_from_slice(&top_off.to_be_bytes());
        ctrl1.extend_from_slice(&bot_off.to_be_bytes());
        ctrl1.push(0xFF); // END

        let ctrl2_off = ctrl_off + ctrl1.len() as u16;
        ctrl1[next_off_pos..next_off_pos + 2].copy_from_slice(&ctrl2_off.to_be_bytes());

        // Second control sequence (delay 90 -> ~1.024s): STP_DSP (hide)
        let mut ctrl2 = Vec::new();
        ctrl2.extend_from_slice(&90u16.to_be_bytes());
        ctrl2.extend_from_slice(&ctrl2_off.to_be_bytes()); // self-loop terminates
        ctrl2.push(0x02); // STP_DSP
        ctrl2.push(0xFF); // END

        let total_size = ctrl2_off + ctrl2.len() as u16;
        let mut spu = Vec::with_capacity(usize::from(total_size));
        spu.extend_from_slice(&total_size.to_be_bytes());
        spu.extend_from_slice(&ctrl_off.to_be_bytes());
        spu.extend_from_slice(&top_field);
        spu.extend_from_slice(&bot_field);
        spu.extend_from_slice(&ctrl1);
        spu.extend_from_slice(&ctrl2);
        spu
    }

    #[test]
    fn parses_idx_tracks_and_renders_vobsub_pair() {
        let spu_en = minimal_spu(1);
        let spu_fr = minimal_spu(2);

        let mut sub = mpeg2_ps_pack(0x20, &spu_en);
        let fr_pos = sub.len();
        sub.extend_from_slice(&mpeg2_ps_pack(0x21, &spu_fr));

        let idx = format!(
            "# VobSub index file, v7\n\
             size: 720x480\n\
             palette: 000000, ff0000, 00ff00, 0000ff, 111111, 222222, 333333, 444444, \
                      555555, 666666, 777777, 888888, 999999, aaaaaa, bbbbbb, ffffff\n\
             langidx: 1\n\
             \n\
             id: en, index: 0\n\
             delay: 00:00:00:500\n\
             timestamp: 00:00:01:000, filepos: 000000000\n\
             \n\
             id: fr, index: 1\n\
             timestamp: 00:00:02:000, filepos: {fr_pos:09x}\n"
        );

        let tracks = vobsub_tracks(idx.as_bytes()).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(
            tracks[0],
            VobSubTrackInfo {
                index: 0,
                language: "en".into(),
                cue_count: 1,
            }
        );
        assert_eq!(
            tracks[1],
            VobSubTrackInfo {
                index: 1,
                language: "fr".into(),
                cue_count: 1,
            }
        );

        // Track 0 ("en"): delay 500ms + timestamp 1000ms = 1.5s, colour 1 = red (ff0000)
        let mut subs_en = Subtitles::from_vobsub(idx.as_bytes(), &sub, Some(0)).unwrap();
        assert!(
            subs_en
                .draw(1_400_000, (720, 480))
                .unwrap()
                .images
                .is_empty()
        );
        let pic = subs_en.draw(1_600_000, (720, 480)).unwrap();
        assert_eq!(pic.canvas, (720, 480));
        assert_eq!(pic.images.len(), 1);
        assert_eq!(
            (
                pic.images[0].x,
                pic.images[0].y,
                pic.images[0].width,
                pic.images[0].height
            ),
            (10, 20, 2, 2)
        );
        let Pixels::Rgba(ref rgba) = pic.images[0].pixels else {
            panic!("expected RGBA");
        };
        assert_eq!(&rgba[..4], &[255, 0, 0, 255]);
        // Hidden after ~1.024s
        assert!(
            subs_en
                .draw(3_000_000, (720, 480))
                .unwrap()
                .images
                .is_empty()
        );

        // Default track (None) picks langidx: 1 ("fr") at 2.0s, colour 2 = green (00ff00)
        let mut subs_default = Subtitles::from_vobsub(idx.as_bytes(), &sub, None).unwrap();
        let pic_fr = subs_default.draw(2_100_000, (720, 480)).unwrap();
        assert_eq!(pic_fr.images.len(), 1);
        let Pixels::Rgba(ref rgba_fr) = pic_fr.images[0].pixels else {
            panic!("expected RGBA");
        };
        assert_eq!(&rgba_fr[..4], &[0, 255, 0, 255]);

        // Non-existent track index returns Unsupported
        assert_eq!(
            Subtitles::from_vobsub(idx.as_bytes(), &sub, Some(9)).err(),
            Some(Error::Unsupported)
        );
    }

    #[test]
    fn reassembles_multipack_spu_across_interleaved_substreams() {
        let spu = minimal_spu(1);
        let split = spu.len() / 2;
        let mut sub = mpeg2_ps_pack(0x20, &spu[..split]);
        // Interleave a pack from another substream (0x21) in the middle.
        sub.extend_from_slice(&mpeg2_ps_pack(0x21, &[0xDE, 0xAD, 0xBE, 0xEF]));
        sub.extend_from_slice(&mpeg2_ps_pack(0x20, &spu[split..]));

        let idx = b"size: 720x480\n\
            palette: 000000, 123456, 000000, 000000, 000000, 000000, 000000, 000000, \
                     000000, 000000, 000000, 000000, 000000, 000000, 000000, 000000\n\
            id: en, index: 0\n\
            timestamp: 00:00:00:500, filepos: 0\n";

        let mut subs = Subtitles::from_vobsub(idx, &sub, Some(0)).unwrap();
        let pic = subs.draw(600_000, (720, 480)).unwrap();
        assert_eq!(pic.images.len(), 1);
        let Pixels::Rgba(ref rgba) = pic.images[0].pixels else {
            panic!("expected RGBA");
        };
        assert_eq!(&rgba[..4], &[0x12, 0x34, 0x56, 0xFF]);
    }

    /// DVD-D10. Cues that all point to the same place without any packet.
    #[test]
    fn work_is_limited() {
        let sub = vec![0xff; 16 << 20];
        let mut idx = String::from("id: en, index: 0\n");
        for i in 0..60_000 {
            idx += &format!(
                "timestamp: 00:00:{:02}:{:03}, filepos: 0\n",
                i / 1000,
                i % 1000
            );
        }
        let mut s = Subtitles::from_vobsub(idx.as_bytes(), &sub, None).unwrap();
        assert!(s.draw(1_000_000, (9, 9)).unwrap().images.is_empty());
        // The same with something to find: a packet header in front of each wrong place.
        let sub = [0, 0, 1, 0xbd, 0, 0].repeat(1 << 17);
        assert!(Subtitles::from_vobsub(idx.as_bytes(), &sub, None).is_ok());
    }
}
