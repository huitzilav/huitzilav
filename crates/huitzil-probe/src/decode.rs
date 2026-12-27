// SPDX-License-Identifier: MPL-2.0
use super::{Demux, Failure, Options, Result, micros};
use huitzil_audio::{AudioDecoder, AudioFormat, Error};
use huitzil_core::TrackKind;
use std::{
    fs::File,
    io::{BufWriter, Seek, Write},
};

const WRITE: Failure = (3, "cannot write WAV");
const FORMAT: Failure = (3, "invalid WAV format");
const LARGE: Failure = (3, "WAV exceeds the RIFF size limit");
const HEADER: u32 = 80;

fn header(f: AudioFormat, size: u32) -> Result<Vec<u8>> {
    let stride = f
        .channels
        .checked_mul(4)
        .filter(|&n| n != 0)
        .ok_or(FORMAT)?;
    let rate = f
        .sample_rate
        .checked_mul(stride.into())
        .filter(|&n| n != 0)
        .ok_or(FORMAT)?;
    let mut h = b"RIFF".to_vec();
    h.extend(size.checked_add(HEADER - 8).ok_or(LARGE)?.to_le_bytes());
    h.extend(b"WAVEfmt ");
    h.extend(40u32.to_le_bytes());
    h.extend(0xfffeu16.to_le_bytes());
    h.extend(f.channels.to_le_bytes());
    h.extend(f.sample_rate.to_le_bytes());
    h.extend(rate.to_le_bytes());
    h.extend(stride.to_le_bytes());
    h.extend([32, 0, 22, 0, 32, 0]);
    h.extend(f.layout.to_le_bytes());
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    h.extend([3, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    h.extend(b"fact");
    h.extend(4u32.to_le_bytes());
    h.extend((size / u32::from(stride)).to_le_bytes());
    h.extend(b"data");
    h.extend(size.to_le_bytes());
    Ok(h)
}
fn frames(us: i64, rate: u32) -> u64 {
    ((us.max(0) as u128 * rate as u128 + 500000) / 1000000).min(u64::MAX as u128) as u64
}
pub fn write(d: &mut dyn Demux, o: &Options, path: &str) -> Result<()> {
    let t = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Audio && o.track.is_none_or(|id| id == t.id))
        .ok_or((2, "audio track not found"))?;
    let (id, tb) = (t.id, t.time_base);
    let mut decoder = AudioDecoder::new(t).map_err(|_| (2, "unsupported audio track"))?;
    let mut file = BufWriter::new(
        File::create_new(path).map_err(|_| (3, "cannot create WAV, use a new file name"))?,
    );
    file.write_all(&[0; HEADER as usize]).map_err(|_| WRITE)?;
    let mut out = Vec::new();
    let mut damaged = 0u64;
    let mut written = 0u64;
    let mut format = None;
    let result = (|| {
        while o.duration != Some(0) {
            let Some(p) = d.packet()? else { break };
            drop(d.diagnostics());
            if p.track_id != id {
                continue;
            }
            let decoded = decoder.decode(&p, &mut out);
            let f = decoder.format();
            if *format.get_or_insert(f) != f {
                return Err((3, "audio format changed during WAV export"));
            }
            let (count, cut) = match decoded {
                Ok(v) => (v.frames as u64, v.cut_start as u64),
                Err(Error::Damaged) => {
                    damaged += 1;
                    let ticks = p.duration.max(0) as u128 * tb.num as u128 * f.sample_rate as u128;
                    let lost = (ticks + u128::from(tb.den / 2))
                        .checked_div(tb.den.into())
                        .ok_or(FORMAT)?;
                    (u64::try_from(lost).map_err(|_| LARGE)?, 0)
                }
                Err(_) => return Err((3, "audio decoder failed")),
            };
            let skip =
                if let (Some(target), Some(pts)) = (o.seek, p.pts.and_then(|v| micros(v, tb))) {
                    frames(target.saturating_sub(pts), f.sample_rate)
                        .saturating_sub(cut)
                        .min(count)
                } else {
                    0
                };
            let limit = o.duration.map_or(u64::MAX, |us| frames(us, f.sample_rate));
            let take = (count - skip).min(limit.saturating_sub(written));
            write_samples(&mut file, &out, f, skip, take, written)?;
            written += take;
            if written >= limit {
                break;
            }
        }
        Ok(())
    })();
    let f = format.unwrap_or(decoder.format());
    let h = header(f, (written * u64::from(f.channels) * 4) as u32)?;
    file.rewind()
        .and_then(|_| file.write_all(&h))
        .and_then(|_| file.flush())
        .map_err(|_| WRITE)?;
    eprintln!("huitzil-probe: {damaged} damaged audio packets replaced by silence");
    result
}

fn write_samples(
    file: &mut impl Write,
    out: &[f32],
    f: AudioFormat,
    skip: u64,
    take: u64,
    written: u64,
) -> Result<()> {
    let channels = u64::from(f.channels);
    if channels == 0 || f.sample_rate == 0 {
        return Err(FORMAT);
    }
    if take > (u64::from(u32::MAX - HEADER + 8) / (4 * channels)).saturating_sub(written) {
        return Err(LARGE);
    }
    if out.is_empty() {
        let mut bytes = take * channels * 4;
        while bytes > 0 {
            let n = bytes.min(8192);
            file.write_all(&[0; 8192][..n as usize])
                .map_err(|_| WRITE)?;
            bytes -= n;
        }
    } else {
        for sample in &out[(skip * channels) as usize..((skip + take) * channels) as usize] {
            file.write_all(&sample.to_le_bytes()).map_err(|_| WRITE)?;
        }
    }
    Ok(())
}

#[test]
fn wav_limits() {
    assert_eq!(header(AudioFormat::new(48000, 2), u32::MAX), Err(LARGE));
    assert_eq!(header(AudioFormat::new(u32::MAX, 2), 0), Err(FORMAT));
}
