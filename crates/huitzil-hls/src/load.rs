// SPDX-License-Identifier: MPL-2.0
//! Shared HLS playlist loading and single-variant selection (HLS-D24).

use crate::{Error, MediaPlaylist, MultivariantPlaylist, Playlist, parse_with_options};
use huitzil_core::{AllocError, IoError, Limits};
use std::collections::BTreeMap;

/// Inputs to [`crate::HlsDemuxer::open_with_imports`].
pub struct LoadedPlaylist {
    /// Media playlist with diagnostics from both levels.
    pub playlist: MediaPlaylist,
    /// Master variables retained for EVENT reloads.
    pub imports: Option<BTreeMap<String, String>>,
}

/// One host response. The host should bound downloads by [`Limits::max_hls_playlist_bytes`].
pub struct FetchedPlaylist {
    /// Playlist text.
    pub bytes: Vec<u8>,
    /// Final URI after redirects, or None to use the requested URI.
    pub effective_uri: Option<String>,
}

/// Load a media playlist directly or through one single-variant master (HLS-D24).
/// Relative references use each response's own effective URI.
pub fn load_media_playlist(
    uri: &str,
    limits: &Limits,
    mut fetch: impl FnMut(&str) -> Result<FetchedPlaylist, IoError>,
) -> Result<LoadedPlaylist, Error> {
    let mut load = |uri: &str, imports: Option<&BTreeMap<String, String>>| {
        check_uri(uri, limits)?;
        let response = fetch(uri).map_err(|e| match e {
            // HLS-D05: host error text may contain the full request URI.
            IoError::Other(_) => IoError::Other("playlist fetch failed".into()),
            other => other,
        })?;
        let base = response.effective_uri.as_deref().unwrap_or(uri);
        check_uri(base, limits)?;
        parse_with_options(&response.bytes, base, imports, limits).map(|parsed| parsed.playlist)
    };
    let mut master = match load(uri, None)? {
        Playlist::Media(playlist) => {
            return Ok(LoadedPlaylist {
                playlist,
                imports: None,
            });
        }
        Playlist::Multivariant(master) => master,
    };
    let variant = single_variant(&master)?;
    let Playlist::Media(mut playlist) = load(variant, Some(&master.defines))? else {
        return Err(Error::InvalidPlaylist("nested HLS master playlist"));
    };
    if !playlist.end_list && playlist.playlist_type.is_none() && playlist.media_sequence > 0 {
        playlist.start = playlist.start.or(master.start);
    }
    master
        .diagnostics
        .try_reserve(playlist.diagnostics.len())
        .map_err(|_| AllocError::OutOfMemory {
            requested: playlist
                .diagnostics
                .len()
                .saturating_mul(size_of::<huitzil_core::Diagnostic>()),
        })?;
    master.diagnostics.append(&mut playlist.diagnostics);
    playlist.diagnostics = master.diagnostics;
    Ok(LoadedPlaylist {
        playlist,
        imports: Some(master.defines),
    })
}

fn check_uri(uri: &str, limits: &Limits) -> Result<(), Error> {
    if uri.len() > limits.max_hls_line_bytes {
        return Err(Error::LimitExceeded {
            what: "hls_uri_bytes",
            limit: limits.max_hls_line_bytes as u64,
            actual: uri.len() as u64,
        });
    }
    Ok(())
}

fn single_variant(master: &MultivariantPlaylist) -> Result<&str, Error> {
    let Some(first) = master.variants.first() else {
        return Err(Error::InvalidPlaylist("no HLS variants"));
    };
    if master.variants.iter().any(|v| v.uri != first.uri) {
        return Err(Error::Unsupported("several HLS variants"));
    }
    // Duplicate variant entries can reference different groups. Avoid a
    // quadratic search through all rendition/variant pairs (HLS-D18).
    let mut groups = Vec::new();
    for rendition in &master.media {
        if rendition.media_type == "AUDIO" && rendition.uri.is_some() {
            groups.try_reserve(1).map_err(|_| AllocError::OutOfMemory {
                requested: size_of::<&str>(),
            })?;
            groups.push(rendition.group_id.as_str());
        }
    }
    groups.sort_unstable();
    if master
        .variants
        .iter()
        .filter_map(|v| v.audio.as_deref())
        .any(|group| groups.binary_search(&group).is_ok())
    {
        return Err(Error::Unsupported("HLS audio in a separate playlist"));
    }
    Ok(&first.uri)
}
