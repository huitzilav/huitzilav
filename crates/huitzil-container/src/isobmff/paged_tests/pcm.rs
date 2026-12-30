// SPDX-License-Identifier: MPL-2.0
use super::*;

/// A film with one picture before each chunk of PCM. Bytes count up, so
/// that a packet shows where it came from.
struct Film {
    /// Sound samples in each chunk.
    chunks: Vec<u32>,
    /// Runs of sound samples with the same duration.
    times: Vec<(u32, u32)>,
    channels: u16,
    offsets: Option<Vec<u32>>,
}

const PICTURE: u32 = 10;

fn film(chunks: Vec<u32>) -> Film {
    Film {
        times: vec![(chunks.iter().sum(), 1)],
        chunks,
        channels: 2,
        offsets: None,
    }
}

/// One sound packet: place, time and sizes.
#[derive(Debug, PartialEq, Clone, Copy)]
struct Part {
    pos: u64,
    time: i64,
    duration: i64,
    len: usize,
}

impl Film {
    fn size(&self) -> u32 {
        u32::from(self.channels) * 2
    }
    fn build(&self) -> (Vec<u8>, usize) {
        let n = self.chunks.len() as u32;
        let header = |base: u32| {
            let mut entry = vec![0u8; 28];
            entry[17] = self.channels as u8;
            entry[19] = 16;
            entry[24..26].copy_from_slice(&48_000u16.to_be_bytes());
            let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
            stsd.extend(atom(b"sowt", &entry));
            let mut pictures = vec![0, n];
            let mut sounds = vec![0, n];
            let mut map = vec![0, 0];
            let mut pos = base;
            for (i, &count) in self.chunks.iter().enumerate() {
                pictures.push(pos);
                pos += PICTURE;
                sounds.push(pos);
                pos += count * self.size();
                if i == 0 || self.chunks[i - 1] != count {
                    map.extend([i as u32 + 1, count, 1]);
                    map[1] += 1;
                }
            }
            let total = self.chunks.iter().sum();
            let mut times = vec![0, self.times.len() as u32];
            times.extend(self.times.iter().flat_map(|&(n, d)| [n, d]));
            let mut sound = atom(b"stsd", &stsd);
            sound.extend(words(b"stts", &times));
            sound.extend(words(b"stsc", &map));
            sound.extend(words(b"stsz", &[0, self.size(), total]));
            sound.extend(words(b"stco", &sounds));
            if let Some(offsets) = &self.offsets {
                let mut list = vec![0, offsets.len() as u32 / 2];
                list.extend(offsets);
                sound.extend(words(b"ctts", &list));
            }
            let mut picture = words(b"stts", &[0, 1, n, 1000]);
            picture.extend(words(b"stsc", &[0, 1, 1, 1, 1]));
            picture.extend(words(b"stsz", &[0, PICTURE, n]));
            picture.extend(words(b"stco", &pictures));
            let mut moov = track(1, picture);
            let mut hdlr = vec![0; 8];
            hdlr.extend(b"soun");
            let mut mdia = words(b"mdhd", &[0, 0, 0, 48_000, 0, 0]);
            mdia.extend(atom(b"hdlr", &hdlr));
            mdia.extend(atom(b"minf", &atom(b"stbl", &sound)));
            let mut trak = words(b"tkhd", &[3, 0, 0, 2]);
            trak.extend(atom(b"mdia", &mdia));
            moov.extend(atom(b"trak", &trak));
            (atom(b"moov", &moov), pos - base)
        };
        let (head, len) = header(0);
        let base = head.len() + 8;
        let mut data = header(base as u32).0;
        let media = (0..len).map(|i| (i ^ (i >> 8)) as u8).collect::<Vec<_>>();
        data.extend(atom(b"mdat", &media));
        (data, base)
    }
    /// What should come out from sound sample `first` on.
    fn expected(&self, base: usize, first: u32, most: u32) -> Vec<Part> {
        let mut out: Vec<Part> = Vec::new();
        let mut deltas = self.times.iter().flat_map(|&(n, d)| (0..n).map(move |_| d));
        let (mut pos, mut time, mut index) = (base as u64, 0, 0);
        let mut last = None;
        for (chunk, &count) in self.chunks.iter().enumerate() {
            pos += u64::from(PICTURE);
            for _ in 0..count {
                let delta = deltas.next().unwrap();
                if index >= first {
                    let size = self.size() as usize;
                    match out.last_mut() {
                        Some(p)
                            if last == Some((chunk, delta)) && p.len + size <= most as usize =>
                        {
                            p.len += size;
                            p.duration += i64::from(delta);
                        }
                        _ => out.push(Part {
                            pos,
                            time,
                            duration: i64::from(delta),
                            len: size,
                        }),
                    }
                    last = Some((chunk, delta));
                }
                pos += u64::from(self.size());
                time += i64::from(delta);
                index += 1;
            }
        }
        out
    }
}

fn sound(d: &mut Mp4Demuxer<Input<'_>, HeapAllocator>, data: &[u8]) -> Vec<Part> {
    let mut out = vec![];
    while let Some(p) = d.read_packet().unwrap() {
        let bytes = p.data.as_slice();
        assert_eq!(bytes, &data[p.pos as usize..][..bytes.len()]);
        if p.track_id == 2 {
            assert_eq!((p.pts, p.keyframe), (p.dts, true));
            out.push(Part {
                pos: p.pos,
                time: p.pts.unwrap(),
                duration: p.duration,
                len: bytes.len(),
            });
        }
    }
    out
}

#[test]
fn samples_of_a_chunk_form_packets() {
    let mut film = film(vec![2500, 2500, 1700, 1, 1024, 3000, 3000]);
    let (data, base) = film.build();
    let parts = sound(&mut open(&data, false), &data);
    assert_eq!(parts, film.expected(base, 0, 4096));
    let counts = parts.iter().map(|p| p.len / 4).collect::<Vec<_>>();
    assert_eq!(
        counts,
        [
            1024, 1024, 452, 1024, 1024, 452, 1024, 676, 1, 1024, 1024, 1024, 952, 1024, 1024, 952
        ]
    );
    // A change of the duration ends a packet, and so does the size limit.
    film.times = vec![(100, 1), (3000, 2), (10_625, 1)];
    let (data, base) = film.build();
    let parts = sound(&mut open(&data, false), &data);
    assert_eq!(parts, film.expected(base, 0, 4096));
    let limits = Limits {
        max_packet_size: 401,
        ..Default::default()
    };
    let mut d = try_hint(Input::new(&data), None, limits).unwrap();
    assert_eq!(sound(&mut d, &data), film.expected(base, 0, 400));
    // Many channels stop at 64 KiB.
    film.channels = 100;
    let (data, base) = film.build();
    let parts = sound(&mut open(&data, false), &data);
    assert_eq!(parts, film.expected(base, 0, 65_536));
    // Offsets keep the samples apart.
    film.channels = 2;
    film.offsets = Some(vec![13_725, 0]);
    let (data, base) = film.build();
    let parts = sound(&mut open(&data, false), &data);
    assert_eq!(parts, film.expected(base, 0, 4));
}

#[test]
fn skips_land_on_the_exact_sample() {
    let film = film(vec![48_000; 6]);
    let (data, base) = film.build();
    let mut d = open(&data, false);
    for ms in [2_000, 1_000, 5_000, 0, 3_000] {
        let outcome = d.seek(ms * 1000).unwrap();
        assert_eq!(
            outcome,
            SeekOutcome::Done {
                landed_us: ms * 1000
            }
        );
        let first = ms as u32 * 48;
        assert_eq!(sound(&mut d, &data), film.expected(base, first, 4096));
    }
    // The picture at 1 s lies in the middle of the second chunk.
    let film = self::film(vec![30_000; 9]);
    let (data, base) = film.build();
    let mut d = open(&data, false);
    d.seek(1_000_000).unwrap();
    assert_eq!(sound(&mut d, &data), film.expected(base, 48_000, 4096));
}

#[test]
fn index_read_in_parts() {
    let mut seed = 7u32;
    let mut random = |n: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) % n + 1
    };
    for _ in 0..4 {
        let chunks = (0..2000)
            .map(|_| {
                if random(16) == 1 {
                    random(2200)
                } else {
                    random(40)
                }
            })
            .collect::<Vec<_>>();
        let film = film(chunks);
        let (data, base) = film.build();
        let mut paged = open(&data, true);
        assert!(
            paged.track_states[&2].runs.pending(),
            "nothing left to load"
        );
        assert_eq!(sound(&mut paged, &data), film.expected(base, 0, 4096));
        compare(&data);
    }
}

#[test]
fn samples_of_a_fragment_form_packets() {
    let mut entry = vec![0u8; 28];
    entry[17] = 2;
    entry[19] = 16;
    let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stsd.extend(atom(b"twos", &entry));
    let mut tables = atom(b"stsd", &stsd);
    for kind in [b"stts", b"stsc", b"stco"] {
        tables.extend(words(kind, &[0, 0]));
    }
    tables.extend(words(b"stsz", &[0, 0, 0]));
    let mut hdlr = vec![0; 8];
    hdlr.extend(b"soun");
    let mut mdia = words(b"mdhd", &[0, 0, 0, 48_000, 0, 0]);
    mdia.extend(atom(b"hdlr", &hdlr));
    mdia.extend(atom(b"minf", &atom(b"stbl", &tables)));
    let mut trak = words(b"tkhd", &[3, 0, 0, 2]);
    trak.extend(atom(b"mdia", &mdia));
    let mut moov = atom(b"trak", &trak);
    moov.extend(atom(b"mvex", &words(b"trex", &[0, 2, 1, 1, 4, 0])));
    let mut data = atom(b"moov", &moov);
    let mut expected = vec![];
    let mut time = 0u32;
    // The second run of a fragment starts `gap` bytes after the first one.
    for (first, second, gap) in [(3000u32, 500u32, 0u32), (1024, 1, 0), (1500, 1500, 8)] {
        let moof = |base: u32| {
            let mut traf = words(b"tfhd", &[0x02_0000, 2]);
            traf.extend(words(b"tfdt", &[0, time]));
            traf.extend(words(b"trun", &[1, first, base]));
            traf.extend(words(b"trun", &[1, second, base + first * 4 + gap]));
            let mut moof = words(b"mfhd", &[0, 1]);
            moof.extend(atom(b"traf", &traf));
            atom(b"moof", &moof)
        };
        let head = moof(0).len() as u32 + 8;
        let start = data.len() as u32 + head;
        data.extend(moof(head));
        let runs = if gap == 0 {
            vec![(0, first + second)]
        } else {
            vec![(0, first), (first, second)]
        };
        for (i, (skipped, count)) in runs.into_iter().enumerate() {
            for at in (0..count).step_by(1024) {
                let n = (count - at).min(1024);
                expected.push(Part {
                    pos: u64::from(start + (skipped + at) * 4 + i as u32 * gap),
                    time: i64::from(time + skipped + at),
                    duration: i64::from(n),
                    len: n as usize * 4,
                });
            }
        }
        time += first + second;
        let len = (first + second) * 4 + gap;
        data.extend(atom(
            b"mdat",
            &(0..len).map(|i| i as u8).collect::<Vec<_>>(),
        ));
    }
    let parts = sound(&mut open(&data, false), &data);
    assert_eq!(parts, expected);
    let mut input = Input::new(&data);
    input.forward = true;
    let mut d = try_hint(input, None, Limits::default()).unwrap();
    assert_eq!(sound(&mut d, &data), expected);
}
