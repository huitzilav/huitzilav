// SPDX-License-Identifier: MPL-2.0
use crate::{AudioFormat, Settings, samples::finite};
use std::{f64::consts::FRAC_1_SQRT_2 as HALF_POWER, ops::Range};

/// How many samples of a channel are worked on at once.
pub(crate) const STEP: usize = 512;

// Speakers of the WAVE mask.
const LEFT: u32 = 0x1;
const RIGHT: u32 = 0x2;
const CENTRE: u32 = 0x4;
const BASS: u32 = 0x8;
const BACK_LEFT: u32 = 0x10;
const BACK_RIGHT: u32 = 0x20;
const LEFT_OF_CENTRE: u32 = 0x40;
const RIGHT_OF_CENTRE: u32 = 0x80;
const BACK_CENTRE: u32 = 0x100;
const SIDE_LEFT: u32 = 0x200;
const SIDE_RIGHT: u32 = 0x400;
const TOP: u32 = 0x800;
const TOP_FRONT_LEFT: u32 = 0x1000;
const TOP_FRONT_CENTRE: u32 = 0x2000;
const TOP_FRONT_RIGHT: u32 = 0x4000;
const TOP_BACK_LEFT: u32 = 0x8000;
const TOP_BACK_CENTRE: u32 = 0x10000;
const TOP_BACK_RIGHT: u32 = 0x20000;

const FRONT: u32 = LEFT | RIGHT;
const BACK: u32 = BACK_LEFT | BACK_RIGHT;
const SIDE: u32 = SIDE_LEFT | SIDE_RIGHT;

/// CNV-D03. The speakers of a format with 1 to 8 channels, if all are known.
pub(crate) fn speakers(format: AudioFormat) -> Option<u32> {
    let usual = AudioFormat::new(format.sample_rate, format.channels).layout;
    if format.channels == 1 || format.layout.count_ones() != u32::from(format.channels) {
        return Some(usual);
    }
    (format.layout < TOP_BACK_RIGHT << 1).then_some(format.layout)
}
/// CNV-D04. Whether there is a place for sounds from the left, the right and the middle.
pub(crate) fn front(layout: u32) -> bool {
    layout & CENTRE != 0 || layout & FRONT == FRONT
}
fn each(layout: u32) -> impl Iterator<Item = u32> {
    (0..32).map(|i| 1 << i).filter(move |s| layout & s != 0)
}

/// The factors from the speakers of one mask to those of another: one row per speaker out.
pub(crate) fn table(from: u32, to: u32, settings: Settings) -> Vec<f32> {
    let channels = from.count_ones() as usize;
    let mut table = vec![0.0; channels * to.count_ones() as usize];
    let bass = settings.bass.into();
    for (channel, speaker) in each(from).enumerate() {
        let mut column = Column {
            from,
            to,
            bass,
            cells: table.iter_mut().skip(channel).step_by(channels).collect(),
        };
        column.place(speaker, 1.0);
    }
    // CNV-D09. A/52 7.8.1.
    let loudest = table
        .chunks_exact(channels)
        .map(|row| row.iter().map(|f| f.abs()).sum::<f64>())
        .fold(1.0, f64::max);
    let all = if settings.may_exceed { 1.0 } else { loudest };
    table.iter().map(|f| (f / all) as f32).collect()
}

/// Where one channel in goes.
struct Column<'a> {
    from: u32,
    to: u32,
    bass: f64,
    cells: Vec<&'a mut f64>,
}
impl Column<'_> {
    fn has(&self, speakers: u32) -> bool {
        self.to & speakers == speakers
    }
    fn add(&mut self, speaker: u32, gain: f64) {
        let before = self.to & (speaker - 1);
        *self.cells[before.count_ones() as usize] += gain;
    }
    /// Gives a speaker its sound, or passes it on to others if the target doesn't have it.
    fn place(&mut self, speaker: u32, gain: f64) {
        let less = gain * HALF_POWER;
        match speaker {
            // CNV-D05
            BACK_LEFT | SIDE_LEFT => self.surround(speaker, [BACK_LEFT, SIDE_LEFT, LEFT], gain),
            BACK_RIGHT | SIDE_RIGHT => {
                self.surround(speaker, [BACK_RIGHT, SIDE_RIGHT, RIGHT], gain)
            }
            _ if self.has(speaker) => self.add(speaker, gain),
            // CNV-D06
            BACK_CENTRE if self.has(BACK) => {
                self.add(BACK_LEFT, less);
                self.add(BACK_RIGHT, less);
            }
            BACK_CENTRE if self.has(SIDE) => {
                self.add(SIDE_LEFT, less);
                self.add(SIDE_RIGHT, less);
            }
            BACK_CENTRE => self.both([LEFT, RIGHT], less * HALF_POWER),
            // CNV-D04. `front` sees to it that one of the two is there.
            CENTRE => self.both([LEFT, RIGHT], less),
            LEFT | RIGHT => self.place(CENTRE, less),
            // CNV-D07
            LEFT_OF_CENTRE | TOP_FRONT_LEFT => self.place(LEFT, less),
            RIGHT_OF_CENTRE | TOP_FRONT_RIGHT => self.place(RIGHT, less),
            TOP_FRONT_CENTRE => self.place(CENTRE, less),
            TOP_BACK_LEFT => self.place(BACK_LEFT, less),
            TOP_BACK_CENTRE => self.place(BACK_CENTRE, less),
            TOP_BACK_RIGHT => self.place(BACK_RIGHT, less),
            TOP => self.both([LEFT, RIGHT], gain * 0.5),
            // CNV-D08
            BASS if self.has(FRONT) => self.both([LEFT, RIGHT], gain * self.bass),
            BASS => self.place(CENTRE, gain * self.bass),
            // `speakers` lets no others through.
            _ => {}
        }
    }
    fn both(&mut self, pair: [u32; 2], gain: f64) {
        for speaker in pair {
            self.place(speaker, gain);
        }
    }
    /// Two pairs become one first, and only this one goes on to other speakers.
    fn surround(&mut self, speaker: u32, [back, side, front]: [u32; 3], mut gain: f64) {
        let two_pairs = self.from & BACK != 0 && self.from & SIDE != 0;
        if two_pairs && !self.has(BACK | SIDE) {
            gain *= HALF_POWER;
        }
        match (self.has(BACK), self.has(SIDE)) {
            (true, true) if two_pairs => self.add(speaker, gain),
            (_, true) => self.add(side, gain),
            (true, false) => self.add(back, gain),
            _ if self.has(speaker) => self.add(speaker, gain),
            _ if self.has(BACK_CENTRE) => self.add(BACK_CENTRE, gain * HALF_POWER),
            _ => self.place(front, gain * HALF_POWER),
        }
    }
}

/// Whether the table passes every channel on as it is.
pub(crate) fn straight(table: &[f32], channels: usize) -> bool {
    table.len() == channels * channels
        && table
            .iter()
            .enumerate()
            .all(|(i, &f)| f == f32::from(i % (channels + 1) == 0))
}
/// Adds up the channels of one row. `planes` has `stride` samples of each channel.
pub(crate) fn mix(row: &[f32], planes: &[f32], stride: usize, at: usize, to: &mut [f32]) {
    to.fill(0.0);
    for (plane, &factor) in planes.chunks_exact(stride).zip(row) {
        if factor != 0.0 {
            for (sum, &x) in to.iter_mut().zip(&plane[at..]) {
                *sum += factor * x;
            }
        }
    }
}
/// Mixes some samples of the planes and appends them to `out`, interleaved.
pub(crate) fn emit(
    table: &[f32],
    planes: &[f32],
    stride: usize,
    range: Range<usize>,
    out: &mut Vec<f32>,
) {
    let inputs = planes.len() / stride;
    let outputs = table.len() / inputs;
    let mut sums = [0.0; STEP];
    for at in range.clone().step_by(STEP) {
        let sums = &mut sums[..STEP.min(range.end - at)];
        let start = out.len();
        out.resize(start + sums.len() * outputs, 0.0);
        for (channel, row) in table.chunks_exact(inputs).enumerate() {
            mix(row, planes, stride, at, sums);
            for (frame, sum) in out[start..].chunks_exact_mut(outputs).zip(sums.iter()) {
                frame[channel] = finite(*sum);
            }
        }
    }
}
