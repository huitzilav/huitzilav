// SPDX-License-Identifier: MPL-2.0
//! Writes Vorbis headers and packets by hand (Vorbis I §2 to §8) and puts them into Ogg pages (RFC 3533).
#![allow(dead_code)] // Each test program uses a part of it.

#[derive(Default, Clone)]
pub struct BitWriter {
    pub bytes: Vec<u8>,
    free: u32,
}
impl BitWriter {
    pub fn put(&mut self, value: u32, bits: u32) -> &mut Self {
        for i in 0..bits {
            if self.free == 0 {
                self.bytes.push(0);
                self.free = 8;
            }
            *self.bytes.last_mut().unwrap() |= ((value >> i & 1) as u8) << (8 - self.free);
            self.free -= 1;
        }
        self
    }
    pub fn put_all(&mut self, fields: &[(u32, u32)]) -> &mut Self {
        for &(value, bits) in fields {
            self.put(value, bits);
        }
        self
    }
}

pub fn ilog(x: u32) -> u32 {
    32 - x.leading_zeros()
}

/// `mantissa · 2^exponent` as in §9.2.2.
pub fn float(mantissa: i32, exponent: i32) -> u32 {
    u32::from(mantissa < 0) << 31 | ((exponent + 788) as u32) << 21 | mantissa.unsigned_abs()
}

#[derive(Clone)]
pub enum Lengths {
    /// 0 for an entry that isn't used, which makes the list sparse.
    Each(Vec<u32>),
    /// Length and count, and the first length has to be there even if its count is 0.
    Ordered(Vec<(u32, u32)>),
}

#[derive(Clone)]
pub struct Lookup {
    pub kind: u32,
    pub minimum: u32,
    pub delta: u32,
    pub bits: u32,
    pub sequence: bool,
    pub values: Vec<u32>,
}

#[derive(Clone)]
pub struct Book {
    pub dimensions: u32,
    pub lengths: Lengths,
    pub lookup: Option<Lookup>,
}
impl Book {
    pub fn scalar(dimensions: u32, lengths: &[u32]) -> Self {
        Self {
            dimensions,
            lengths: Lengths::Each(lengths.to_vec()),
            lookup: None,
        }
    }
    pub fn write(&self, w: &mut BitWriter) {
        w.put_all(&[(0x564342, 24), (self.dimensions, 16)]);
        match &self.lengths {
            Lengths::Each(list) => {
                let sparse = list.contains(&0);
                w.put_all(&[(list.len() as u32, 24), (0, 1), (sparse.into(), 1)]);
                for &len in list {
                    if sparse {
                        w.put((len > 0).into(), 1);
                    }
                    if len > 0 {
                        w.put(len - 1, 5);
                    }
                }
            }
            Lengths::Ordered(runs) => {
                let mut left: u32 = runs.iter().map(|r| r.1).sum();
                w.put_all(&[(left, 24), (1, 1), (runs[0].0 - 1, 5)]);
                for &(_, count) in runs {
                    w.put(count, ilog(left));
                    left -= count;
                }
            }
        }
        let Some(l) = &self.lookup else {
            w.put(0, 4);
            return;
        };
        w.put_all(&[(l.kind, 4), (l.minimum, 32), (l.delta, 32)]);
        w.put_all(&[(l.bits - 1, 4), (l.sequence.into(), 1)]);
        for &v in &l.values {
            w.put(v, l.bits);
        }
    }
}

/// The setup header as lists of fields, which tests can change one by one.
#[derive(Clone)]
pub struct Stream {
    pub channels: u32,
    pub rate: u32,
    pub block_bits: (u32, u32),
    pub books: Vec<Book>,
    pub floors: Vec<Vec<(u32, u32)>>,
    pub residues: Vec<Vec<(u32, u32)>>,
    pub mappings: Vec<Vec<(u32, u32)>>,
    /// Long block, mapping.
    pub modes: Vec<(bool, u32)>,
}
impl Stream {
    pub fn headers(&self) -> [Vec<u8>; 3] {
        let start = |kind: u32| {
            let mut w = BitWriter::default();
            w.put(kind, 8);
            b"vorbis".iter().for_each(|&b| {
                w.put(b.into(), 8);
            });
            w
        };
        let mut id = start(1);
        id.put_all(&[(0, 32), (self.channels, 8), (self.rate, 32)]);
        id.put_all(&[(0, 32), (0, 32), (0, 32)]);
        id.put_all(&[(self.block_bits.0, 4), (self.block_bits.1, 4), (1, 1)]);
        let mut comment = start(3);
        comment.put_all(&[(0, 32), (0, 32), (1, 1)]);
        let mut w = start(5);
        w.put(self.books.len() as u32 - 1, 8);
        self.books.iter().for_each(|b| b.write(&mut w));
        w.put_all(&[(0, 6), (0, 16)]);
        for list in [&self.floors, &self.residues, &self.mappings] {
            w.put(list.len() as u32 - 1, 6);
            list.iter().for_each(|fields| {
                w.put_all(fields);
            });
        }
        w.put(self.modes.len() as u32 - 1, 6);
        for &(long, mapping) in &self.modes {
            w.put_all(&[(long.into(), 1), (0, 16), (0, 16), (mapping, 8)]);
        }
        w.put(1, 1);
        [id.bytes, comment.bytes, w.bytes]
    }
    pub fn extradata(&self) -> Vec<u8> {
        lace(&self.headers())
    }
    /// The start of a packet, up to the first floor.
    pub fn packet(&self, mode: u32, before_long: bool, after_long: bool) -> BitWriter {
        let mut w = BitWriter::default();
        w.put_all(&[(0, 1), (mode, ilog(self.modes.len() as u32 - 1))]);
        if self.modes[mode as usize].0 {
            w.put_all(&[(before_long.into(), 1), (after_long.into(), 1)]);
        }
        w
    }
}

pub fn lace(headers: &[Vec<u8>; 3]) -> Vec<u8> {
    let mut out = vec![2];
    for h in &headers[..2] {
        out.extend(std::iter::repeat_n(255, h.len() / 255));
        out.push((h.len() % 255) as u8);
    }
    out.extend(headers.concat());
    out
}

pub struct Random(pub u32);
impl Random {
    pub fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

fn page(out: &mut Vec<u8>, flags: u8, granule: u64, number: u32, packets: &[&[u8]]) {
    let start = out.len();
    out.extend(b"OggS\0");
    out.push(flags);
    out.extend(granule.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(number.to_le_bytes());
    out.extend([0; 4]);
    let mut sizes = vec![];
    for p in packets {
        sizes.extend(std::iter::repeat_n(255, p.len() / 255));
        sizes.push((p.len() % 255) as u8);
    }
    out.push(sizes.len() as u8);
    out.extend(&sizes);
    packets.iter().for_each(|p| out.extend(*p));
    let mut crc = 0u32;
    for &b in &out[start..] {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = crc << 1 ^ if crc >> 31 == 1 { 0x04c1_1db7 } else { 0 };
        }
    }
    out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
}

/// `packets` with the number of samples that are complete after each.
pub fn ogg(headers: &[Vec<u8>; 3], packets: &[(Vec<u8>, u64)]) -> Vec<u8> {
    let mut out = vec![];
    page(&mut out, 2, 0, 0, &[&headers[0]]);
    page(&mut out, 0, 0, 1, &[&headers[1], &headers[2]]);
    for (i, (packet, granule)) in packets.iter().enumerate() {
        let flags = if i + 1 == packets.len() { 4 } else { 0 };
        page(&mut out, flags, *granule, i as u32 + 2, &[packet]);
    }
    out
}

/// Mono, floor 0 with an odd and an even order, residue 0, sparse book, single-entry book, sequence values.
pub fn floor_zero() -> Stream {
    let lookup = |kind, minimum, delta, bits, sequence, values: &[u32]| {
        Some(Lookup {
            kind,
            minimum,
            delta,
            bits,
            sequence,
            values: values.to_vec(),
        })
    };
    let mut sixteen = vec![4; 17];
    sixteen[5] = 0;
    Stream {
        channels: 1,
        rate: 44100,
        block_bits: (7, 10),
        books: vec![
            Book::scalar(2, &[1, 2, 3, 3]),
            Book {
                dimensions: 3,
                lengths: Lengths::Each(vec![3; 8]),
                lookup: lookup(1, float(1, -2), float(1, -4), 1, true, &[0, 1]),
            },
            Book {
                dimensions: 4,
                lengths: Lengths::Each(sixteen),
                lookup: lookup(1, float(-1, 0), float(1, 0), 2, false, &[0, 2]),
            },
            Book {
                dimensions: 1,
                lengths: Lengths::Each(vec![0, 0, 1]),
                lookup: lookup(1, float(1, -2), float(1, -2), 3, false, &[7, 7, 1]),
            },
        ],
        // Order, rate, size of the Bark map, bits and offset of the amplitude, number of books and the book.
        floors: [9, 8]
            .map(|order| {
                vec![
                    (0, 16),
                    (order, 8),
                    (44100, 16),
                    (200, 16),
                    (6, 6),
                    (30, 8),
                    (0, 4),
                    (1, 8),
                ]
            })
            .to_vec(),
        // Begin, end, partition size, number of classes, class book, cascades, books.
        residues: vec![vec![
            (0, 16),
            (4, 24),
            (500, 24),
            (15, 24),
            (1, 6),
            (0, 8),
            (0b001, 3),
            (0, 1),
            (0b011, 3),
            (1, 1),
            (0b00010, 5),
            (2, 8),
            (3, 8),
            (2, 8),
            (2, 8),
        ]],
        mappings: [0, 1]
            .map(|floor| vec![(0, 16), (0, 1), (0, 1), (0, 2), (0, 8), (floor, 8), (0, 8)])
            .to_vec(),
        modes: vec![(false, 0), (true, 0), (false, 1), (true, 1)],
    }
}

/// Three channels in two submaps, a coupled pair, floor 1 with subclasses, residue 1 and 2, ordered books, long codewords.
pub fn two_submaps() -> Stream {
    let chain = |last: u32| (1..last).map(|l| (l, 1)).chain([(last, 2)]).collect();
    let values = |n: u32| (0..n).map(|v| v * 37 % 61).collect();
    Stream {
        channels: 3,
        rate: 32000,
        block_bits: (6, 11),
        books: vec![
            Book::scalar(1, &[2, 2, 2, 2]),
            Book {
                dimensions: 1,
                lengths: Lengths::Ordered(chain(17)),
                lookup: None,
            },
            Book {
                dimensions: 2,
                lengths: Lengths::Ordered(chain(19)),
                lookup: Some(Lookup {
                    kind: 2,
                    minimum: float(-15, -3),
                    delta: float(1, -4),
                    bits: 6,
                    sequence: false,
                    values: values(40),
                }),
            },
            Book {
                dimensions: 5,
                lengths: Lengths::Ordered(vec![(2, 1), (3, 0), (4, 12)]),
                lookup: Some(Lookup {
                    kind: 2,
                    minimum: float(-15, -3),
                    delta: float(1, -4),
                    bits: 6,
                    sequence: true,
                    values: values(65),
                }),
            },
            Book::scalar(3, &[1, 0]),
        ],
        // Partitions and their classes, dimensions, subclasses, master book, books + 1, multiplier, range, positions.
        floors: vec![vec![
            (1, 16),
            (3, 5),
            (0, 4),
            (1, 4),
            (0, 4),
            (1, 3),
            (1, 2),
            (0, 8),
            (0, 8),
            (2, 8),
            (2, 3),
            (0, 2),
            (2, 8),
            (1, 2),
            (10, 4),
            (100, 10),
            (20, 10),
            (300, 10),
            (301, 10),
            (900, 10),
            (7, 10),
            (513, 10),
        ]],
        residues: vec![
            vec![
                (1, 16),
                (0, 24),
                (2000, 24),
                (19, 24),
                (3, 6),
                (0, 8),
                (0, 3),
                (0, 1),
                (1, 3),
                (0, 1),
                (2, 3),
                (0, 1),
                (3, 3),
                (0, 1),
                (2, 8),
                (3, 8),
                (3, 8),
                (2, 8),
            ],
            vec![
                (2, 16),
                (10, 24),
                (700, 24),
                (9, 24),
                (0, 6),
                (4, 8),
                (1, 3),
                (0, 1),
                (3, 8),
            ],
        ],
        mappings: vec![vec![
            (0, 16),
            (1, 1),
            (1, 4),
            (1, 1),
            (0, 8),
            (2, 2),
            (0, 2),
            (0, 2),
            (0, 4),
            (1, 4),
            (0, 4),
            (0, 8),
            (0, 8),
            (0, 8),
            (0, 8),
            (0, 8),
            (1, 8),
        ]],
        modes: vec![(false, 0), (true, 0)],
    }
}

/// Four channels in one residue of type 2, coupled in a chain, with a book too large for a table.
pub fn large_book() -> Stream {
    Stream {
        channels: 4,
        rate: 48000,
        block_bits: (8, 8),
        books: vec![
            Book::scalar(1, &[1]),
            Book {
                dimensions: 6,
                lengths: Lengths::Ordered(vec![(18, 1 << 18)]),
                lookup: Some(Lookup {
                    kind: 1,
                    minimum: float(-7, -2),
                    delta: float(1, -1),
                    bits: 3,
                    sequence: false,
                    values: vec![3, 0, 7, 4, 1, 5, 2, 6],
                }),
            },
        ],
        // The book of the only class of this floor isn't used, so all inner points lie on the line.
        floors: vec![vec![
            (1, 16),
            (1, 5),
            (0, 4),
            (0, 3),
            (0, 2),
            (0, 8),
            (3, 2),
            (7, 4),
            (64, 7),
        ]],
        residues: vec![vec![
            (2, 16),
            (0, 24),
            (4000, 24),
            (23, 24),
            (0, 6),
            (0, 8),
            (4, 3),
            (0, 1),
            (1, 8),
        ]],
        mappings: vec![vec![
            (0, 16),
            (0, 1),
            (1, 1),
            (2, 8),
            (0, 2),
            (1, 2),
            (3, 2),
            (2, 2),
            (2, 2),
            (0, 2),
            (0, 2),
            (0, 8),
            (0, 8),
            (0, 8),
        ]],
        modes: vec![(false, 0)],
    }
}

/// An Ogg file with `count` packets of random contents. Every bit sequence is a valid packet after the first few fields.
pub fn random_file(stream: &Stream, count: usize, seed: u32, floor_zero: bool) -> Vec<u8> {
    let mut random = Random(seed);
    let modes: Vec<u32> = (0..=count)
        .map(|_| random.next() % stream.modes.len() as u32)
        .collect();
    let long = |i: usize| stream.modes[modes[i] as usize].0;
    let quarter = |i: usize| {
        1u64 << (if long(i) {
            stream.block_bits.1
        } else {
            stream.block_bits.0
        } - 2)
    };
    let mut granule = 0;
    let mut packets = vec![];
    for (i, &mode) in modes[..count].iter().enumerate() {
        let mut w = stream.packet(mode, i == 0 || long(i - 1), long(i + 1));
        if floor_zero {
            // Amplitude and book number.
            w.put_all(&[(random.next() % 16, 6), (0, 1)]);
        } else {
            // The first channel is in use.
            w.put(1, 1);
        }
        // Most packets end early, every fourth one doesn't. With residue 0 none does, because the reference library then
        // drops the whole partition (VOR-D10).
        let least = if i % 4 == 3 || floor_zero { 400 } else { 10 };
        for _ in 0..least + random.next() % if long(i) { 260 } else { 60 } {
            w.put(random.next() >> 7, 8);
        }
        if i > 0 {
            granule += quarter(i - 1) + quarter(i);
        }
        packets.push((w.bytes, granule));
    }
    ogg(&stream.headers(), &packets)
}
