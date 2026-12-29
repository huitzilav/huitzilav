// SPDX-License-Identifier: MPL-2.0
//! Shared HLS playlist loading and single-variant selection (HLS-D24).

use crate::{
    Error, MediaPlaylist, MediaRendition, MultivariantPlaylist, Playlist, parse_with_options,
};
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
    load(uri, limits, &mut fetch, false).map(|(main, _)| main)
}

/// HLS-D40. A host may start the sound request while loading the variant.
pub trait PlaylistFetcher {
    fn fetch(&mut self, uri: &str, sound: bool) -> Result<FetchedPlaylist, IoError>;
    fn upcoming_sound(&mut self, _uri: &str) {}
}

impl<T: FnMut(&str) -> Result<FetchedPlaylist, IoError>> PlaylistFetcher for T {
    fn fetch(&mut self, uri: &str, _: bool) -> Result<FetchedPlaylist, IoError> {
        self(uri)
    }
}

/// The selected external audio rendition and its resolved segment list.
pub struct SoundPlaylist {
    pub rendition: MediaRendition,
    pub playlist: MediaPlaylist,
}

/// Load the first variant and its selected sound, if separate.
pub fn load_with_sound(
    uri: &str,
    limits: &Limits,
    fetch: &mut impl PlaylistFetcher,
) -> Result<(LoadedPlaylist, Option<SoundPlaylist>), Error> {
    load(uri, limits, fetch, true)
}

fn load(
    uri: &str,
    limits: &Limits,
    fetch: &mut impl PlaylistFetcher,
    allow_sound: bool,
) -> Result<(LoadedPlaylist, Option<SoundPlaylist>), Error> {
    let get = |host: &mut dyn PlaylistFetcher,
               uri: &str,
               imports: Option<&BTreeMap<String, String>>,
               sound: bool| {
        check_uri(uri, limits)?;
        let response = host.fetch(uri, sound).map_err(|e| match e {
            // HLS-D05: host error text may contain the full request URI.
            IoError::Other(_) => IoError::Other("playlist fetch failed".into()),
            other => other,
        })?;
        let base = response.effective_uri.as_deref().unwrap_or(uri);
        check_uri(base, limits)?;
        parse_with_options(&response.bytes, base, imports, limits).map(|parsed| parsed.playlist)
    };
    let mut master = match get(fetch, uri, None, false)? {
        Playlist::Media(playlist) => {
            return Ok((
                LoadedPlaylist {
                    playlist,
                    imports: None,
                },
                None,
            ));
        }
        Playlist::Multivariant(master) => master,
    };

    let variant = single_variant(&master, allow_sound)?;
    let selected = master.variants[0]
        .audio
        .as_ref()
        .and_then(|group| {
            master
                .media
                .iter()
                .filter(|r| r.media_type == "AUDIO" && &r.group_id == group)
                .min_by_key(|r| {
                    if r.default {
                        0
                    } else if r.autoselect {
                        1
                    } else {
                        2
                    }
                })
        })
        .and_then(|r| Some((r, r.uri.as_deref()?)))
        .filter(|(_, uri)| *uri != variant);
    if let Some((_, uri)) = selected {
        check_uri(uri, limits)?;
        fetch.upcoming_sound(uri);
    }
    let mut child = |uri: &str, sound| {
        let Playlist::Media(mut playlist) = get(fetch, uri, Some(&master.defines), sound)? else {
            return Err(Error::InvalidPlaylist("nested HLS master playlist"));
        };
        if !playlist.end_list && playlist.playlist_type.is_none() && playlist.media_sequence > 0 {
            playlist.start = playlist.start.or(master.start);
        }
        Ok(playlist)
    };
    let mut playlist = child(variant, false)?;
    let mut sound = if let Some((r, uri)) = selected {
        Some(SoundPlaylist {
            rendition: r.clone(),
            playlist: child(uri, true)?,
        })
    } else {
        None
    };
    for list in std::iter::once(&mut playlist).chain(sound.iter_mut().map(|s| &mut s.playlist)) {
        master
            .diagnostics
            .try_reserve(list.diagnostics.len())
            .map_err(|_| AllocError::OutOfMemory {
                requested: std::mem::size_of_val(list.diagnostics.as_slice()),
            })?;
        master.diagnostics.append(&mut list.diagnostics);
    }
    playlist.diagnostics = master.diagnostics;
    Ok((
        LoadedPlaylist {
            playlist,
            imports: Some(master.defines),
        },
        sound,
    ))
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

fn single_variant(master: &MultivariantPlaylist, allow_sound: bool) -> Result<&str, Error> {
    let Some(first) = master.variants.first() else {
        return Err(Error::InvalidPlaylist("no HLS variants"));
    };
    if master.variants.iter().any(|v| v.uri != first.uri) {
        return Err(Error::Unsupported("several HLS variants"));
    }
    if allow_sound {
        return Ok(&first.uri);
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
