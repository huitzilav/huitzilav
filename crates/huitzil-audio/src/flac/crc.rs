// SPDX-License-Identifier: MPL-2.0
// AUD-D05. RFC 9639 §§9.1.8 and 9.3.
pub fn header(bytes: &[u8]) -> u8 {
    let mut c = 0;
    for b in bytes {
        c ^= b;
        for _ in 0..8 {
            c = (c << 1) ^ if c >= 128 { 7 } else { 0 }
        }
    }
    c
}
static TABLE: [[u16; 256]; 16] = {
    let mut t = [[0; 256]; 16];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut j = 0;
        while j < 128 {
            c = (c << 1) ^ if c >= 32768 { 0x8005 } else { 0 };
            t[j / 8][i] = c;
            j += 1;
        }
        i += 1;
    }
    t
};
pub fn frame(bytes: &[u8]) -> u16 {
    let mut c = 0u16;
    let (blocks, tail) = bytes.as_chunks::<16>();
    for block in blocks {
        let mut x = *block;
        x[0] ^= (c >> 8) as u8;
        x[1] ^= c as u8;
        c = 0;
        for i in 0..16 {
            c ^= TABLE[15 - i][x[i] as usize]
        }
    }
    for b in tail {
        c = (c << 8) ^ TABLE[0][((c >> 8) as u8 ^ b) as usize]
    }
    c
}
