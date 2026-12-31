// SPDX-License-Identifier: MPL-2.0
//! PKS-D03. Charge actual allocations, allowing the last packet to cross the limit.
use crate::{memory::Payload, types::*};
use std::collections::VecDeque;

pub struct Entry {
    pub payload: Payload,
    pub start: i64,
    pub end: i64,
    pub video: bool,
}
impl Entry {
    fn duration(&self) -> u64 {
        self.end.saturating_sub(self.start).max(0) as u64
    }
    pub fn early(&self, landing: i64) -> bool {
        !self.video && self.end != i64::MIN && self.end <= landing
    }
}
#[derive(Default)]
pub struct Queue {
    items: VecDeque<Option<Entry>>,
    pub bytes: u64,
    spans: [u64; 2],
}
impl Queue {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn duration(&self) -> u64 {
        self.spans[0].max(self.spans[1])
    }
    pub fn push(&mut self, item: Option<Entry>) {
        if let Some(e) = &item {
            self.bytes += e.payload.bytes + e.payload.extra.capacity() as u64;
            let span = &mut self.spans[e.payload.packet.track as usize];
            *span = span.saturating_add(e.duration());
        }
        self.items.push_back(item)
    }
    pub fn land(&mut self, landing: i64) {
        for item in std::mem::take(self).items {
            if !item.as_ref().is_some_and(|e| e.early(landing)) {
                self.push(item)
            }
        }
    }
    pub fn first(&self, index: u32) -> Option<i64> {
        self.items
            .iter()
            .flatten()
            .map(|e| &e.payload.packet)
            .find(|p| p.track == index)
            .map(|p| p.pts)
    }
    pub fn pop(&mut self, side: &mut Vec<u8>) -> Option<Result<Packet, i32>> {
        let Some(e) = self.items.pop_front()? else {
            return Some(Err(DATA));
        };
        self.bytes -= e.payload.bytes + e.payload.extra.capacity() as u64;
        let span = &mut self.spans[e.payload.packet.track as usize];
        *span = span.saturating_sub(e.duration());
        Some(Ok(e.payload.deliver(side)))
    }
}
