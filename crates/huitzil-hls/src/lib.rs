// SPDX-License-Identifier: MPL-2.0
#![forbid(unsafe_code)]

//! HLS (HTTP Live Streaming) VOD, EVENT and rolling playlist parser and demuxer adapter.
//!
//! `huitzil-hls` performs no network or filesystem I/O itself. The host supplies a [`SegmentFetcher`]
//! and `huitzil-hls` chains segments into `huitzil-container`'s MPEG-TS or fMP4 demuxer.

pub(crate) mod aes128;
pub mod dash;
pub mod demuxer;
pub mod error;
pub mod fetcher;
pub mod load;
pub mod playlist;
pub mod uri;

pub use demuxer::{HlsDemuxer, OpenOptions, OpenTimings, Window};
pub use error::Error;
pub use fetcher::{Reloaded, RequestKind, SegmentFetcher, SegmentRequest};
pub use huitzil_container::SeekOutcome;
pub use load::{
    FetchedPlaylist, LoadedPlaylist, PlaylistFetcher, SoundPlaylist, load_media_playlist,
    load_with_sound,
};
pub use playlist::{
    KeyInfo, MediaPlaylist, MediaRendition, MediaSegment, MultivariantPlaylist, ParseOutput,
    Playlist, PlaylistType, SegmentMap, StartOffset, VariantStream, parse, parse_with_options,
};
pub use uri::resolve_uri;
