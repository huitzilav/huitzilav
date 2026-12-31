// SPDX-License-Identifier: MPL-2.0
//! PKS-D14. Only the caller of wait_open, read or seek locks playback, and the thread that looks
//! up a landing after wait_open (PKS-D22).
use crate::{
    api::{Backend, Source},
    file_tracks,
    memory::{self, Aligned},
    tracks::Media,
    types::*,
};
use huitzil_container::{
    RepairStats, SeekOutcome,
    any::{AnyDemuxer, Error, OpenOptions},
};
use huitzil_core::{ByteSource, IoError, Limits, Packet as Sample, SideDataKind, TrackKind};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, Weak},
    thread,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    Mkv,
    Mp4,
    Ts,
    Avi,
}
#[derive(Clone, Copy)]
pub struct FileConfig {
    pub format: FileFormat,
    /// Microseconds from the film's zero.
    pub start_us: i64,
    /// Zero-based track index in the file.
    pub subtitle_track: Option<u32>,
}

/// Return one reference for use with [crate::api], without reading.
/// The callback must return immediately on every thread. True interrupts pending
/// and future source reads with IoError::Interrupted until false rearms them.
pub fn file_source<S: ByteSource + Send + 'static>(
    source: S,
    interrupt: impl Fn(bool) + Send + Sync + 'static,
    config: FileConfig,
) -> Result<Ptr, i32> {
    if config.start_us < 0 {
        return Err(ARG);
    }
    let file = Arc::new_cyclic(|me| File {
        me: me.clone(),
        config,
        interrupt: Box::new(interrupt),
        control: Mutex::default(),
        opened: OnceLock::new(),
        input: Mutex::new(Some(source)),
        play: Mutex::new(None),
        tracks: OnceLock::new(),
    });
    Ok(Arc::into_raw(Arc::new(Source(file))).cast_mut().cast())
}

struct File<S> {
    me: Weak<Self>,
    config: FileConfig,
    interrupt: Box<dyn Fn(bool) + Send + Sync>,
    control: Mutex<Control>,
    opened: OnceLock<Result<Info, i32>>,
    input: Mutex<Option<S>>,
    play: Mutex<Option<Playback<S>>>,
    tracks: OnceLock<Vec<Media>>,
}
#[derive(Default)]
struct Control {
    status: i32,
    interrupted: bool,
    active: bool,
    signalled: bool,
    packets_sanitized: u64,
    pts_repaired: u64,
}
struct Playback<S> {
    demux: AnyDemuxer<S, Aligned>,
    prefix: VecDeque<Sample>,
    side: Vec<u8>,
    /// Where to begin, until the index has told the landing.
    start: Option<i64>,
    /// About how much of the film plays in a second.
    second: u64,
    floor: Option<i64>,
    delivered: bool,
    damage: u8,
    failed: Option<i32>,
}
pub(crate) fn error(e: Error) -> i32 {
    match e {
        Error::Io(IoError::Interrupted) => INTERRUPTED,
        Error::Io(IoError::Aborted) => CANCELLED,
        Error::Io(IoError::UnexpectedEof) => DATA,
        Error::Io(_) => NETWORK,
        Error::Alloc(_) => NOMEM,
        Error::Limit(_) | Error::Unsupported(_) => UNSUPPORTED,
        _ => DATA,
    }
}

impl<S: ByteSource + Send + 'static> Backend for File<S> {
    fn cancel(&self) {
        let mut c = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if c.status != CANCELLED {
            c.status = CANCELLED;
            (self.interrupt)(true);
        }
    }
    fn interrupt_read(&self, on: bool) {
        let mut c = self.control.lock().unwrap();
        c.interrupted = on;
        // Defer a racing clear until the blocked call has seen the interrupt.
        if c.status != CANCELLED && c.active && on && !c.signalled {
            c.signalled = true;
            (self.interrupt)(true);
        }
    }
    fn state(&self) -> State {
        let c = self.control.lock().unwrap();
        let status = c.status;
        State {
            status,
            phase: if status == OK { WORKING } else { FINISHED },
            packets_sanitized: c.packets_sanitized,
            pts_repaired: c.pts_repaired,
            ..State::new()
        }
    }
    fn wait_open(&self) -> Result<Info, i32> {
        self.live()?;
        let result = *self.opened.get_or_init(|| {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.open()))
                .unwrap_or(Err(INTERNAL));
            match r {
                Err(code) => self.status(code, None)?,
                Ok(info) if info.landed_us == i64::MIN => self.look_up_landing(),
                Ok(_) => {}
            }
            r
        });
        self.live()?;
        result
    }
    fn track(&self, i: u32) -> Result<Track, i32> {
        self.ready()?;
        Ok(self
            .tracks
            .get()
            .and_then(|t| t.get(i as usize))
            .ok_or(ARG)?
            .descriptor())
    }
    fn seek(&self, t: i64, _: u64) -> Result<i64, i32> {
        self.ready()?;
        let mut guard = self.play.lock().unwrap();
        let p = guard.as_mut().ok_or(ARG)?;
        p.start = None;
        let result = self.begin().and_then(|_| p.seek(t));
        p.failed = result.err();
        self.status(p.failed.unwrap_or(OK), None)?;
        result
    }
    fn read(&self) -> Result<Packet, i32> {
        let tracks = self.tracks_ready()?;
        let mut guard = self.play.lock().unwrap();
        let p = guard.as_mut().ok_or(ARG)?;
        if let Some(e) = p.failed {
            self.live()?;
            return Err(e);
        }
        self.begin()?;
        let result = p.begin().and_then(|_| p.next(tracks));
        let repairs = p.demux.repair_stats();
        match &result {
            Ok(_) => p.damage = 0,
            Err(INTERRUPTED) => {}
            Err(DATA) if p.damage < 99 => p.damage += 1,
            Err(e) => p.failed = Some(*e),
        }
        self.status(p.failed.unwrap_or(OK), Some(repairs))?;
        let (index, sample) = result?;
        p.deliver(index, sample)
    }
}

impl<S: ByteSource + Send + 'static> File<S> {
    /// PKS-D22. The index comes and the film behind it begins to load while the app sets up its
    /// decoder. If the app reads first, that does the same.
    fn look_up_landing(&self) {
        let Some(file) = self.me.upgrade() else {
            return;
        };
        let look = move || {
            let mut guard = file.play.lock().unwrap();
            let Some(p) = guard.as_mut().filter(|p| p.failed.is_none()) else {
                return;
            };
            if file.begin().is_err() {
                return;
            }
            // The next read tries again unless that is hopeless.
            let failed = p.begin().err();
            p.failed = failed.filter(|e| !matches!(*e, INTERRUPTED | DATA));
            let _ = file.status(p.failed.unwrap_or(OK), None);
        };
        // Without a thread the first read waits.
        let _ = thread::Builder::new()
            .name("huitzil-landing".into())
            .spawn(look);
    }
}
impl<S: ByteSource> File<S> {
    fn live(&self) -> Result<(), i32> {
        if self.control.lock().unwrap().status == CANCELLED {
            Err(CANCELLED)
        } else {
            Ok(())
        }
    }
    fn ready(&self) -> Result<(), i32> {
        self.live()?;
        self.opened
            .get()
            .filter(|r| r.is_ok())
            .map(|_| ())
            .ok_or(ARG)
    }
    fn tracks_ready(&self) -> Result<&[Media], i32> {
        if self.opened.get().is_none_or(Result::is_err) {
            self.live()?;
            return Err(ARG);
        }
        self.tracks.get().map(Vec::as_slice).ok_or(ARG)
    }
    fn begin(&self) -> Result<(), i32> {
        let mut c = self.control.lock().unwrap();
        if c.status == CANCELLED {
            return Err(CANCELLED);
        }
        if c.interrupted {
            return Err(INTERRUPTED);
        }
        c.active = true;
        Ok(())
    }
    fn status(&self, status: i32, repairs: Option<RepairStats>) -> Result<(), i32> {
        let mut c = self.control.lock().unwrap();
        if let Some(r) = repairs {
            (c.packets_sanitized, c.pts_repaired) = (r.packets_sanitized, r.pts_repaired);
        }
        if c.status == CANCELLED {
            return Err(CANCELLED);
        }
        c.active = false;
        if std::mem::take(&mut c.signalled) {
            (self.interrupt)(false);
        }
        c.status = status;
        Ok(())
    }
    fn open(&self) -> Result<Info, i32> {
        let cfg = self.config;
        let fmt_name = match cfg.format {
            FileFormat::Mkv => "mkv",
            FileFormat::Mp4 => "mp4",
            FileFormat::Ts => "ts",
            FileFormat::Avi => "avi",
        };
        let mut options = OpenOptions::default();
        options.start_time_us = Some(cfg.start_us);
        options.preserve_file_packets = true;
        options.late_index = true;
        // PKS-D34
        options.skip_attachments = true;
        let source = self.input.lock().unwrap().take().ok_or(INTERNAL)?;
        let seekable = source.seekable();
        // PKS-D32
        options.fold_clock_restarts = !seekable;
        let size = source.size().unwrap_or(0);
        let mut d = AnyDemuxer::open_with(fmt_name, source, Aligned, Limits::default(), &options)
            .map_err(error)?;
        self.live()?;
        // PKS-D23
        let subtitle = cfg.subtitle_track.and_then(|i| d.tracks().get(i as usize));
        d.deliver_earlier_subtitles(subtitle.map(|t| t.id).into_iter().collect());
        if d.take_diagnostics().iter().any(|x| {
            matches!(
                x.rule,
                "MKV-D10" | "MKV-D11" | "MKV-D14" | "MKV-D17" | "MKV-D37"
            )
        }) {
            return Err(UNSUPPORTED);
        }
        let times = d.first_times().map_err(error)?;
        let zero = times.zero_us.unwrap_or(0);
        let mut p = Playback {
            demux: d,
            prefix: VecDeque::new(),
            side: Vec::new(),
            start: None,
            second: 0,
            floor: None,
            delivered: false,
            damage: 0,
            failed: None,
        };
        let mut tracks = file_tracks::describe_all(
            p.demux.tracks(),
            &times.starts,
            cfg.subtitle_track,
            cfg.format,
        )?;
        if tracks.iter().filter(|m| m.fields.kind == 1).count() != 1 {
            return Err(UNSUPPORTED);
        }
        // Step 4 codecs (VP9, MPEG-2, VC-1, MPEG-4), AV1 without a sequence header in av1C,
        // and TS H.264/HEVC without probed extradata need the first video keyframe for setup.
        let needs_first_keyframe = tracks.iter().any(|m| {
            m.fields.kind == 1
                && match m.fields.codec {
                    1 | 2 => m.extra.is_empty(),
                    4..=7 => true,
                    3 => !file_tracks::av1c_has_sequence_header(&m.extra),
                    _ => false,
                }
        });
        let known = p.demux.picture_known() && !needs_first_keyframe;
        let start = zero.saturating_add(cfg.start_us);
        let landed = match cfg.start_us {
            0 => zero,
            _ if known && !p.demux.landing_ready(start) => {
                p.start = Some(start);
                i64::MIN
            }
            _ if known => p.land(|d| d.seek_by_index(start))?,
            _ => p.seek(start)?,
        };
        // Progressive (non-seekable) streams report unknown duration so hosts disable skips.
        let duration_us = if seekable {
            p.demux
                .tracks()
                .iter()
                .zip(&tracks)
                .filter_map(|(t, m)| t.duration.map(|d| m.us(d)))
                .max()
                .unwrap_or(i64::MIN)
        } else {
            i64::MIN
        };
        p.demux.ignore_payloads(
            p.demux
                .tracks()
                .iter()
                .zip(&tracks)
                .filter(|(_, m)| m.fields.flags != 0)
                .map(|(t, _)| t.id)
                .collect(),
        );
        p.second = first_second(size, duration_us);
        if !known {
            p.prime(&mut tracks, needs_first_keyframe)?;
            if needs_first_keyframe
                && tracks
                    .iter()
                    .any(|m| m.fields.kind == 1 && m.first_keyframe.is_empty())
            {
                return Err(UNSUPPORTED);
            }
        } else if p.start.is_none() {
            p.demux.announce_playback(p.second);
        }
        let info = Info {
            track_count: tracks.len() as _,
            container: match cfg.format {
                FileFormat::Mkv => 2,
                FileFormat::Mp4 => 3,
                FileFormat::Ts => 4,
                FileFormat::Avi => 5,
            },
            zero_us: zero,
            landed_us: landed,
            list_position_us: match landed {
                i64::MIN => i64::MIN,
                _ => landed.saturating_sub(zero),
            },
            duration_us,
            open_playlist_ms: u32::MAX,
            open_init_ms: u32::MAX,
            open_first_byte_ms: u32::MAX,
            open_first_packet_ms: u32::MAX,
            ..Info::new()
        };
        let _ = self.tracks.set(tracks);
        *self.play.lock().unwrap() = Some(p);
        Ok(info)
    }
}
/// About how much of a file plays in a second. A large first picture fits in as well.
fn first_second(size: u64, duration_us: i64) -> u64 {
    let seconds = duration_us.max(1) as f64 / 1e6;
    ((size as f64 / seconds) as u64).clamp(512 << 10, 8 << 20)
}
impl<S: ByteSource> Playback<S> {
    /// Goes to the start of the film if the opening left that for later.
    fn begin(&mut self) -> Result<(), i32> {
        if let Some(start) = self.start {
            self.land(|d| d.seek_by_index(start))?;
            self.demux.announce_playback(self.second);
            self.start = None;
        }
        Ok(())
    }
    fn seek(&mut self, t: i64) -> Result<i64, i32> {
        self.land(|d| d.seek(t))
    }
    fn land(
        &mut self,
        seek: impl FnOnce(&mut AnyDemuxer<S, Aligned>) -> Result<SeekOutcome, Error>,
    ) -> Result<i64, i32> {
        self.prefix.clear();
        self.side.clear();
        self.damage = 0;
        self.delivered = false;
        match seek(&mut self.demux).map_err(error)? {
            SeekOutcome::Done { landed_us } => {
                self.floor = Some(landed_us);
                Ok(landed_us)
            }
            _ => Err(UNSUPPORTED),
        }
    }
    fn index(&self, s: &Sample) -> Result<usize, i32> {
        self.demux
            .tracks()
            .iter()
            .position(|t| t.id == s.track_id)
            .ok_or(DATA)
    }
    fn prime(&mut self, tracks: &mut [Media], keep_keyframe: bool) -> Result<(), i32> {
        let mut bytes = 0;
        while bytes + 128 <= 32 << 20 {
            let Some(s) = self
                .demux
                .read_bounded((32 << 20) - bytes - 128)
                .map_err(error)?
            else {
                break;
            };
            let i = self.index(&s)?;
            if tracks[i].fields.flags != 0 {
                continue;
            }
            let key = s.keyframe && self.demux.tracks()[i].kind == TrackKind::Video;
            bytes += s.data.len() + 128;
            self.prefix.push_back(s);
            if key {
                if let Some(v) = &self.demux.tracks()[i].codec.video {
                    file_tracks::video(&mut tracks[i].fields, v);
                }
                if keep_keyframe && !self.prefix.back().unwrap().data.as_slice().is_empty() {
                    tracks[i].first_keyframe = self.prefix.back().unwrap().data.as_slice().to_vec();
                    tracks[i].fields.first_keyframe_size = tracks[i].first_keyframe.len() as _;
                    tracks[i].fields.valid |= 16384;
                }
                break;
            }
        }
        Ok(())
    }
    fn next(&mut self, tracks: &[Media]) -> Result<(usize, Sample), i32> {
        loop {
            let s = match self.prefix.pop_front() {
                Some(s) => s,
                None => self
                    .demux
                    .read_packet()
                    .map_err(error)?
                    .ok_or(if self.delivered { END } else { EMPTY })?,
            };
            let i = self.index(&s)?;
            let m = &tracks[i];
            if m.fields.flags != 0 {
                continue;
            }
            if m.fields.kind == 1
                && s.keyframe
                && let (Some(floor), Some(time)) = (&mut self.floor, s.pts.or(s.dts))
            {
                // A wrong index promised a later one.
                *floor = m.us(time).min(*floor);
            }
            if m.fields.kind == 2
                && let (Some(floor), Some(pts)) = (self.floor, s.pts)
                && s.duration > 0
                && m.us(pts.saturating_add(s.duration)) <= floor
            {
                continue;
            }
            return Ok((i, s));
        }
    }
    fn deliver(&mut self, i: usize, s: Sample) -> Result<Packet, i32> {
        self.side = s
            .side_data
            .into_iter()
            .find(|d| d.kind == SideDataKind::NewExtradata)
            .map(|d| d.data)
            .unwrap_or_default();
        self.delivered = true;
        Ok(Packet {
            track: i as _,
            flags: s.keyframe.into(),
            pts: s.pts.unwrap_or(i64::MIN),
            dts: s.dts.unwrap_or(i64::MIN),
            duration: s.duration,
            trim_start: s.trim_start_samples,
            trim_end: s.trim_end_samples,
            new_extradata: if self.side.is_empty() {
                std::ptr::null()
            } else {
                self.side.as_ptr()
            },
            new_extradata_size: self.side.len() as _,
            ..memory::transfer(s.data)?
        })
    }
}
