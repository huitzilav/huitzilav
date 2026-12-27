// SPDX-License-Identifier: MPL-2.0
use super::*;

/// Times and checksums of the pictures from `target` on, and how many packets were left out.
fn pictures(file: &str, target: Option<f64>) -> (Vec<(f64, u64)>, usize) {
    let o = Options {
        input: file.into(),
        ..Default::default()
    };
    let mut input = crate::input::open(&o, huitzil_transport_http::Interrupter::new()).unwrap();
    let track = input.tracks()[0].clone();
    let mut decoder = Decoder::new(track.clone()).unwrap();
    let (mut found, mut left_out) = (vec![], 0);
    loop {
        let packet = input.packet().unwrap();
        if let (Some(p), Some(target)) = (&packet, target)
            && unneeded(&track, p, target)
        {
            left_out += 1;
            continue;
        }
        decoder
            .decode(packet.as_ref(), |f, d| {
                if target.is_none_or(|t| f.time + 0.000_001 >= t) {
                    found.push((f.time, f.picture.checksum(d, &f.size)?));
                }
                Ok(())
            })
            .unwrap();
        if packet.is_none() {
            return (found, left_out);
        }
    }
}

#[test]
fn unneeded_pictures_change_nothing() {
    if Display::open().is_none() {
        eprintln!("Skipping picture test because VA-API is unavailable");
        return;
    }
    for name in ["avc", "hevc", "main10"] {
        let file = format!("tests/fixtures/{name}.mkv");
        let all = pictures(&file, None).0;
        assert_eq!(all.len(), 12, "{name}");
        for (i, (target, _)) in all.iter().enumerate() {
            let (rest, left_out) = pictures(&file, Some(*target));
            assert_eq!(rest, all[i..], "{name} from {target}");
            assert!(i < 5 || left_out > 0, "{name} from {target}");
        }
    }
}
