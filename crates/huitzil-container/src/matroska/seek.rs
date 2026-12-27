// SPDX-License-Identifier: MPL-2.0
//! MKV-D43: sparse Cluster search for seekable, finite sources.
use super::*;

impl<S: ByteSource, A: Allocator> MkvDemuxer<S, A> {
    fn cluster_header(&mut self, end: u64) -> Result<Option<ClusterIndexEntry>, Error> {
        let Some(Ok(h)) = self.reader.read_element_header()? else {
            return Ok(None);
        };
        if h.id != ID_CLUSTER
            || h.size
                .is_some_and(|n| n > end.saturating_sub(h.data_offset))
        {
            return Ok(None);
        }
        let limit = h.end_offset().unwrap_or(end);
        for _ in 0..MAX_CONSECUTIVE_UNKNOWN_ELEMENTS {
            let Some(Ok(child)) = self.reader.read_element_header()? else {
                return Ok(None);
            };
            let Some(next) = child.end_offset().filter(|&n| {
                n <= limit && n.saturating_sub(h.header_offset) <= self.limits.max_resync_scan
            }) else {
                return Ok(None);
            };
            match child.id {
                ID_CLUSTER_TIMESTAMP => {
                    let len = next.saturating_sub(child.data_offset);
                    let mut bytes = [0; 8];
                    if len > 8 || !self.reader.read_exact(&mut bytes[..len as usize])? {
                        return Ok(None);
                    }
                    let Ok(ts) = parse_uint(&bytes[..len as usize]) else {
                        return Ok(None);
                    };
                    let Ok(time_ticks) = i64::try_from(ts) else {
                        return Ok(None);
                    };
                    return Ok(Some(ClusterIndexEntry {
                        cluster_offset: h.header_offset,
                        time_ticks,
                        end: h.end_offset(),
                    }));
                }
                ID_VOID | ID_CRC32 | ID_CLUSTER_POSITION | ID_CLUSTER_PREV_SIZE
                | ID_SILENT_TRACKS => self.reader.seek_to(next),
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    fn remember(&mut self, entry: ClusterIndexEntry) {
        if self.cluster_index.len() < self.limits.max_mkv_index_entries
            && let Err(i) = self
                .cluster_index
                .binary_search_by_key(&entry.cluster_offset, |e| e.cluster_offset)
        {
            self.cluster_index.insert(i, entry)
        }
    }

    // Search for the last eligible start strictly below ceiling. A miss up to
    // ceiling proves that suffix empty; exhausting the scan budget does not.
    fn preceding_cluster(
        &mut self,
        target: i64,
        ceiling: u64,
        end: u64,
        budget: &mut usize,
    ) -> Result<Option<ClusterIndexEntry>, Error> {
        let count = self
            .cluster_index
            .partition_point(|e| e.cluster_offset < ceiling);
        let entries = &self.cluster_index[..count];
        let split = entries.partition_point(|e| e.time_ticks <= target);
        let mut high = entries.get(split).map_or(ceiling, |e| e.cluster_offset);
        let mut best = entries[..split].last().copied();
        let mut low = best.map_or(self.first_cluster_offset, |e| {
            e.end.unwrap_or(e.cluster_offset.saturating_add(4))
        });
        while low < high {
            if *budget == 0 {
                return Ok(None);
            }
            *budget -= 1;
            let span = high - low;
            // Once within one typical Cluster, probe at its expected boundary.
            // Small Clusters must still bisect even when many fit in a buffer.
            let typical = best
                .and_then(|e| e.end.map(|n| n.saturating_sub(e.cluster_offset)))
                .unwrap_or(32);
            let mid = if best.is_none() || span <= typical {
                low
            } else {
                low + span / 2
            };
            // Coalesce large Cluster searches into ranges, without increasing
            // the regular packet reader's buffer size.
            let window = typical
                .clamp(ebml::READ_BUF_SIZE as u64, 2 * 1024 * 1024)
                .min(self.limits.max_resync_scan)
                .min(end - mid);
            self.reader.reset_sequential_counter();
            self.reader.hint(TransportHint::SeekTarget {
                offset: mid,
                len: window,
            });
            self.reader.seek_to(mid);
            if mid != low && window > ebml::READ_BUF_SIZE as u64 {
                self.reader.fill_buf(window as usize)?;
            }
            let stop = high.saturating_add(3).min(end);
            let Some(off) = self
                .reader
                .scan_for_cluster_id(self.limits.max_resync_scan, Some(stop))?
            else {
                if stop - mid > self.limits.max_resync_scan || best.is_none() {
                    return Ok(None);
                }
                high = mid;
                continue;
            };
            let Some(e) = self.cluster_header(end)? else {
                return Ok(None);
            };
            self.remember(e);
            if e.time_ticks > target {
                if off == self.first_cluster_offset {
                    return Ok(Some(e));
                }
                high = mid;
            } else {
                best = Some(e);
                low = e.end.unwrap_or(off.saturating_add(4));
            }
        }
        Ok(best)
    }

    pub(super) fn bisect_seek(
        &mut self,
        primary: u32,
        target: i64,
    ) -> Result<Option<(u64, Option<ActiveCluster>)>, Error> {
        let Some(size) = self.reader.size() else {
            return Ok(None);
        };
        if self.cluster_index_built {
            return Ok(None);
        }
        let end = self.segment_end.unwrap_or(size).min(size);
        let delay = self.track_states.get(&primary).map_or(0, |s| s.delay_ticks);
        let target = target.saturating_add(delay);
        let mut ceiling = end;
        let mut probes = 128;
        let mut elements = MAX_SEEK_SCAN_ELEMENTS;
        let mut bytes = self.limits.max_mkv_seek_scan_bytes;
        while ceiling > self.first_cluster_offset && elements > 0 && bytes > 0 {
            let Some(e) = self.preceding_cluster(target, ceiling, end, &mut probes)? else {
                return Ok(None);
            };
            self.reader.seek_to(e.cluster_offset);
            let Some(Ok(_)) = self.reader.read_element_header()? else {
                return Ok(None);
            };
            let mut best = None;
            let mut first = None;
            let limit = e.end.unwrap_or(ceiling).min(ceiling);
            while self.reader.pos() < limit && elements > 0 && bytes > 0 {
                elements -= 1;
                let Some(Ok(h)) = self.reader.read_element_header()? else {
                    return Ok(None);
                };
                if is_level1_or_ebml(h.id) {
                    break;
                }
                let Some(next) = h.end_offset().filter(|&n| n <= limit) else {
                    return Ok(None);
                };
                let size = next.saturating_sub(h.header_offset);
                // A group can require inspecting its final child to determine
                // independence. Never walk nested headers beyond the scan cap.
                if h.id == ID_BLOCK_GROUP && size > bytes {
                    return Ok(None);
                }
                bytes = bytes.saturating_sub(size);
                if matches!(h.id, ID_SIMPLE_BLOCK | ID_BLOCK_GROUP)
                    && let Some(rel) = self.keyframe_time(primary, &h, next, &mut elements)?
                {
                    let pts = e.time_ticks.saturating_add(i64::from(rel));
                    first.get_or_insert(h.header_offset);
                    if pts <= target && best.is_none_or(|(t, _)| pts >= t) {
                        best = Some((pts, h.header_offset));
                    }
                }
                self.reader.seek_to(next);
            }
            let at_start = e.cluster_offset == self.first_cluster_offset;
            if let Some((_, offset)) = best
                && !(at_start && first == Some(offset))
            {
                return Ok(Some((
                    offset,
                    Some(ActiveCluster {
                        offset: e.cluster_offset,
                        timestamp: e.time_ticks as u64,
                        end_offset: e.end,
                        unknown_run: 0,
                    }),
                )));
            }
            // From the beginning of the file, so that nothing ahead of the first keyframe is lost (MKV-D33).
            if at_start {
                return Ok(Some((e.cluster_offset, None)));
            }
            ceiling = e.cluster_offset;
        }
        Ok(None)
    }

    // Read just the block prefix. A BlockGroup is independent only if
    // ReferenceBlock is absent, including after the Block (MKV-D18).
    fn keyframe_time(
        &mut self,
        primary: u32,
        h: &ElementHeader,
        end: u64,
        elements: &mut usize,
    ) -> Result<Option<i16>, Error> {
        let group = h.id == ID_BLOCK_GROUP;
        let mut result = None;
        while self.reader.pos() < end {
            let next = if group {
                if *elements == 0 {
                    return Ok(None);
                }
                *elements -= 1;
                let Some(Ok(child)) = self.reader.read_element_header()? else {
                    return Ok(None);
                };
                let Some(next) = child.end_offset().filter(|&n| n <= end) else {
                    return Ok(None);
                };
                if child.id == ID_REFERENCE_BLOCK {
                    return Ok(None);
                }
                if child.id != ID_BLOCK {
                    self.reader.seek_to(next);
                    continue;
                }
                next
            } else {
                end
            };
            let len = next.saturating_sub(self.reader.pos()).min(11) as usize;
            let head = self.reader.peek(len)?;
            if let Ok((tn, n)) = read_vint_uint(head)
                && tn == u64::from(primary)
                && head.len() >= n + 3
                && (group || head[n + 2] & 0x80 != 0)
            {
                result = Some(i16::from_be_bytes([head[n], head[n + 1]]));
            }
            self.reader.seek_to(next);
        }
        Ok(result)
    }
}
