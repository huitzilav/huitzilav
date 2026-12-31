// SPDX-License-Identifier: MPL-2.0
//! HLS-D42. Each list keeps its original track layout and packet reader.
use super::*;
use crate::{MediaRendition, SoundPlaylist};

pub(super) enum Mode {
    Single,
    Picture,
    Audio(usize),
}

pub(super) struct Sound<F: SegmentFetcher, A: Allocator> {
    pub(super) reader: HlsDemuxer<F, A>,
    pub(super) tracks: Vec<Track>,
    ids: Vec<(u32, u32)>,
    picture: Head,
    audio: Head,
    floor: Option<i64>,
    pending: Option<i64>,
    initial_landing: Option<i64>,
}

#[derive(Default)]
struct Head {
    packet: Option<Packet>,
    time: Option<i64>,
    done: bool,
    /// The other list's time and the number of reloads when this list last had nothing new.
    asked: Option<(i64, u64)>,
}

fn waiting(result: Result<(), Error>) -> Result<bool, Error> {
    match result {
        Err(Error::NotReady) => Ok(true),
        Ok(()) => Ok(false),
        Err(e) => Err(e),
    }
}

impl Head {
    /// HLS-D44. Packets come much faster than they play. Without news ask again once the other
    /// list is half a target duration on, or after the caller has waited.
    fn due<F: SegmentFetcher, A: Allocator>(&self, own: &HlsDemuxer<F, A>, other: &Self) -> bool {
        self.asked.is_none_or(|(at, reloads)| {
            let half = i64::try_from(own.target_duration_us() / 2).unwrap_or(i64::MAX);
            own.reloads() != reloads || other.time.is_some_and(|t| t.saturating_sub(at) >= half)
        })
    }
    fn note<F: SegmentFetcher, A: Allocator>(
        &mut self,
        own: &HlsDemuxer<F, A>,
        before: u64,
        waits: bool,
        other: &Self,
    ) {
        let reloads = own.reloads();
        self.asked =
            (waits && reloads != before).then_some((other.time.unwrap_or(i64::MIN), reloads));
    }
    fn can_advance<F: SegmentFetcher, A: Allocator>(&self, other: &HlsDemuxer<F, A>) -> bool {
        self.packet.is_some()
            && self.time.is_none_or(|t| {
                let lead = i64::try_from(other.target_duration_us()).unwrap_or(i64::MAX);
                t <= other.window().newest_us.saturating_add(lead)
            })
    }
    fn hold<F: SegmentFetcher, A: Allocator>(&mut self, d: &HlsDemuxer<F, A>, packet: Packet) {
        self.time = packet
            .dts
            .or(packet.pts)
            .and_then(|t| ticks_to_us(t, d.track_time_base(packet.track_id)))
            .or(self.time);
        self.packet = Some(packet);
    }
}

/// The most that the sound may begin behind the picture after a skip (HLS-D42).
const LATEST_SOUND_US: i64 = 100_000;

fn estimate(playlist: &MediaPlaylist, sequence: u64, at: i64) -> Option<usize> {
    let at = at.saturating_add(LATEST_SOUND_US);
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
    fn reloads(&self) -> u64 {
        self.shared.borrow().reloads
    }

    /// Open the selected external audio rendition on the picture clock (HLS-D41–42).
    pub fn open_with_sound(
        fetcher: F,
        allocator: A,
        limits: Limits,
        playlist: MediaPlaylist,
        options: OpenOptions,
        mut audio: F,
        sound: SoundPlaylist,
    ) -> Result<Self, Error> {
        anticipate(
            &mut audio,
            &playlist,
            &sound.playlist,
            options.start_time_us,
        );
        let imports = options.imports.clone();
        let mut main = Self::open_list(
            fetcher,
            SharedAllocator(Rc::new(RefCell::new(allocator))),
            limits,
            playlist,
            options,
            Mode::Picture,
        )?;
        if main.tracks.iter().all(|t| t.kind == TrackKind::Audio) {
            return Ok(main);
        }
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
        let idx = estimate(&sound.playlist, seq, at).ok_or(if sound.playlist.end_list {
            Error::InvalidPlaylist("no sound for this part of the picture")
        } else {
            Error::NotReady
        })?;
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
            Mode::Audio(idx),
        )?;
        reader.clock = Some(clock.follower());
        main.clock = Some(clock);
        reader.align_initial(idx, landing);
        if !initial {
            if !reader.is_ended() && reader.window().newest_us <= landing {
                return Err(Error::NotReady);
            }
            let reach = reader.sound_reach(landing);
            // Sound that starts later in its list than the picture has nothing earlier to look for.
            let elsewhere = if reader.estimated_segment_start_us(idx) > reach {
                reader.prev_non_gap(idx).is_some()
            } else {
                reader.segment_index_for_time(reach) != idx
            };
            if elsewhere {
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
            initial_landing: Some(landing),
        };
        joined.add_audio(sound.rendition)?;
        main.sound = Some(Box::new(joined));
        Ok(main)
    }

    /// Lists cut by their own clocks begin up to two packets apart. A sound segment that begins
    /// so much behind `target` will do, or a skip would fetch the one before it for a single
    /// packet. 100 µs are for rounded times (HLS-D42).
    pub(super) fn sound_reach(&self, target: i64) -> i64 {
        let packet = self.clock.as_ref().map_or(0, |c| c.packet_us);
        let two = packet.saturating_mul(2).min(packet.max(LATEST_SOUND_US));
        target.saturating_add((two - 100).max(0))
    }

    /// How far the picture goes on without the sound of a break it hasn't come to (HLS-D41).
    fn break_patience_us(&self) -> i64 {
        i64::try_from(self.target_duration_us())
            .unwrap_or(i64::MAX)
            .saturating_mul(3)
    }

    fn announce_seek(&self, target: i64) {
        let idx = self.segment_index_for_time(self.sound_reach(target));
        let mut state = self.shared.borrow_mut();
        let SharedChain {
            playlist,
            fetcher,
            init_cache,
            ..
        } = &mut *state;
        if let Some(seg) = playlist.get(idx) {
            let cached =
                matches!(init_cache,InitCache::Ready(map,_) if Some(&*map)==seg.map.as_ref());
            announce(fetcher, seg, cached);
        }
    }

    fn prune(&self, audio: &Self) {
        let oldest = |d: &Self| {
            let st = d.shared.borrow();
            let list = &st.playlist;
            list.get(list.end() - list.retained())
                .map_or(u64::MAX, |s| s.discontinuity_sequence)
        };
        self.clock
            .as_ref()
            .unwrap()
            .forget(oldest(self).min(oldest(audio)));
    }

    // A duration estimate can fall on the wrong side of a break. Never probe
    // a later epoch just because the sound segments are cut differently.
    pub(super) fn sound_index(&self, idx: usize) -> Result<usize, Error> {
        let Some(c) = self.clock.as_ref().filter(|c| c.follower && !c.alone) else {
            return Ok(idx);
        };
        let patience = self.break_patience_us();
        let seq = c.sequence();
        let st = self.shared.borrow();
        let list = &st.playlist;
        let Some(segment) = list.get(idx) else {
            return Err(Error::BehindWindow);
        };
        if segment.discontinuity_sequence == seq {
            return Ok(idx);
        }
        let matches = |&i: &usize| {
            list.get(i)
                .is_some_and(|s| !s.gap && s.discontinuity_sequence == seq)
        };
        if segment.discontinuity_sequence < seq {
            (idx..list.end())
                .find(matches)
                .ok_or(Error::NotReady)
                .or_else(|e| {
                    let listed = list.time(list.end()).saturating_sub(list.time(idx));
                    if list.end_list || listed > patience {
                        Ok(idx)
                    } else {
                        Err(e)
                    }
                })
        } else {
            Ok((list.first()..idx).rev().find(matches).unwrap_or(idx))
        }
    }

    pub(super) fn can_step_back(&self, idx: usize) -> bool {
        self.clock.as_ref().is_none_or(|c| {
            !c.follower
                || c.alone
                || self
                    .shared
                    .borrow()
                    .playlist
                    .get(idx)
                    .is_some_and(|s| s.discontinuity_sequence == c.sequence())
        })
    }

    fn align_initial(&mut self, idx: usize, landing: i64) {
        let raw = self.base_offset_us;
        self.settle_offset(idx, raw, 0, landing);
        let first = raw.saturating_add(self.run_offset_us);
        let primary = |p: &&Packet| p.track_id == self.primary_track_id;
        // Segments in front of it can be empty.
        let segment = self
            .buffered_packets
            .iter()
            .find(primary)
            .and_then(|p| self.shared.borrow().segment_at(p.pos))
            .unwrap_or(idx);
        self.base_offset_us = first.saturating_sub(self.playlist_time_us_before(segment));
        self.record_observed_seg_start(segment, first, true);
        let mut packets = std::mem::take(&mut self.buffered_packets);
        for packet in &mut packets {
            self.apply_run_offset(packet)
        }
        let primary = |p: &&Packet| p.track_id == self.primary_track_id;
        let packet_us = packets
            .iter()
            .find(primary)
            .and_then(|p| ticks_to_us(p.duration, self.track_time_base(p.track_id)));
        self.clock.as_mut().unwrap().packet_us = packet_us.unwrap_or(0);
        self.buffered_packets = packets;
    }

    pub(super) fn read_joined(&mut self) -> Result<Option<Packet>, Error> {
        let Some(mut sound) = self.sound.take() else {
            return self.read_next_packet();
        };
        sound.initial_landing = None;
        let result = sound.read(self);
        self.prune(&sound.reader);
        self.sound = Some(sound);
        result
    }

    pub(super) fn seek_joined(&mut self, target: i64) -> Result<SeekOutcome, Error> {
        let Some(mut sound) = self.sound.take() else {
            return self.seek_one(target);
        };
        let reusable = sound.initial_landing.take();
        if reusable.is_none()
            || self
                .hinted_landing
                .is_none_or(|l| target < l.landed_us || target > l.target_us)
        {
            sound.reader.announce_seek(target);
        }
        let result = self.seek_one(target).and_then(|out| {
            if let SeekOutcome::Done { landed_us } = out {
                sound.picture = Head::default();
                sound.audio = Head::default();
                sound.floor = Some(landed_us);
                if reusable == Some(landed_us) {
                    sound.initial_landing = reusable;
                    return Ok(out);
                }
                sound.pending = Some(landed_us);
                sound.retry_seek()?;
            }
            Ok(out)
        });
        self.prune(&sound.reader);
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

    fn picture_waits(&mut self, main: &mut HlsDemuxer<F, A>) -> Result<bool, Error> {
        if !self.picture.due(main, &self.audio) {
            return Ok(true);
        }
        let before = main.reloads();
        let waits = waiting(self.picture(main))?;
        self.picture.note(main, before, waits, &self.audio);
        Ok(waits)
    }

    fn audio_waits(&mut self) -> Result<bool, Error> {
        if !self.audio.due(&self.reader, &self.picture) {
            return Ok(true);
        }
        let before = self.reader.reloads();
        let waits = waiting(self.audio())?;
        self.audio.note(&self.reader, before, waits, &self.picture);
        Ok(waits)
    }

    fn overdue(&self) -> bool {
        self.reader.unopened_run.is_some_and(|run| {
            let listed = self.reader.estimated_segment_start_us(run);
            let latest = listed.saturating_add(self.reader.break_patience_us());
            self.picture.time.is_some_and(|t| t > latest)
        })
    }

    fn read(&mut self, main: &mut HlsDemuxer<F, A>) -> Result<Option<Packet>, Error> {
        let picture_wait = self.picture_waits(main)?;
        let audio_wait = self.audio_waits()?;
        let clock_wait = self.reader.clock.as_ref().unwrap().waiting && self.pending.is_none();
        if clock_wait && self.overdue() {
            // The picture has gone past the break the sound waits at.
            let sequence = self.reader.shared.borrow().current_sequence;
            self.reader.diagnostics.push(Diagnostic {
                rule: "HLS-D41",
                offset: sequence.unwrap_or(0),
                track: None,
            });
            self.reader.clock.as_mut().unwrap().alone = true;
        }
        if picture_wait && !self.audio.can_advance(main)
            || audio_wait && !clock_wait && !self.picture.can_advance(&self.reader)
            || clock_wait && picture_wait
        {
            self.picture.asked = None;
            self.audio.asked = None;
            return Err(Error::NotReady);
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

// HLS-D45. Use only the lists here. The real landing can change after probing.
fn anticipate<F: SegmentFetcher>(
    fetcher: &mut F,
    main: &MediaPlaylist,
    sound: &MediaPlaylist,
    hint: Option<i64>,
) {
    let rolling = !main.end_list && main.playlist_type.is_none() && main.media_sequence > 0;
    let end = (main.segments.iter().map(|s| s.duration_secs).sum::<f64>() * 1e6).round() as i64;
    let at = hint
        .filter(|&h| h > 0 || rolling && h == 0)
        .or_else(|| {
            main.start.map(|start| {
                let t = (start.time_offset * 1e6) as i64;
                if t < 0 { end.saturating_add(t) } else { t }
            })
        })
        .unwrap_or_else(|| {
            if rolling {
                end.saturating_sub((main.target_duration as i64).saturating_mul(3_000_000))
            } else {
                0
            }
        });
    let at = if at >= end { 0 } else { at.max(0) };
    let mut elapsed = 0.;
    let mut seq = None;
    for s in &main.segments {
        if (elapsed * 1e6_f64).round() as i64 > at {
            break;
        }
        if !s.gap {
            seq = Some(s.discontinuity_sequence)
        }
        elapsed += s.duration_secs;
    }
    if let Some(i) = seq.and_then(|seq| estimate(sound, seq, at)) {
        announce(fetcher, &sound.segments[i], false);
    }
}
fn announce<F: SegmentFetcher>(fetcher: &mut F, s: &crate::MediaSegment, cached: bool) {
    if s.gap
        || s.key
            .as_ref()
            .is_some_and(|k| k.is_unsupported_encryption())
    {
        return;
    }
    let init = s.map.as_ref().filter(|_| !cached).map(|m| SegmentRequest {
        uri: &m.uri,
        byte_range: m.byte_range,
        kind: RequestKind::Init,
    });
    fetcher.upcoming_run(
        init.as_ref(),
        &SegmentRequest {
            uri: &s.uri,
            byte_range: s.byte_range,
            kind: RequestKind::Media {
                sequence: s.sequence,
            },
        },
    );
}
