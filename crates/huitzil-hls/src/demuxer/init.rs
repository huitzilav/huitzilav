// SPDX-License-Identifier: MPL-2.0
use super::*;

// Retain at most one small map, even while replacing it. Larger maps
// continue to stream through the ordinary forward-only chain.
const MAX_INIT_BYTES: u64 = 1024 * 1024;

#[derive(Default, Clone)]
pub(super) enum InitCache {
    #[default]
    Disabled,
    Loading(Vec<u8>),
    Ready(Arc<SegmentMap>, Vec<u8>),
}

impl InitCache {
    pub(super) fn begin(&mut self, map: &SegmentMap) {
        if !matches!(self, Self::Ready(key, _) if key.as_ref() == map) {
            *self = Self::Loading(Vec::new());
        }
    }

    fn append(&mut self, chunk: &[u8], limit: u64) {
        if let Self::Loading(bytes) = self {
            if bytes.len().saturating_add(chunk.len()) as u64 > limit.min(MAX_INIT_BYTES)
                || bytes.try_reserve_exact(chunk.len()).is_err()
            {
                *self = Self::Disabled;
            } else {
                bytes.extend_from_slice(chunk);
            }
        }
    }

    fn finish(&mut self, map: &Arc<SegmentMap>, size: Option<u64>) {
        if let Self::Loading(bytes) = self {
            let len = bytes.len() as u64;
            if len > 0
                && size.is_none_or(|n| n == len)
                && map.byte_range.is_none_or(|(_, n)| n == len)
            {
                *self = Self::Ready(map.clone(), std::mem::take(bytes));
            } else {
                *self = Self::Disabled;
            }
        }
    }
}

impl<F: SegmentFetcher> SharedChain<F> {
    pub(super) fn read_init(&mut self, buf: &mut [u8]) -> Result<usize, IoError> {
        if let InitCache::Ready(_, bytes) = &self.init_cache {
            let rest = &bytes[self.init_pos as usize..];
            let n = buf.len().min(rest.len());
            buf[..n].copy_from_slice(&rest[..n]);
            return Ok(n);
        }
        let Some(map) = &self.run_map else {
            return Ok(0);
        };
        if self.init_source.is_none() {
            let init = SegmentRequest {
                uri: &map.uri,
                byte_range: map.byte_range,
                kind: RequestKind::Init,
            };
            let seg = &self.playlist.get(self.seg_idx).unwrap();
            let mut src = if matches!(self.init_cache, InitCache::Loading(_)) && !seg.gap {
                self.fetcher.open_init(
                    &init,
                    &SegmentRequest {
                        uri: &seg.uri,
                        byte_range: seg.byte_range,
                        kind: RequestKind::Media {
                            sequence: seg.sequence,
                        },
                    },
                )?
            } else {
                self.fetcher.open(&init)?
            };
            if self.init_pos > 0 && !src.seekable() {
                skip_forward_bytes(&mut src, self.init_pos)?;
            }
            self.init_source = Some(src);
        }
        let src = self.init_source.as_mut().unwrap();
        match src.read_at(self.init_pos, buf) {
            Ok(0) => {
                self.init_cache.finish(map, src.size());
                Ok(0)
            }
            Ok(n) => {
                self.init_cache.append(&buf[..n], self.limits.max_box_size);
                Ok(n)
            }
            Err(e) => {
                // HLS-D17: resume at init_pos but never publish a spliced map.
                self.init_cache = InitCache::Disabled;
                self.init_source = None;
                Err(e)
            }
        }
    }
}

#[test]
fn incomplete_or_large_map_never_becomes_ready() {
    let map = Arc::new(SegmentMap {
        uri: "init".into(),
        byte_range: None,
    });
    let mut cache = InitCache::default();
    cache.begin(&map);
    cache.append(b"ab", 4);
    cache.finish(&map, Some(3));
    assert!(matches!(cache, InitCache::Disabled));
    cache.begin(&map);
    cache.append(b"ab", 4);
    cache.append(b"cde", 4);
    cache.finish(&map, None);
    assert!(matches!(cache, InitCache::Disabled));
    cache.begin(&map);
    cache.append(b"ab", 4);
    cache.begin(&map); // abandoned mid-read
    cache.append(b"cd", 4);
    cache.finish(&map, None);
    assert!(matches!(cache, InitCache::Ready(_, bytes) if bytes == b"cd"));
}
