// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]
#![cfg(all(
    feature = "rawaudio",
    feature = "matroska",
    feature = "isobmff",
    feature = "mpegts"
))]
//! Tests against media samples that exist only on a developer's machine.
//!
//! The manifest lives at `$HUITZIL_LOCAL_SAMPLES`, else `test-media/local/samples.txt`
//! (gitignored). One sample per line: `<feature-id> <absolute path>`; `#` starts a
//! comment. A missing manifest or sample makes the test print one line and pass.
//! See `test-media/README.md`.
use huitzil_container::{
    SeekOutcome, isobmff::Mp4Demuxer, matroska::MkvDemuxer, mpegts::TsDemuxer,
    rawaudio::RawAudioDemuxer,
};
use huitzil_core::{
    ByteSource, CodecId, Diagnostic, HeapAllocator, IoError, Limits, Packet, Track, TrackKind,
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

struct Source(File);
impl ByteSource for Source {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, IoError> {
        self.0.seek(SeekFrom::Start(offset))?;
        Ok(self.0.read(buf)?)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.metadata().unwrap().len())
    }
    fn seekable(&self) -> bool {
        true
    }
}

fn manifest_path() -> PathBuf {
    match std::env::var_os("HUITZIL_LOCAL_SAMPLES") {
        Some(p) => PathBuf::from(p),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-media/local/samples.txt"),
    }
}

/// Paths listed for `feature`, or `None` (after printing why) when nothing can run.
fn samples(feature: &str) -> Option<Vec<PathBuf>> {
    let manifest = manifest_path();
    let Ok(text) = std::fs::read_to_string(&manifest) else {
        eprintln!("skipped {feature}: no manifest at {}", manifest.display());
        return None;
    };
    let mut found = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((id, path)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if id != feature {
            continue;
        }
        let path = PathBuf::from(path.trim());
        if path.is_file() {
            found.push(path);
        } else {
            eprintln!("skipped {feature} sample {}: file missing", path.display());
        }
    }
    if found.is_empty() {
        eprintln!(
            "skipped {feature}: no sample present in {}",
            manifest.display()
        );
        return None;
    }
    Some(found)
}

/// One opened demuxer, whatever the container.
// Test-only; the size difference between variants does not matter.
#[allow(clippy::large_enum_variant)]
enum Demux {
    Raw(RawAudioDemuxer<Source, HeapAllocator>),
    Mkv(MkvDemuxer<Source, HeapAllocator>),
    Mp4(Mp4Demuxer<Source, HeapAllocator>),
    Ts(TsDemuxer<Source, HeapAllocator>),
}

macro_rules! each {
    ($self:ident, $d:ident => $e:expr) => {
        match $self {
            Demux::Mkv($d) => $e,
            Demux::Mp4($d) => $e,
            Demux::Raw($d) => $e,
            Demux::Ts($d) => $e,
        }
    };
}

impl Demux {
    fn open(path: &Path) -> Self {
        let src = Source(File::open(path).unwrap());
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let name = path.display();
        match ext.to_ascii_lowercase().as_str() {
            "mkv" | "mka" | "mks" | "webm" => Demux::Mkv(
                MkvDemuxer::open(src, HeapAllocator, Limits::default())
                    .unwrap_or_else(|e| panic!("{name}: open: {e:?}")),
            ),
            "mp4" | "m4a" | "m4v" | "mov" => Demux::Mp4(
                Mp4Demuxer::open(src, HeapAllocator, Limits::default())
                    .unwrap_or_else(|e| panic!("{name}: open: {e:?}")),
            ),
            "ts" | "m2ts" | "mts" => Demux::Ts(
                TsDemuxer::open(src, HeapAllocator, Limits::default())
                    .unwrap_or_else(|e| panic!("{name}: open: {e:?}")),
            ),
            "thd" | "dts" | "dtshd" | "mlp" | "ac3" | "eac3" | "ec3" | "aac" | "mp3" | "mp2" => {
                Demux::Raw(RawAudioDemuxer::open(src, HeapAllocator, Limits::default()).unwrap())
            }
            other => panic!("{name}: unsupported extension {other:?}"),
        }
    }
    fn tracks(&self) -> Vec<Track> {
        each!(self, d => d.tracks().to_vec())
    }
    fn read_packet(&mut self) -> Option<Packet> {
        each!(self, d => d.read_packet().unwrap())
    }
    fn diagnostics(&mut self) -> Vec<Diagnostic> {
        each!(self, d => d.take_diagnostics())
    }
    fn seek(&mut self, us: i64) -> SeekOutcome {
        each!(self, d => d.seek(us).unwrap())
    }
}

const TAIL: u64 = 1 << 20;

fn to_us(ticks: i64, t: &Track) -> i64 {
    (i128::from(ticks) * 1_000_000 * i128::from(t.time_base.num) / i128::from(t.time_base.den))
        as i64
}

/// Generic checks for one file; returns its tracks and packet counts per track.
///
/// DTS must be non-decreasing per track with zero tolerance (packets without DTS
/// are not compared). After seeking to the middle, the first packet of the
/// seek track must lie within 2 s of the landing point, which itself must be no
/// later than 1 s past the target and no more than 30 s before it.
fn check_file(path: &Path, feature: &str) -> (Vec<Track>, BTreeMap<u32, usize>) {
    let feature = feature.strip_prefix("raw-").unwrap_or(feature);
    let name = path.display().to_string();
    let mut d = Demux::open(path);
    let tracks = d.tracks();
    assert!(!tracks.is_empty(), "{name}: no tracks");
    let by_id: BTreeMap<u32, &Track> = tracks.iter().map(|t| (t.id, t)).collect();
    let mut counts = BTreeMap::<u32, usize>::new();
    let mut last_dts = BTreeMap::<u32, i64>::new();
    let mut end_us = 0i64;
    let mut dolby = BTreeMap::new();
    while let Some(p) = d.read_packet() {
        let codec = by_id[&p.track_id].codec.codec;
        let n = counts.get(&p.track_id).copied().unwrap_or_default();
        if ((codec == CodecId::TrueHd && n < 64) || (codec == CodecId::Eac3 && n < 8))
            && let Some(profile) = huitzil_container::audio_profile(codec, &p.data)
        {
            let found = dolby.entry(p.track_id).or_insert(profile);
            if profile == huitzil_core::AudioProfile::Eac3Atmos {
                *found = profile;
            }
        }
        if !counts.contains_key(&p.track_id) && by_id[&p.track_id].codec.codec == CodecId::Dts {
            use huitzil_core::AudioProfile::*;
            let track = by_id[&p.track_id];
            let expected = match feature {
                "dts-es" => Some(DtsEs),
                // TS 102 114 identifies XLL but gives no DTS:X marker.
                "dtsx" => Some(DtsHdMa),
                "dts-hdma" => Some(
                    if tracks
                        .iter()
                        .find(|t| t.codec.codec == CodecId::Dts)
                        .unwrap()
                        .id
                        == track.id
                    {
                        DtsHdMa
                    } else {
                        DtsCore
                    },
                ),
                "dts-mp4" => Some(if track.codec.audio.unwrap().channels == 8 {
                    DtsHdMa
                } else {
                    DtsCore
                }),
                _ => None,
            };
            if expected.is_some() {
                assert_eq!(huitzil_container::dts_profile(&p.data), expected);
            }
        }
        *counts.entry(p.track_id).or_default() += 1;
        let pts = p
            .pts
            .unwrap_or_else(|| panic!("{name}: track {} packet without PTS", p.track_id));
        if let Some(dts) = p.dts {
            if let Some(&prev) = last_dts.get(&p.track_id) {
                assert!(
                    dts >= prev,
                    "{name}: track {} DTS went back {prev} -> {dts}",
                    p.track_id
                );
            }
            last_dts.insert(p.track_id, dts);
        }
        if let Some(t) = by_id.get(&p.track_id) {
            end_us = end_us.max(to_us(pts, t));
        }
    }
    for t in &tracks {
        use huitzil_core::AudioProfile::*;
        let expected = match (t.codec.codec, feature) {
            (CodecId::TrueHd, "truehd-atmos") => TrueHdAtmos,
            (CodecId::TrueHd, _) => TrueHd,
            (CodecId::Eac3, "eac3-atmos") => Eac3Atmos,
            (CodecId::Eac3, _) => Eac3,
            _ => continue,
        };
        assert_eq!(dolby.get(&t.id), Some(&expected), "track {}", t.id);
    }
    // Some samples are cuts that end mid-element: a diagnostic in the last
    // 1 MiB of the file is expected there and only printed.
    let size = std::fs::metadata(path).unwrap().len();
    let mut unexpected = Vec::new();
    for x in d.diagnostics() {
        assert!(!matches!(d, Demux::Raw(_)));
        let tail = x.offset + TAIL >= size;
        eprintln!(
            "{name}: diagnostic {x:?}{}",
            if tail { " (file tail)" } else { "" }
        );
        if !tail {
            unexpected.push(x);
        }
    }
    assert!(unexpected.is_empty(), "{name}: diagnostics {unexpected:?}");
    // Subtitle tracks are sparse: a cut may hold no cue for some of them (the
    // feature checks require packets on at least one track of their codec).
    for t in &tracks {
        let n = counts.get(&t.id).copied().unwrap_or(0);
        eprintln!(
            "{name}: track {} {:?} {:?}: {n} packets",
            t.id, t.kind, t.codec.codec
        );
        if t.kind != TrackKind::Subtitle {
            assert!(
                n > 0,
                "{name}: track {} ({:?}) has no packets",
                t.id,
                t.codec.codec
            );
        }
    }

    // Seek to the middle of a fresh demuxer.
    let mut first_us = None;
    {
        let mut probe = Demux::open(path);
        if let Some(p) = probe.read_packet() {
            first_us = Some(to_us(p.pts.unwrap(), by_id[&p.track_id]));
        }
    }
    let start = first_us.unwrap_or(0);
    let target = start + (end_us - start) / 2;
    let mut d = Demux::open(path);
    match d.seek(target) {
        SeekOutcome::NeedsReopen { .. } => eprintln!("{name}: not seekable, seek skipped"),
        SeekOutcome::Done { landed_us } => {
            assert!(
                landed_us <= target + 1_000_000 && landed_us >= target - 30_000_000,
                "{name}: seek to {target} landed at {landed_us}"
            );
            let seek_track = tracks
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .unwrap_or(&tracks[0])
                .id;
            let mut seen = None;
            for _ in 0..10_000 {
                let Some(p) = d.read_packet() else { break };
                if p.track_id == seek_track {
                    seen = Some(to_us(p.pts.unwrap(), by_id[&p.track_id]));
                    break;
                }
            }
            let got = seen.unwrap_or_else(|| panic!("{name}: no packet after seek"));
            assert!(
                (got - landed_us).abs() <= 2_000_000,
                "{name}: seek to {target} landed at {landed_us}, first packet at {got}"
            );
            eprintln!("{name}: seek {target} us -> landed {landed_us}, first packet {got}");
        }
    }
    (tracks, counts)
}

fn run(feature: &str, specific: impl Fn(&Path, &[Track], &BTreeMap<u32, usize>)) {
    let Some(paths) = samples(feature) else {
        return;
    };
    for path in paths {
        let (tracks, counts) = check_file(&path, feature);
        specific(&path, &tracks, &counts);
        eprintln!("{feature}: {} ok", path.display());
    }
}

/// Tracks of `codec`; at least one must exist and carry packets.
fn find<'a>(
    path: &Path,
    tracks: &'a [Track],
    counts: &BTreeMap<u32, usize>,
    codec: CodecId,
) -> Vec<&'a Track> {
    let found: Vec<_> = tracks.iter().filter(|t| t.codec.codec == codec).collect();
    assert!(!found.is_empty(), "{}: no {codec:?} track", path.display());
    assert!(
        found
            .iter()
            .any(|t| counts.get(&t.id).copied().unwrap_or(0) > 0),
        "{}: no {codec:?} packets",
        path.display()
    );
    found
}

fn codec_only(feature: &str, codec: CodecId) {
    run(feature, |path, tracks, counts| {
        find(path, tracks, counts, codec);
    });
}

fn subtitle(feature: &str, codec: CodecId) {
    run(feature, |path, tracks, counts| {
        for t in find(path, tracks, counts, codec) {
            assert_eq!(t.kind, TrackKind::Subtitle, "{}", path.display());
        }
    });
}

/// Profile and base-layer compatibility id from a Dolby Vision configuration
/// record: byte 2 holds the 7-bit profile above the level's top bit, and the
/// top four bits of byte 4 hold the compatibility id.
fn dolby_vision(feature: &str, profile: u8, compat: u8) {
    run(feature, |path, tracks, _| {
        let video = tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .unwrap_or_else(|| panic!("{}: no video track", path.display()));
        let params = video
            .codec
            .video
            .as_ref()
            .unwrap_or_else(|| panic!("{}: no video params", path.display()));
        let cfg = params
            .dolby_vision_config
            .as_ref()
            .unwrap_or_else(|| panic!("{}: no Dolby Vision config", path.display()));
        assert!(cfg.len() >= 5, "{}: config {cfg:?}", path.display());
        assert_eq!(
            (cfg[2] >> 1, cfg[4] >> 4),
            (profile, compat),
            "{}: config {cfg:02x?}",
            path.display()
        );
    });
}

#[test]
fn truehd_atmos() {
    run("truehd-atmos", |path, tracks, counts| {
        for t in find(path, tracks, counts, CodecId::TrueHd) {
            if let Some(a) = t.codec.audio
                && a.channels != 0
            {
                assert_eq!(a.channels, 8, "{}", path.display());
            }
        }
    });
}

#[test]
fn eac3_atmos() {
    codec_only("eac3-atmos", CodecId::Eac3)
}

#[test]
fn dts_hdma() {
    codec_only("dts-hdma", CodecId::Dts)
}

#[test]
fn dtsx() {
    codec_only("dtsx", CodecId::Dts)
}

// DTS (core and DTS-HD MA) in MP4. Kept apart from `dts-hdma`.
#[test]
fn dts_mp4() {
    run("dts-mp4", |path, tracks, counts| {
        find(path, tracks, counts, CodecId::Dts);
        for t in tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video && t.codec.codec == CodecId::H264)
        {
            assert_eq!(
                t.codec.video.as_ref().and_then(|v| v.frame_rate),
                Some(huitzil_core::Rational::new(30, 1))
            );
        }
    });
}

#[test]
fn dts_es() {
    codec_only("dts-es", CodecId::Dts)
}

#[test]
fn pgs() {
    subtitle("pgs", CodecId::HdmvPgs)
}

#[test]
fn dvbsub() {
    subtitle("dvbsub", CodecId::DvbSubtitle)
}

#[test]
fn dvdsub() {
    subtitle("dvdsub", CodecId::DvdSubtitle)
}

#[test]
fn dv5() {
    dolby_vision("dv5", 5, 0)
}

#[test]
fn dv81() {
    dolby_vision("dv81", 8, 1)
}

#[test]
fn dv84() {
    dolby_vision("dv84", 8, 4)
}

#[test]
fn raw_samples() {
    use huitzil_core::AudioProfile::*;
    for (name, codec, profile) in [
        ("raw-truehd-atmos", CodecId::TrueHd, TrueHdAtmos),
        ("raw-dtsx", CodecId::Dts, DtsHdMa),
        ("raw-dts-es", CodecId::Dts, DtsEs),
        ("raw-dts-hdma", CodecId::Dts, DtsHdMa),
    ] {
        run(name, |path, tracks, counts| {
            let Demux::Raw(mut linear) = Demux::open(path) else {
                unreachable!()
            };
            let mut keys = Vec::new();
            let mut end = 0;
            while let Some(p) = linear.read_packet().unwrap() {
                end = p.pts.unwrap() + p.duration;
                if p.keyframe {
                    keys.push((p.pts.unwrap(), p.pos));
                }
            }
            let Demux::Raw(mut indexed) = Demux::open(path) else {
                unreachable!()
            };
            let rate = i64::from(indexed.tracks()[0].codec.audio.unwrap().sample_rate);
            for us in [end * 500_000 / rate, 5_000_000] {
                let &(pts, pos) = keys
                    .iter()
                    .rev()
                    .find(|(t, _)| t * 1_000_000 <= us * rate)
                    .unwrap();
                assert_eq!(
                    indexed.seek(us).unwrap(),
                    SeekOutcome::Done {
                        landed_us: pts * 1_000_000 / rate
                    }
                );
                let p = indexed.read_packet().unwrap().unwrap();
                assert_eq!((p.pts, p.pos, p.keyframe), (Some(pts), pos, true));
                eprintln!("{name} target={us} pts={pts} pos={pos} rate={rate} end={end}");
            }
            assert_eq!(indexed.scan_duration().unwrap(), Some(end));
            let track = find(path, tracks, counts, codec)[0];
            assert_eq!(track.codec.audio.unwrap().profile, Some(profile));
        });
    }
}
