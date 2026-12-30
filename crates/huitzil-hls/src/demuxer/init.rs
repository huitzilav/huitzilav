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

    /// `read` is how much came from a source of `size`, which is more than was kept if encrypted.
    fn finish(&mut self, map: &Arc<SegmentMap>, size: Option<u64>, read: u64) {
        if let Self::Loading(bytes) = self {
            if !bytes.is_empty()
                && size.is_none_or(|n| n == read)
                && map.byte_range.is_none_or(|(_, n)| n == read)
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
        let Some(map) = self.run_map.clone() else {
            return Ok(0);
        };
        if self.init_source.is_none() {
            // The order of requests is the key first, then the setup segment with its first segment.
            // `check_encryption` made sure that there is an IV.
            self.init_decrypt = match &map.key {
                Some(key) => Some((self.decryptor(key, 0)?, 0)),
                None => None,
            };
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
            if let Some((decrypt, pos)) = &mut self.init_decrypt {
                // Decrypting starts again at the front.
                let mut left = self.init_pos;
                let mut skipped = [0; 4096];
                while left > 0 {
                    let n = left.min(skipped.len() as u64) as usize;
                    match read_decrypted(&mut src, decrypt, pos, &mut skipped[..n]) {
                        Ok(0) => break,
                        Ok(n) => left -= n as u64,
                        Err(e) => return Err(self.signal(e)),
                    }
                }
            } else if self.init_pos > 0 && !src.seekable() {
                skip_forward_bytes(&mut src, self.init_pos)?;
            }
            self.init_source = Some(src);
        }
        let src = self.init_source.as_mut().unwrap();
        let read = match &mut self.init_decrypt {
            Some((decrypt, pos)) => read_decrypted(src, decrypt, pos, buf),
            None => src.read_at(self.init_pos, buf).map_err(Error::Io),
        };
        match read {
            Ok(0) => {
                let read = self.init_decrypt.as_ref().map(|(_, pos)| *pos);
                self.init_cache
                    .finish(&map, src.size(), read.unwrap_or(self.init_pos));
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
                Err(self.signal(e))
            }
        }
    }
}

/// Reads on in an encrypted setup segment, of which `pos` bytes were read.
fn read_decrypted(
    src: &mut impl ByteSource,
    decrypt: &mut SegDecrypt,
    pos: &mut u64,
    buf: &mut [u8],
) -> Result<usize, Error> {
    let mut encrypted = [0; 4096];
    loop {
        let n = decrypt.take(buf);
        if n > 0 || decrypt.eof {
            return Ok(n);
        }
        let n = src.read_at(*pos, &mut encrypted)?;
        *pos += n as u64;
        decrypt.feed(&encrypted[..n])?;
    }
}

#[test]
fn incomplete_or_large_map_never_becomes_ready() {
    let map = Arc::new(SegmentMap {
        uri: "init".into(),
        byte_range: None,
        key: None,
    });
    let mut cache = InitCache::default();
    cache.begin(&map);
    cache.append(b"ab", 4);
    cache.finish(&map, Some(3), 2);
    assert!(matches!(cache, InitCache::Disabled));
    cache.begin(&map);
    cache.append(b"ab", 4);
    cache.append(b"cde", 4);
    cache.finish(&map, None, 5);
    assert!(matches!(cache, InitCache::Disabled));
    cache.begin(&map);
    cache.append(b"ab", 4);
    cache.begin(&map); // abandoned mid-read
    cache.append(b"cd", 4);
    cache.finish(&map, None, 2);
    assert!(matches!(cache, InitCache::Ready(_, bytes) if bytes == b"cd"));
}
