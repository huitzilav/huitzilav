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

    /// MKV-D56. Corrects `duration_us` on cut Matroska clips where the muxer wrote the end
    /// timestamp (rather than the span) into `Info.Duration` (e.g. `ffmpeg -copyts` cuts).
    /// Fail-closed: only activates when the first Cluster starts > 30 s, `declared > start`,
    /// and the last Cluster begins at most 10 s before `declared`.
    pub(super) fn adjust_cut_clip_duration(&mut self) -> Result<(), Error> {
        const MIN_CUT_START_US: i64 = 30_000_000;
        const MAX_LAST_CLUSTER_US: i64 = 10_000_000;

        let Some(declared_us) = self.duration_us else {
            return Ok(());
        };
        if self.is_live || !self.reader.seekable() || declared_us <= MIN_CUT_START_US {
            return Ok(());
        }
        let end = self
            .segment_end
            .or_else(|| self.reader.size())
            .unwrap_or(u64::MAX);
        let back = self.first_cluster_offset;
        self.reader.seek_to(back);
        let Some(first) = self.cluster_header(end)? else {
            self.reader.seek_to(back);
            return Ok(());
        };
        self.remember(first);
        self.reader.seek_to(back);

        let first_us = ticks_to_us(first.time_ticks, self.timestamp_scale);
        if first_us <= MIN_CUT_START_US || declared_us <= first_us {
            return Ok(());
        }

        let saved = self.reader.go_aside(back);
        let last = self.last_cluster(first, declared_us, end);
        self.reader.go_back(saved);
        let last = match last {
            Err(e) if e.stops() => return Err(e),
            // What can't be read corrects nothing.
            Err(_) | Ok(None) => return Ok(()),
            Ok(Some(last)) => ticks_to_us(last.time_ticks, self.timestamp_scale),
        };
        if last < first_us || last > declared_us || declared_us - last > MAX_LAST_CLUSTER_US {
            return Ok(());
        }
        let old_ticks = us_to_ticks(declared_us, self.timestamp_scale);
        let corrected_us = declared_us - first_us;
        let new_ticks = us_to_ticks(corrected_us, self.timestamp_scale);
        self.duration_us = Some(corrected_us);
        for track in &mut self.tracks {
            if track.duration == Some(old_ticks) {
                track.duration = Some(new_ticks);
            }
        }
        Ok(())
    }

    /// The last Cluster of the file: from the last one in the Cues on, else out of the last MiB.
    fn last_cluster(
        &mut self,
        first: ClusterIndexEntry,
        declared_us: i64,
        end: u64,
    ) -> Result<Option<ClusterIndexEntry>, Error> {
        if !self.cues.loaded
            && self.cues.location.is_some()
            && let Some(primary) = primary_track(self.tracks.iter())
        {
            let goal = cues::Goal {
                primary_id: primary,
                ticks: first.time_ticks,
                duration_ticks: Some(us_to_ticks(declared_us, self.timestamp_scale)),
            };
            let loaded = self.cues.load(
                &mut self.reader,
                self.segment_data_offset,
                &self.limits,
                goal,
            );
            if let Err(e) = loaded
                && e.stops()
            {
                return Err(e);
            }
        }
        let cued = self.cues.entries.iter().map(|e| e.cluster_offset).max();
        if let Some(offset) = cued
            && let Some(last) = self.last_cluster_from(offset, end)?
        {
            return Ok(Some(last));
        }
        self.last_cluster_in_tail(end)
    }

    /// Goes from the Cluster at `offset` over the few elements that may follow it. Nothing if
    /// something else than an end comes behind them.
    fn last_cluster_from(
        &mut self,
        offset: u64,
        end: u64,
    ) -> Result<Option<ClusterIndexEntry>, Error> {
        const MAX_ELEMENTS: usize = 16;
        self.reader.seek_to(offset);
        let Some(mut last) = self.cluster_header(end)? else {
            return Ok(None);
        };
        let mut next = last.end;
        for _ in 0..MAX_ELEMENTS {
            let Some(at) = next else {
                return Ok(None);
            };
            if at >= end {
                return Ok(Some(last));
            }
            self.reader.seek_to(at);
            let Some(Ok(h)) = self.reader.read_element_header()? else {
                return Ok(None);
            };
            next = h.end_offset();
            if h.id == ID_CLUSTER {
                self.reader.seek_to(at);
                let Some(cluster) = self.cluster_header(end)? else {
                    return Ok(None);
                };
                last = cluster;
            }
        }
        Ok(None)
    }

    fn last_cluster_in_tail(&mut self, end: u64) -> Result<Option<ClusterIndexEntry>, Error> {
        const TAIL: u64 = 1024 * 1024;
        if end == u64::MAX {
            return Ok(None);
        }
        let start = end.saturating_sub(TAIL).max(self.first_cluster_offset);
        let mut tail = vec![0u8; end.saturating_sub(start) as usize];
        self.reader.seek_to(start);
        if !self.reader.read_exact(&mut tail)? {
            return Ok(None);
        }
        let id = ID_CLUSTER.to_be_bytes();
        let places = tail.windows(4).enumerate().rev();
        for (at, _) in places.filter(|(_, w)| *w == id).take(64) {
            self.reader.seek_to(start + at as u64);
            let cluster = self.cluster_header(end)?;
            if cluster.is_some() {
                return Ok(cluster);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod cut_duration_tests {
    use super::*;
    use huitzil_core::HeapAllocator;

    #[derive(Default)]
    struct MemSource<'a> {
        data: &'a [u8],
        /// This read is interrupted.
        fail: usize,
        /// The number of reads and the end of the highest one.
        log: std::rc::Rc<std::cell::Cell<(usize, u64)>>,
    }
    impl ByteSource for MemSource<'_> {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, huitzil_core::IoError> {
            let (reads, highest) = self.log.get();
            self.log.set((reads + 1, highest.max(offset)));
            if reads + 1 == self.fail {
                return Err(IoError::Interrupted);
            }
            let start = (offset as usize).min(self.data.len());
            let n = buf.len().min(self.data.len() - start);
            buf[..n].copy_from_slice(&self.data[start..start + n]);
            self.log.set((reads + 1, highest.max(offset + n as u64)));
            Ok(n)
        }
        fn size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }
        fn seekable(&self) -> bool {
            true
        }
    }

    fn open(data: &[u8], fail: usize) -> Result<MkvDemuxer<MemSource<'_>, HeapAllocator>, Error> {
        let source = MemSource {
            data,
            fail,
            ..Default::default()
        };
        MkvDemuxer::open(source, HeapAllocator, Limits::default())
    }

    fn elem(id: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let bytes = id.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.extend_from_slice(&bytes[start..]);
        let len = body.len() as u64;
        if len < 0x7f {
            out.push(0x80 | (len as u8));
        } else if len < 0x3fff {
            out.push(0x40 | ((len >> 8) as u8));
            out.push((len & 0xff) as u8);
        } else {
            out.extend_from_slice(&(0x1000_0000 | len as u32).to_be_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    fn uint_bytes(v: u64) -> Vec<u8> {
        if v == 0 {
            return vec![0];
        }
        let b = v.to_be_bytes();
        let start = b.iter().position(|&x| x != 0).unwrap_or(7);
        b[start..].to_vec()
    }

    fn make_mkv(duration_ms: f64, cluster_ts_ms: &[u64]) -> Vec<u8> {
        make_mkv_with_cues(duration_ms, cluster_ts_ms, 0, 2)
    }

    /// Clusters with a block of `block` bytes. The Cues at the end list the first `cues` of them.
    fn make_mkv_with_cues(
        duration_ms: f64,
        cluster_ts_ms: &[u64],
        cues: usize,
        block: usize,
    ) -> Vec<u8> {
        let ebml = elem(0x1A45_DFA3, &elem(0x4282, b"matroska"));
        let mut info_body = elem(0x2A_D7B1, &uint_bytes(1_000_000));
        info_body.extend(elem(0x4489, &duration_ms.to_be_bytes()));
        let info = elem(0x1549_A966, &info_body);

        let mut track_entry = elem(0xD7, &[1]); // TrackNumber = 1
        track_entry.extend(elem(0x83, &[2])); // TrackType = audio
        track_entry.extend(elem(0x86, b"A_OPUS"));
        track_entry.extend(elem(0xE1, &elem(0xB5, &48000.0f64.to_be_bytes())));
        let tracks = elem(0x1654_AE6B, &elem(0xAE, &track_entry));

        let seek_head = |at: usize| {
            let mut seek = elem(0x53AB, &0x1C53_BB6B_u32.to_be_bytes());
            seek.extend(elem(0x53AC, &(at as u64).to_be_bytes()));
            elem(0x114D_9B74, &elem(0x4DBB, &seek))
        };
        let mut seg_body = Vec::new();
        if cues > 0 {
            seg_body.extend(seek_head(0));
        }
        seg_body.extend(info);
        seg_body.extend(tracks);
        let mut points = Vec::new();
        for (i, &ts) in cluster_ts_ms.iter().enumerate() {
            if i < cues {
                let mut place = elem(0xF7, &[1]);
                place.extend(elem(0xF1, &uint_bytes(seg_body.len() as u64)));
                let mut point = elem(0xB3, &uint_bytes(ts));
                point.extend(elem(0xB7, &place));
                points.extend(elem(0xBB, &point));
            }
            let mut c = elem(0xE7, &uint_bytes(ts));
            // Minimal SimpleBlock: track 1 (0x81), rel ts 0, flags 0x80, then the payload.
            let mut payload = vec![0x81, 0x00, 0x00, 0x80];
            payload.resize(4 + block, 1);
            c.extend(elem(0xA3, &payload));
            seg_body.extend(elem(0x1F43_B675, &c));
        }
        if cues > 0 {
            let head = seek_head(seg_body.len());
            seg_body[..head.len()].copy_from_slice(&head);
            seg_body.extend(elem(0x1C53_BB6B, &points));
        }
        let mut out = ebml;
        out.extend(elem(0x1853_8067, &seg_body));
        out
    }

    #[test]
    fn cut_clip_end_timestamp_duration_is_corrected() {
        // Starts at 3904.5 s, ends at 3920.3 s; ffmpeg -copyts wrote 3920.3 s into Duration.
        let bytes = make_mkv(3_920_300.0, &[3_904_500, 3_912_000, 3_919_800]);
        let demuxer = open(&bytes, 0).unwrap();
        assert_eq!(demuxer.duration_us(), Some(15_800_000));
        assert_eq!(demuxer.tracks()[0].duration, Some(15_800));
    }

    #[test]
    fn cut_clip_span_duration_is_preserved() {
        // mkvmerge writes the span (15.8 s) even though clusters start at 3904.5 s.
        let bytes = make_mkv(15_800.0, &[3_904_500, 3_912_000, 3_919_800]);
        let demuxer = open(&bytes, 0).unwrap();
        assert_eq!(demuxer.duration_us(), Some(15_800_000));
    }

    #[test]
    fn long_clip_starting_late_with_real_span_is_preserved() {
        // Starts at 3904.5 s, span is 4000 s (last cluster near 7900 s).
        let bytes = make_mkv(4_000_000.0, &[3_904_500, 7_900_000]);
        let demuxer = open(&bytes, 0).unwrap();
        assert_eq!(demuxer.duration_us(), Some(4_000_000_000));
    }

    /// MKV-D56. 100 s to 220 s with the right span, but the Cues end early.
    #[test]
    fn a_right_span_stays_whatever_the_cues_say() {
        let clusters: Vec<u64> = (100..220).step_by(5).map(|t| t * 1000).collect();
        for cues in [0, 1, 3, clusters.len()] {
            for block in [2, 300_000] {
                let bytes = make_mkv_with_cues(120_000.0, &clusters, cues, block);
                let us = open(&bytes, 0).unwrap().duration_us();
                assert_eq!(us, Some(120_000_000), "{cues} cues, {block} bytes");
                let bytes = make_mkv_with_cues(220_000.0, &clusters, cues, block);
                let us = open(&bytes, 0).unwrap().duration_us();
                assert_eq!(us, Some(120_000_000), "{cues} cues, {block} bytes, end");
            }
        }
    }

    /// The last cluster is longer than the part of the file that is searched for it.
    #[test]
    fn long_last_cluster() {
        let clusters = [100_000, 105_000, 110_000, 115_000];
        for (declared, block, cues, wanted) in [
            (120_000.0, 1_100_000, 4, 20_000_000),
            (120_000.0, 1_100_000, 2, 20_000_000),
            (20_000.0, 1_100_000, 2, 20_000_000),
            // Nothing tells where it is.
            (120_000.0, 1_100_000, 0, 120_000_000),
        ] {
            let bytes = make_mkv_with_cues(declared, &clusters, cues, block);
            let us = open(&bytes, 0).unwrap().duration_us();
            assert_eq!(us, Some(wanted), "{declared} {cues}");
        }
        let mut late = clusters.to_vec();
        late.extend([150_000, 200_000]);
        let bytes = make_mkv_with_cues(120_000.0, &late, 2, 1_100_000);
        assert_eq!(open(&bytes, 0).unwrap().duration_us(), Some(120_000_000));
    }

    #[test]
    fn an_interrupt_ends_the_open() {
        for cues in [0, 2] {
            let clusters = [100_000, 105_000, 110_000];
            let bytes = make_mkv_with_cues(112_000.0, &clusters, cues, 1_100_000);
            let source = MemSource {
                data: &bytes,
                ..Default::default()
            };
            let log = source.log.clone();
            MkvDemuxer::open(source, HeapAllocator, Limits::default()).unwrap();
            let calls = log.get().0;
            for fail in 1..=calls {
                let result = open(&bytes, fail);
                assert!(
                    matches!(result, Err(Error::Io(IoError::Interrupted))),
                    "{cues} cues, read {fail} of {calls}"
                );
            }
        }
    }

    /// MKV-D52. Who wants to open fast doesn't wait for the end of the file.
    #[test]
    fn a_late_index_reads_no_end() {
        let clusters = [100_000, 105_000, 110_000];
        let bytes = make_mkv_with_cues(112_000.0, &clusters, 3, 1_100_000);
        let source = MemSource {
            data: &bytes,
            ..Default::default()
        };
        let log = source.log.clone();
        let options = crate::any::OpenOptions {
            late_index: true,
            ..Default::default()
        };
        let d = MkvDemuxer::open_with(source, HeapAllocator, Limits::default(), &options).unwrap();
        assert_eq!(d.duration_us(), Some(112_000_000));
        assert!(log.get().1 <= 1 << 20);
    }
}
