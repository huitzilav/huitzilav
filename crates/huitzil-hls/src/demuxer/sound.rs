// SPDX-License-Identifier: MPL-2.0
//! HLS-D42. Each list keeps its original track layout and packet reader.
use super::*;
use crate::{MediaRendition, SoundPlaylist};

pub(super) struct Sound<F: SegmentFetcher, A: Allocator> {
    pub(super) reader: HlsDemuxer<F, A>,
    pub(super) tracks: Vec<Track>,
    ids: Vec<(u32, u32)>,
    picture: Head,
    audio: Head,
    floor: Option<i64>,
    pending: Option<i64>,
}

#[derive(Default)]
struct Head {
    packet: Option<Packet>,
    time: Option<i64>,
    done: bool,
}

impl Head {
    fn hold<F: SegmentFetcher, A: Allocator>(&mut self, d: &HlsDemuxer<F, A>, packet: Packet) {
        self.time = packet
            .dts
            .or(packet.pts)
            .and_then(|t| ticks_to_us(t, d.track_time_base(packet.track_id)))
            .or(self.time);
        self.packet = Some(packet);
    }
}

fn estimate(playlist: &MediaPlaylist, sequence: u64, at: i64) -> Option<usize> {
    let mut seconds = 0.;
    let mut chosen = None;
    for (i, s) in playlist.segments.iter().enumerate() {
        if !s.gap && s.discontinuity_sequence == sequence {
            if chosen.is_some() && (seconds * 1e6_f64).round() as i64 > at {
                break;
            }
            chosen = Some(i);
        }
        seconds += s.duration_secs;
    }
    chosen
}

impl<F: SegmentFetcher, A: Allocator> HlsDemuxer<F, A> {
    /// Open the selected external audio rendition on the picture clock (HLS-D41–42).
    pub fn open_with_sound(
        fetcher: F,
        allocator: A,
        limits: Limits,
        playlist: MediaPlaylist,
        options: OpenOptions,
        audio: F,
        sound: SoundPlaylist,
    ) -> Result<Self, Error> {
        let imports = options.imports.clone();
        let mut main = Self::open_with(fetcher, allocator, limits, playlist, options)?;
        let (seq, rolling) = {
            let chain = main.shared.borrow();
            (
                chain
                    .playlist
                    .get(chain.run_first_idx)
                    .ok_or(Error::BehindWindow)?
                    .discontinuity_sequence,
                chain.playlist.rolling(),
            )
        };
        let clock = clock::Clock::new(seq, main.run_offset_us);
        let landing = main
            .seek_non_primary_floor_us
            .unwrap_or(main.base_offset_us);
        let at = landing.saturating_sub(main.base_offset_us);
        let initial = !rolling && at == 0;
        let idx = estimate(&sound.playlist, seq, at).ok_or(Error::NotReady)?;
        let options = OpenOptions {
            imports,
            ..Default::default()
        };
        let mut reader = Self::open_list(
            audio,
            main.allocator.clone(),
            limits,
            sound.playlist,
            options,
            Some(idx),
        )?;
        reader.clock = Some(clock.follower());
        main.clock = Some(clock);
        reader.align_initial(idx, landing);
        if !initial {
            if !reader.is_ended() && reader.window().newest_us <= landing {
                return Err(Error::NotReady);
            }
            if reader.estimated_segment_start_us(idx) > landing
                || reader.segment_index_for_time(landing) != idx
            {
                reader.seek(landing)?;
            }
        }
        let mut joined = Sound {
            reader,
            tracks: main
                .tracks
                .iter()
                .filter(|t| t.kind != TrackKind::Audio)
                .cloned()
                .collect(),
            ids: vec![],
            picture: Head::default(),
            audio: Head::default(),
            floor: (!initial).then_some(landing),
            pending: None,
        };
        joined.add_audio(sound.rendition)?;
        main.sound = Some(Box::new(joined));
        Ok(main)
    }

    fn align_initial(&mut self, idx: usize, landing: i64) {
        let raw = self.base_offset_us;
        self.settle_offset(idx, raw, 0, landing);
        let first = raw.saturating_add(self.run_offset_us);
        self.base_offset_us = first.saturating_sub(self.playlist_time_us_before(idx));
        self.record_observed_seg_start(idx, first, true);
        let mut packets = std::mem::take(&mut self.buffered_packets);
        for packet in &mut packets {
            self.apply_run_offset(packet)
        }
        self.buffered_packets = packets;
    }

    pub(super) fn read_joined(&mut self) -> Result<Option<Packet>, Error> {
        let Some(mut sound) = self.sound.take() else {
            return self.read_next_packet();
        };
        let result = sound.read(self);
        self.sound = Some(sound);
        result
    }

    pub(super) fn seek_joined(&mut self, target: i64) -> Result<SeekOutcome, Error> {
        let Some(mut sound) = self.sound.take() else {
            return self.seek_one(target);
        };
        let result = self.seek_one(target).and_then(|out| {
            if let SeekOutcome::Done { landed_us } = out {
                sound.picture = Head::default();
                sound.audio = Head::default();
                sound.floor = Some(landed_us);
                sound.pending = Some(landed_us);
                sound.retry_seek()?;
            }
            Ok(out)
        });
        self.sound = Some(sound);
        result
    }
}

impl<F: SegmentFetcher, A: Allocator> Sound<F, A> {
    fn add_audio(&mut self, r: MediaRendition) -> Result<(), Error> {
        let mut id = 0_u32;
        for track in self
            .reader
            .tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Audio)
        {
            loop {
                id = id.checked_add(1).ok_or(Error::TrackMismatch)?;
                if !self.tracks.iter().any(|t| t.id == id) {
                    break;
                }
            }
            let mut t = track.clone();
            self.ids.push((t.id, id));
            t.id = id;
            if t.language.is_none() {
                t.language = r.language.clone()
            }
            if t.name.is_none() {
                t.name = Some(r.name.clone())
            }
            self.tracks.push(t);
        }
        if self.ids.is_empty() {
            return Err(Error::TrackMismatch);
        }
        Ok(())
    }

    fn retry_seek(&mut self) -> Result<(), Error> {
        if let Some(target) = self.pending {
            match self.reader.seek_one(target) {
                Ok(_) => self.pending = None,
                Err(Error::NotReady) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn picture(&mut self, main: &mut HlsDemuxer<F, A>) -> Result<(), Error> {
        while self.picture.packet.is_none() && !self.picture.done {
            let Some(p) = main.read_next_packet()? else {
                self.picture.done = true;
                main.clock.as_ref().unwrap().finish();
                break;
            };
            if main
                .tracks
                .iter()
                .any(|t| t.id == p.track_id && t.kind != TrackKind::Audio)
            {
                self.picture.hold(main, p);
            }
        }
        Ok(())
    }

    fn audio(&mut self) -> Result<(), Error> {
        self.retry_seek()?;
        if self.pending.is_some() {
            return Err(Error::NotReady);
        }
        while self.audio.packet.is_none() && !self.audio.done {
            let Some(p) = self.reader.read_next_packet()? else {
                self.audio.done = true;
                break;
            };
            let Some(&(_, id)) = self.ids.iter().find(|(old, _)| *old == p.track_id) else {
                continue;
            };
            if let Some(floor) = self.floor
                && let Some(t) = self.reader.packet_time_us(&p)
            {
                if t < floor {
                    continue;
                }
                self.floor = None;
            }
            self.audio.hold(&self.reader, p);
            self.audio.packet.as_mut().unwrap().track_id = id;
        }
        Ok(())
    }

    fn read(&mut self, main: &mut HlsDemuxer<F, A>) -> Result<Option<Packet>, Error> {
        self.picture(main)?;
        match self.audio() {
            Err(Error::NotReady) if self.reader.clock.as_ref().unwrap().waiting => {}
            result => result?,
        }
        if self.picture.packet.is_some()
            && (self.audio.packet.is_none() || self.picture.time <= self.audio.time)
        {
            Ok(self.picture.packet.take())
        } else {
            Ok(self.audio.packet.take())
        }
    }
}
