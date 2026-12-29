// SPDX-License-Identifier: MPL-2.0
use std::fmt;

use huitzil_core::{AllocError, IoError};

/// Errors returned by `huitzil-hls` playlist parsing and [`crate::HlsDemuxer`].
///
/// Per `HLS-D05`, no error variant ever includes a playlist or segment URI or query string.
#[derive(Debug)]
pub enum Error {
    /// Underlying I/O error from the host [`crate::SegmentFetcher`] or segment [`huitzil_core::ByteSource`].
    Io(IoError),
    /// Allocation failure from the host [`huitzil_core::Allocator`].
    Alloc(AllocError),
    /// Playlist syntax or structural error.
    InvalidPlaylist(&'static str),
    /// Feature is explicitly out of scope (e.g. encryption, packed audio).
    Unsupported(&'static str),
    /// No new segments are available yet in an EVENT playlist (`HLS-D14`).
    ///
    /// This is non-fatal and not EOF: the host may call `read_packet` again later.
    NotReady,
    /// Playback fell behind the available segments. Seek inside the current window.
    BehindWindow,
    /// The sequence went backwards. Open the list again.
    Restarted,
    /// HLS-D31. No bytes in any unmapped run of an ended playlist.
    NoMedia,
    /// A post-discontinuity run has different tracks than the initial run (`HLS-D12`).
    TrackMismatch,
    /// Inner container demuxer error (with optional segment sequence number, never a URI).
    Container {
        sequence: Option<u64>,
        detail: String,
    },
    /// A configured resource limit was exceeded (`HLS-D18`).
    LimitExceeded {
        what: &'static str,
        limit: u64,
        actual: u64,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Alloc(e) => write!(f, "allocation error: {e}"),
            Self::InvalidPlaylist(msg) => write!(f, "invalid HLS playlist: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
            Self::NotReady => write!(f, "no new HLS segments available yet"),
            Self::BehindWindow => write!(f, "playback fell behind the HLS window"),
            Self::Restarted => write!(f, "HLS stream restarted, open the list again"),
            Self::NoMedia => write!(f, "no media in ended playlist"),
            Self::TrackMismatch => write!(f, "HLS discontinuity track layout mismatch"),
            Self::Container {
                sequence: Some(seq),
                detail,
            } => write!(f, "container error at segment {seq}: {detail}"),
            Self::Container {
                sequence: None,
                detail,
            } => write!(f, "container error: {detail}"),
            Self::LimitExceeded {
                what,
                limit,
                actual,
            } => write!(f, "{what} ({actual}) exceeds limit ({limit})"),
        }
    }
}

impl std::error::Error for Error {}

impl From<IoError> for Error {
    fn from(e: IoError) -> Self {
        Self::Io(e)
    }
}

impl From<AllocError> for Error {
    fn from(e: AllocError) -> Self {
        Self::Alloc(e)
    }
}
