// SPDX-License-Identifier: MPL-2.0
use super::*;

// Shift both timestamps on each PES start, keeping marker and prefix bits.
fn shift_pes(packet: &mut [u8]) {
    if packet[1] & 0x40 == 0 || packet[3] & 0x10 == 0 {
        return;
    }
    let off = if packet[3] & 0x20 != 0 {
        5 + packet[4] as usize
    } else {
        4
    };
    let pes = &mut packet[off..];
    if !pes.starts_with(&[0, 0, 1]) || pes[7] & 0x80 == 0 {
        return;
    }
    let n = if pes[7] & 0x40 == 0 { 5 } else { 10 };
    for ts in pes[9..9 + n].as_chunks_mut::<5>().0 {
        let mut t = u64::from((ts[0] >> 1) & 7) << 30
            | u64::from(ts[1]) << 22
            | u64::from(ts[2] >> 1) << 15
            | u64::from(ts[3]) << 7
            | u64::from(ts[4] >> 1);
        t = (t + (3 << 31) - 3 * 90_000) % (1 << 33);
        ts[0] = (ts[0] & 0xf1) | ((t >> 29) as u8 & 14);
        ts[1] = (t >> 22) as u8;
        ts[2] = ((t >> 14) as u8 & 0xfe) | 1;
        ts[3] = (t >> 7) as u8;
        ts[4] = (t << 1) as u8 | 1;
    }
}

#[test]
fn live_seek_over_wrap() {
    let s = Server::new("mpegts");
    let mut bytes = s.0.borrow().bytes.to_vec();
    for packet in bytes.as_chunks_mut::<188>().0 {
        shift_pes(packet);
    }
    s.0.borrow_mut().bytes = Box::leak(bytes.into_boxed_slice());
    let mut d = s.open_reader(Some(0));
    let start = d.start_us();
    assert!(start > 71_000_000_000);
    for offset in [3_000_000, 0, 2_000_000] {
        let target = start + offset;
        assert_eq!(
            d.seek(target).unwrap(),
            SeekOutcome::Done { landed_us: target }
        );
        let pkt = d.read_packet().unwrap().unwrap();
        assert_eq!(pkt.pts.unwrap(), (3_i64 << 31) - 144_000 + offset * 9 / 100);
    }
}
