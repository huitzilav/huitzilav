// SPDX-License-Identifier: MPL-2.0
use crate::MediaPlaylist;
use huitzil_core::ByteSource;
use huitzil_core::IoError;
use std::time::Duration;

/// What a host hands over when it asked for the media playlist again.
#[derive(Debug, Clone)]
pub enum Reloaded {
    /// The answer as it came.
    Bytes(Vec<u8>),
    /// The list, if the host had to parse it anyway. It has to be parsed with the address that the
    /// answer came from and with the variables the playlist was opened with.
    List(Box<MediaPlaylist>),
}

/// Kind of HLS segment requested from the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// Initialization segment from `EXT-X-MAP`.
    Init,
    /// Media segment with its RFC 8216 media sequence number.
    Media { sequence: u64 },
}

/// Request passed to [`SegmentFetcher::open`] and [`SegmentFetcher::upcoming`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentRequest<'a> {
    /// Resolved URI of the segment.
    pub uri: &'a str,
    /// Optional byte range `(offset, length)` from `EXT-X-BYTERANGE` or `EXT-X-MAP`.
    pub byte_range: Option<(u64, u64)>,
    /// Whether this is an initialization segment or a media segment.
    pub kind: RequestKind,
}

/// Host-provided segment fetcher for [`crate::HlsDemuxer`].
///
/// `huitzil-hls` performs no network or filesystem I/O itself; all fetching goes through this trait.
pub trait SegmentFetcher {
    /// Concrete [`ByteSource`] returned for each opened segment.
    type Source: ByteSource;

    /// Open the requested segment for reading.
    fn open(&mut self, req: &SegmentRequest<'_>) -> Result<Self::Source, IoError>;

    /// Open an uncached initialization segment and announce its first media
    /// segment before reading any init bytes. Hosts whose open waits for
    /// response headers may overlap these two requests. Then let the media
    /// request have a connection that is already open. Only the init is
    /// required to succeed. The subsequent media `open` remains authoritative.
    fn open_init(
        &mut self,
        init: &SegmentRequest<'_>,
        media: &SegmentRequest<'_>,
    ) -> Result<Self::Source, IoError> {
        let source = self.open(init)?;
        self.upcoming(media);
        Ok(source)
    }

    /// Only for playlists without `EXT-X-ENDLIST`: fetch the playlist again (RFC 8216 §6.3.4).
    ///
    /// Returning `Ok(None)` means nothing new is available yet; the host decides how long to wait
    /// before answering or calling `read_packet` again.
    fn reload_playlist(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        Ok(None)
    }

    /// HLS-D50. Like [`Self::reload_playlist`], for a host that parses the list itself, for example to
    /// find out when to ask again. The reader calls only this one.
    fn reload(&mut self) -> Result<Option<Reloaded>, IoError> {
        Ok(self.reload_playlist()?.map(Reloaded::Bytes))
    }

    /// Effective base URI of the last reload, if it followed a redirect (HLS-D35).
    fn reload_uri(&self) -> Option<&str> {
        None
    }

    /// HLS-D45. Guess the sound init and segment before opening or seeking the picture.
    /// The real requests still decide what is used.
    fn upcoming_run(&mut self, _init: Option<&SegmentRequest<'_>>, media: &SegmentRequest<'_>) {
        self.upcoming(media);
    }

    /// Advisory notification of the next media segment the adapter will open (`HLS-D09`).
    ///
    /// May precede the first media open of a run. Replace any older hint,
    /// and match the actual request before reusing prepared bytes. A seek
    /// may step back or fail without opening the announced segment.
    /// Return at once and fetch in the background: the demuxer waits for this
    /// call, so a round trip spent here delays the open or seek.
    /// Default implementation is a no-op.
    fn upcoming(&mut self, _req: &SegmentRequest<'_>) {}

    /// HLS-D51. Like [`Self::upcoming`], and how much film lies between the place where playback began
    /// and that segment. With little of it somebody soon waits for the segment. The reader calls only
    /// this one for the segment after the one being read.
    fn upcoming_after(&mut self, req: &SegmentRequest<'_>, _film: Duration) {
        self.upcoming(req);
    }

    /// HLS-D51. An open or a seek has found its place. Comes before the next segment is announced.
    fn landed(&mut self) {}

    /// HLS-D52. Fetch this part of the segment being read a second time, in the background: the sound lies there, far
    /// behind the pictures, and a player waits for it. Replaces the last such request, and `None` ends it.
    /// False if the host doesn't do that. Then the sound comes with the segment.
    fn beside(&mut self, _req: Option<&SegmentRequest<'_>>) -> bool {
        false
    }

    /// Append what has come of that part since the last call, without waiting. False if nothing more will come.
    fn take_beside(&mut self, _out: &mut Vec<u8>) -> bool {
        false
    }
}
