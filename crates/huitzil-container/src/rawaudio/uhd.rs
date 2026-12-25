// SPDX-License-Identifier: MPL-2.0
//! ETSI TS 103 491 §§5.2.3.1 and 6.4. Only walk the FTOC through chunk navigation.
use super::*;
const SMALL: [usize; 4] = [2, 4, 6, 8];
fn field(r: &mut BitReader<'_>, widths: [usize; 4]) -> Option<usize> {
    let mut base = 0usize;
    for (i, w) in widths.into_iter().enumerate() {
        if i == 3 || !r.flag()? {
            return base.checked_add(if w == 0 { 0 } else { r.read_bits(w)? as usize });
        }
        base += 1usize << w;
    }
    None
}
#[derive(Clone, Default)]
pub(super) struct State {
    full: bool,
    lists: usize,
    active: Vec<usize>,
}
pub(super) fn parse(d: &[u8], prev: Option<&Frame>) -> Option<Result<Frame, More>> {
    let sync = d[0] == 0x40;
    let mut r = BitReader::new(&d[4..]);
    let header = field(&mut r, [5, 8, 10, 12])? + 1;
    if header > d.len() {
        return Some(Err(More(header)));
    }
    let end = header.checked_sub(if sync || !prev?.uhd.as_ref()?.full {
        2
    } else {
        0
    })?;
    let mut r = BitReader::new(d.get(4..end)?);
    field(&mut r, [5, 8, 10, 12])?;
    let (mut state, rate, samples) = if sync {
        let full = r.flag()?;
        if !full {
            let short = r.flag()?;
            r.skip(if short { 6 } else { 12 })?
        }
        let base = *[512, 480, 384].get(r.read_bits(2)? as usize)?;
        let periods = base * (r.read_bits(3)? + 1);
        let clock = *[32000, 44100, 48000].get(r.read_bits(2)? as usize)?;
        if r.flag()? {
            r.skip(36)?
        }
        let factor = 1 << r.read_bits(2)?;
        let mut lists = 0;
        if !full {
            r.skip(2)?;
            for i in 0..=field(&mut r, [0, 2, 4, 5])? {
                if r.flag()? {
                    let mut n = 0;
                    for _ in 0..i {
                        n += usize::from(r.flag()?);
                    }
                    let mut explicit = 0;
                    for _ in 0..n {
                        explicit += usize::from(r.flag()?);
                    }
                    lists += explicit;
                    for _ in 0..explicit {
                        field(&mut r, [4, 8, 16, 32])?;
                    }
                }
            }
        }
        (
            State {
                full,
                lists,
                active: vec![],
            },
            clock * factor,
            u64::from(periods * factor),
        )
    } else {
        let p = prev?;
        let state = p.uhd.clone()?;
        for _ in 0..state.lists {
            if r.flag()? {
                field(&mut r, [4, 8, 16, 32])?;
            }
        }
        (state, p.rate, p.samples)
    };
    let mut len = header;
    let metadata = if state.full {
        usize::from(sync)
    } else {
        field(&mut r, SMALL)?
    };
    for _ in 0..metadata {
        len += field(&mut r, [6, 9, 12, 15])?;
        if !state.full {
            r.skip(1)?
        }
    }
    let audio = if state.full { 1 } else { field(&mut r, SMALL)? };
    let mut active = vec![];
    for _ in 0..audio {
        let index = if state.full { 0 } else { field(&mut r, SMALL)? };
        let present = if sync || (!state.full && r.flag()?) {
            field(&mut r, SMALL)? != 0
        } else {
            state.active.contains(&index)
        };
        if present {
            active.push(index);
            len += field(&mut r, [9, 11, 13, 16])?;
        }
    }
    state.active = active;
    Some(Ok(Frame {
        len,
        rate,
        samples,
        codec: CodecId::Dts,
        channels: 0,
        key: sync,
        uhd: Some(state),
        extension: false,
        hd: true,
        substreams: 0,
    }))
}
