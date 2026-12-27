// SPDX-License-Identifier: MPL-2.0
use std::{fs, path::Path, process::Command};

// ffmpeg -f lavfi -i 'aevalsrc=0.5*sin(440*2*PI*t)|0.4*sin(673*2*PI*t):s=RATE'
// -t 0.42 -c:a ENCODER -b:a BITRATE tones.EXT
// mp4: 32000 mp2 128k, mkv: 48000 libmp3lame 128k, ts: 48000 mp2 192k.
// Store the length, sum of squares and 384 sample pairs from ffmpeg -c:a mpNfloat
// -i FILE -f f32le -. MP4 uses -flags2 +skip_manual so the reference includes
// all 481 samples before timestamp zero. TS carries the tones.mp2 stream.
#[test]
fn mpeg_containers() {
    let dir = Path::new("../huitzil-audio/tests/fixtures/mpa");
    let path = std::env::temp_dir().join(format!("mpeg-audio-{}.wav", std::process::id()));
    for (ext, reference, limit) in [
        ("mp4", "mp4", 3.3e-5),
        ("mkv", "mkv", 1e-5),
        ("ts", "mp2", 3.3e-5),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_huitzil-probe"))
            .arg("--decode")
            .arg(&path)
            .arg(dir.join(format!("tones.{ext}")))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let wav = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let expected = fs::read(dir.join(format!("tones.{reference}.ref"))).unwrap();
        let samples = &wav[80..];
        let count = u32::from_le_bytes(expected[..4].try_into().unwrap()) as usize;
        assert_eq!(samples.len(), count * 4);
        let energy = samples
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&v| f64::from(f32::from_le_bytes(v)).powi(2))
            .sum::<f64>();
        let target = f64::from_le_bytes(expected[4..12].try_into().unwrap());
        assert!((energy - target).abs() < target * 1e-5);
        for (i, &v) in expected[12..].as_chunks::<4>().0.iter().enumerate() {
            let index = (i / 2) * (count / 2) / 384 * 2 + i % 2;
            let actual = f32::from_le_bytes(samples[index * 4..index * 4 + 4].try_into().unwrap());
            assert!(
                (actual - f32::from_le_bytes(v)).abs() <= limit,
                "{ext} sample {index}"
            );
        }
    }
}
