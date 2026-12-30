// SPDX-License-Identifier: MPL-2.0
use huitzil_container::{any::AnyDemuxer, detect_format};
use huitzil_core::{ByteSource, HeapAllocator, IoError, Limits};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

struct File(Vec<u8>);
impl ByteSource for File {
    fn read_at(&mut self, off: u64, b: &mut [u8]) -> Result<usize, IoError> {
        let src = self.0.get(off as usize..).unwrap_or_default();
        let n = src.len().min(b.len());
        b[..n].copy_from_slice(&src[..n]);
        Ok(n)
    }
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as _)
    }
    fn seekable(&self) -> bool {
        true
    }
}
fn compile(sources: &[&str], archive: &Path, exe: &Path) {
    let status = Command::new("cc")
        .args(if cfg!(target_arch = "x86") {
            // With the old floating-point unit, 0.053f differs from itself once stored.
            &["-m32", "-msse2", "-mfpmath=sse"][..]
        } else {
            &[]
        })
        .arg(format!(
            "-DEXPECT_SUBTITLES={}",
            u8::from(cfg!(feature = "subtitles"))
        ))
        .arg(format!("-DEXPECT_HLS={}", u8::from(cfg!(feature = "hls"))))
        .arg(format!(
            "-DEXPECT_HTTP={}",
            u8::from(cfg!(feature = "http"))
        ))
        .arg(format!(
            "-DEXPECT_HTTP3={}",
            u8::from(cfg!(feature = "http3"))
        ))
        .arg(format!(
            "-DEXPECT_AUDIO={}",
            u8::from(cfg!(feature = "audio"))
        ))
        .arg(format!(
            "-DEXPECT_CONVERT={}",
            u8::from(cfg!(feature = "convert"))
        ))
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-Iinclude"])
        .args(sources)
        .arg(archive)
        .args(["-lm", "-ldl", "-lpthread", "-o"])
        .arg(exe)
        .status()
        .expect("system C compiler cc required");
    assert!(status.success());
}

fn program(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("huitzil-{name}-{}", std::process::id()))
}
/// The static library that belongs to this test.
fn archive() -> PathBuf {
    let current = std::env::current_exe().unwrap();
    let deps = current.parent().unwrap();
    // Cargo can isolate each compilation unit under build/<package>/<hash>/out.
    if deps.ends_with("out") {
        // A newer archive may belong to another feature set. Match the
        // dependency fingerprint Cargo recorded for this integration test.
        let fingerprint = fs::read_to_string(
            deps.parent()
                .unwrap()
                .join("fingerprint/test-integration-test-smoke.json"),
        )
        .unwrap();
        let hash: u64 = fingerprint
            .split_once(r#","huitzil",false,"#)
            .unwrap()
            .1
            .split_once(']')
            .unwrap()
            .0
            .parse()
            .unwrap();
        let expected = format!("{:016x}", hash.swap_bytes());
        fs::read_dir(deps.ancestors().nth(2).unwrap())
            .unwrap()
            .flatten()
            .filter(|e| {
                fs::read_to_string(e.path().join("fingerprint/lib-huitzil"))
                    .is_ok_and(|s| s == expected)
            })
            .map(|e| e.path().join("out/libhuitzil.a"))
            .find(|p| p.is_file())
            .expect("static library")
    } else {
        deps.join("libhuitzil.a")
    }
}

#[test]
#[cfg_attr(windows, ignore = "builds with cc and libhuitzil.a")]
fn c_demux() {
    let (exe, archive) = (program("smoke"), archive());
    compile(&["tests/smoke.c", "tests/hls_smoke.c"], &archive, &exe);
    let output = Command::new(&exe).output().unwrap();
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success());
    #[cfg(feature = "hls")]
    compare_hls(&output.stdout);
    #[cfg(not(feature = "hls"))]
    assert!(output.stdout.is_empty());
    for path in [
        "../../test-media/open/avc.mkv",
        "../../test-media/open/avc.mp4",
        "../huitzil-container/tests/fixtures/hdr.mp4",
        "../../test-media/open/avc.ts",
        "../../test-media/open/tone.flac",
        "../../test-media/open/styled.mkv",
        "../huitzil-container/tests/fixtures/mkv/mkv_h264_aac.mkv",
    ] {
        let bytes = fs::read(path).unwrap();
        let mut demux = AnyDemuxer::open(
            detect_format(&bytes).unwrap(),
            File(bytes),
            HeapAllocator,
            Limits::default(),
        )
        .unwrap();
        let mut count = 0;
        while demux.read_packet().unwrap().is_some() {
            count += 1;
        }
        assert!(
            Command::new(&exe)
                .args([path, &count.to_string(), "../../test-media/open/hevc.mkv"])
                .status()
                .unwrap()
                .success(),
            "{path}"
        );
    }
    compile(&["examples/packets.c"], &archive, &exe);
    let example = Command::new(&exe)
        .args(["../../test-media/open/avc.mkv", "1"])
        .output()
        .unwrap();
    assert!(example.status.success());
    assert_eq!(example.stdout.split(|b| *b == b'\n').count(), 12);
    fs::remove_file(exe).unwrap();
}

#[test]
#[cfg_attr(windows, ignore = "builds with cc and libhuitzil.a")]
fn c_convert() {
    let (exe, archive) = (program("convert"), archive());
    compile(&["tests/convert_smoke.c"], &archive, &exe);
    assert!(Command::new(&exe).status().unwrap().success());
    fs::remove_file(exe).unwrap();
}

#[test]
#[cfg_attr(windows, ignore = "builds with cc and libhuitzil.a")]
fn c_audio() {
    let (exe, archive) = (program("audio"), archive());
    compile(&["tests/audio_smoke.c"], &archive, &exe);
    assert!(Command::new(&exe).status().unwrap().success());
    #[cfg(feature = "audio")]
    {
        compile(&["examples/sound.c"], &archive, &exe);
        for path in [
            "../../test-media/open/tone.flac",
            "../../test-media/open/tone.opus",
            "../../test-media/open/vorbis.ogg",
            "../../test-media/open/surround.wav",
            "../huitzil-audio/tests/fixtures/mpa/tones.mp4",
        ] {
            compare_sound(path, &Command::new(&exe).arg(path).output().unwrap());
        }
    }
    fs::remove_file(exe).unwrap();
}

/// The C program has to print the same samples as the Rust interface.
#[cfg(feature = "audio")]
fn compare_sound(path: &str, output: &std::process::Output) {
    assert!(output.status.success(), "{path}");
    let bytes = fs::read(path).unwrap();
    let format = detect_format(&bytes).unwrap();
    let mut demux =
        AnyDemuxer::open(format, File(bytes), HeapAllocator, Limits::default()).unwrap();
    let mut decoder = huitzil_audio::AudioDecoder::new(&demux.tracks()[0]).unwrap();
    let (mut samples, mut all) = (Vec::new(), Vec::new());
    while let Some(packet) = demux.read_packet().unwrap() {
        decoder.decode(&packet, &mut samples).unwrap();
        all.extend(samples.iter().flat_map(|s| s.to_ne_bytes()));
    }
    assert!(!all.is_empty() && output.stdout == all, "{path}");
    let format = decoder.format();
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "{}, {} Hz, {} channels\n",
            decoder.codec_name(),
            format.sample_rate,
            format.channels
        )
    );
}

#[test]
fn tiny_srt_seek() {
    let bytes = b"0:00:01,0 --> 0:00:02,0\nBlue kite";
    let mut d = AnyDemuxer::open(
        detect_format(bytes).unwrap(),
        File(bytes.to_vec()),
        HeapAllocator,
        Limits::default(),
    )
    .unwrap();
    let p = d.read_packet().unwrap().unwrap();
    assert_eq!(p.data.as_slice(), b"Blue kite");
    assert_eq!(
        d.seek(1_500_000).unwrap(),
        huitzil_container::SeekOutcome::Done {
            landed_us: 1_500_000
        }
    );
    assert_eq!(d.read_packet().unwrap(), Some(p));
}

// The C host emits native-endian packet fields and payloads for two full
// playbacks and their forward and backward seeks.
#[cfg(feature = "hls")]
fn compare_hls(mut bytes: &[u8]) {
    use huitzil_hls::{
        FetchedPlaylist, HlsDemuxer, SeekOutcome, SegmentFetcher, SegmentRequest,
        load_media_playlist,
    };
    fn fixture(uri: &str) -> Result<Vec<u8>, IoError> {
        Ok(fs::read(format!("../huitzil-hls/tests/fixtures/{uri}"))?)
    }
    struct Local;
    impl SegmentFetcher for Local {
        type Source = File;
        fn open(&mut self, r: &SegmentRequest<'_>) -> Result<File, IoError> {
            assert!(r.byte_range.is_none());
            Ok(File(fixture(r.uri)?))
        }
    }
    fn field(bytes: &mut &[u8]) -> i64 {
        let (value, rest) = bytes.split_first_chunk::<8>().unwrap();
        *bytes = rest;
        i64::from_ne_bytes(*value)
    }
    for uri in ["ts_vod/index.m3u8", "fmp4_vod/index.m3u8"] {
        let limits = Limits::default();
        let loaded = load_media_playlist(uri, &limits, |uri| {
            Ok(FetchedPlaylist {
                bytes: fixture(uri)?,
                effective_uri: None,
            })
        })
        .unwrap();
        let mut d = HlsDemuxer::open(Local, HeapAllocator, limits, loaded.playlist).unwrap();
        for offset in [None, Some(4_100_000), Some(1_500_000)] {
            if let Some(offset) = offset {
                assert_eq!(
                    d.seek(d.start_us() + offset).unwrap(),
                    SeekOutcome::Done {
                        landed_us: field(&mut bytes)
                    }
                );
            }
            while let Some(p) = d.read_packet().unwrap() {
                let index = d.tracks().iter().position(|t| t.id == p.track_id).unwrap();
                assert_eq!(field(&mut bytes), index as i64);
                assert_eq!(field(&mut bytes), p.pts.unwrap_or(i64::MIN));
                assert_eq!(field(&mut bytes), p.dts.unwrap_or(i64::MIN));
                assert_eq!(
                    field(&mut bytes),
                    if p.duration == 0 {
                        i64::MIN
                    } else {
                        p.duration
                    }
                );
                assert_eq!(field(&mut bytes), i64::from(p.keyframe));
                assert_eq!(field(&mut bytes), p.data.len() as i64);
                assert!(bytes.starts_with(p.data.as_slice()));
                bytes = &bytes[p.data.len()..];
            }
        }
    }
    assert!(bytes.is_empty());
}

#[test]
#[cfg_attr(windows, ignore = "builds with cc and libhuitzil.a")]
fn c_subtitles() {
    let exe = program("subtitles");
    compile(&["tests/subtitles_smoke.c"], &archive(), &exe);
    assert!(Command::new(&exe).status().unwrap().success());
    fs::remove_file(exe).unwrap();
}

#[cfg(all(feature = "subtitles", feature = "sup"))]
#[test]
#[cfg_attr(windows, ignore = "builds with cc and libhuitzil.a")]
fn subtitles_example() {
    let exe = program("subtitles-example");
    compile(&["examples/subtitles.c"], &archive(), &exe);
    let sup = exe.with_extension("sup");
    let pam = exe.with_extension("pam");
    let mut data = Vec::new();
    let mut segment = |kind: u8, body: &[u8]| {
        data.extend_from_slice(b"PG");
        data.extend_from_slice(&90_000u32.to_be_bytes());
        data.extend_from_slice(&[0, 0, 0, 0, kind, 0, body.len() as u8]);
        data.extend_from_slice(body);
    };
    // Two pixels on the lower row, half transparent white and opaque black.
    segment(
        0x16,
        &[0, 4, 0, 2, 16, 0, 1, 128, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1],
    );
    segment(0x14, &[0, 0, 1, 235, 128, 128, 128, 2, 16, 128, 128, 255]);
    segment(0x15, &[0, 0, 0, 192, 0, 0, 8, 0, 2, 0, 1, 1, 2, 0, 0]);
    segment(0x80, &[]);
    fs::write(&sup, data).unwrap();
    assert!(
        Command::new(&exe)
            .arg(&sup)
            .args(["0", "1.5", "4", "2"])
            .arg(&pam)
            .status()
            .unwrap()
            .success()
    );
    let mut expected =
        b"P7\nWIDTH 4\nHEIGHT 2\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n".to_vec();
    expected.extend([0; 20]);
    expected.extend([255, 255, 255, 128, 0, 0, 0, 255, 0, 0, 0, 0]);
    assert_eq!(fs::read(&pam).unwrap(), expected);
    let text = Command::new(&exe)
        .args(["../../test-media/open/lines.mkv", "1", "1.8", "4", "2"])
        .arg(&pam)
        .output()
        .unwrap();
    assert!(
        !text.status.success() && String::from_utf8_lossy(&text.stderr).contains("need a renderer")
    );
    for path in [exe, sup, pam] {
        fs::remove_file(path).unwrap();
    }
}

#[cfg(feature = "http")]
#[path = "http/server.rs"]
mod server;

#[test]
#[cfg_attr(windows, ignore = "builds with cc and libhuitzil.a")]
fn c_http() {
    let exe = program("http");
    compile(&["tests/http_smoke.c"], &archive(), &exe);
    let mut cmd = Command::new(&exe);
    #[cfg(feature = "http")]
    let server = server::Server::new(None, |r, out| {
        let data: &[u8] = if r.starts_with("get /file/list.m3u8 ") {
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg.ts\n#EXT-X-ENDLIST\n"
        } else if r.starts_with("get /file/seg.ts ") {
            include_bytes!("../../huitzil-hls/tests/fixtures/ts_vod/seg0.ts")
        } else {
            server::MKV
        };
        server::range(r, data, out)
    });
    #[cfg(feature = "http")]
    cmd.arg(&server.url);
    #[cfg(all(feature = "http", feature = "hls"))]
    cmd.arg(format!("{}/list.m3u8", server.url));
    assert!(cmd.status().unwrap().success());
    #[cfg(feature = "http")]
    {
        compile(&["examples/network.c"], &archive(), &exe);
        #[cfg(feature = "hls")]
        {
            let output = Command::new(&exe)
                .arg(format!("{}/list.m3u8", server.url))
                .output()
                .unwrap();
            assert!(output.status.success());
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(text.contains("requests 2 "));
            eprint!("{text}");
        }
        let output = Command::new(&exe)
            .args(["-H", "X-Session: renewed", &server.url, "0.5"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success());
        assert!(text.contains("first packet after") && text.contains("requests "));
        assert!(!text.contains("renewed") && output.stderr.is_empty());
        eprint!("{text}");
    }
    fs::remove_file(exe).unwrap();
}
