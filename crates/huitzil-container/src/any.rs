// SPDX-License-Identifier: MPL-2.0
//! Runtime dispatch for the enabled container formats.
use crate::SeekOutcome;
use huitzil_core::{Allocator, ByteSource, IoError, Limits, Packet, Track};

/// Common demuxer failure categories.
#[derive(Debug)]
pub enum Error {
    /// Source failure.
    Io(IoError),
    /// Allocation failed.
    Alloc(String),
    /// Configured resource bound.
    Limit(String),
    /// Malformed data or failed seek.
    Data(String),
    /// Unknown, disabled or unsupported format.
    Unsupported(String),
    /// Reopened tracks differ.
    NotContinuation,
}
#[cfg(any(
    feature = "rawaudio",
    feature = "flac",
    feature = "mpegts",
    feature = "matroska",
    feature = "isobmff"
))]
macro_rules! errors {
    ($module:ident $(,$unsupported:ident)?) => {
        impl From<crate::$module::Error> for Error {
            fn from(e:crate::$module::Error)->Self {
                use crate::$module::Error as E;
                match e {
                    E::Io(e)=>Self::Io(e), E::Alloc(_)=>Self::Alloc(e.to_string()),
                    E::LimitExceeded{..}=>Self::Limit(e.to_string()),
                    $(E::$unsupported(_)=>Self::Unsupported(e.to_string()),)?
                    E::NotContinuation=>Self::NotContinuation,
                    _=>Self::Data(e.to_string()),
                }
            }
        }
    }
}
#[cfg(any(feature = "rawaudio", feature = "flac"))]
errors!(audio_io);
#[cfg(feature = "matroska")]
errors!(matroska, Unsupported);
#[cfg(feature = "isobmff")]
errors!(isobmff);
#[cfg(feature = "mpegts")]
errors!(mpegts);

/// Options shared by runtime-selected demuxers.
#[derive(Default, Debug, Clone, Copy)]
#[non_exhaustive]
pub struct OpenOptions {
    /// Fallback Windows code page for non-Unicode subtitles (default 1252).
    pub text_code_page: Option<u32>,
    /// Expected initial playback time in microseconds. Nonpositive means read
    /// from the beginning. Positive values predict an explicit seek, never perform it.
    pub start_time_us: Option<i64>,
    /// Keep unknown Matroska tracks in file order and include leading pictures
    /// decoded after the seek keyframe, even when presented before it.
    pub preserve_file_packets: bool,
    /// Don't wait for the index of an MKV that has yet to arrive. It is announced as usual, and
    /// the first seek waits for it. Ask [`AnyDemuxer::landing_ready`] before that.
    pub late_index: bool,
    /// Let the times of a TS go on if the clock of its program starts again, instead of handing
    /// over those of the file (TS-D50). For live streams that nobody seeks in.
    pub fold_clock_restarts: bool,
    /// Jump over the attachments of an MKV, which are fonts most of the time (MKV-D57).
    /// `attachments()` stays empty then. Each large file takes a round trip, so an app that never
    /// asks for them starts sooner.
    pub skip_attachments: bool,
    /// Don't wait for the first fragments of an MP4 that have yet to arrive (MP4-D63). The first
    /// times and the frame rate may be missing then.
    pub late_fragments: bool,
}

macro_rules! open_format {
    (FragmentedMp4Demuxer,$source:expr,$alloc:expr,$limits:expr,$options:expr) => {
        FragmentedMp4Demuxer::open_with($source, $alloc, $limits, $options)
    };
    (MkvDemuxer,$source:expr,$alloc:expr,$limits:expr,$options:expr) => {
        MkvDemuxer::open_with($source, $alloc, $limits, $options)
    };
    (TsDemuxer,$source:expr,$alloc:expr,$limits:expr,$options:expr) => {
        TsDemuxer::open_with($source, $alloc, $limits, $options)
    };
    (AssDemuxer,$source:expr,$alloc:expr,$limits:expr,$options:expr) => {
        AssDemuxer::open_with($source, $alloc, $limits, $options)
    };
    (SrtDemuxer,$source:expr,$alloc:expr,$limits:expr,$options:expr) => {
        SrtDemuxer::open_with($source, $alloc, $limits, $options)
    };
    ($ty:ident,$source:expr,$alloc:expr,$limits:expr,$options:expr) => {
        $ty::open($source, $alloc, $limits)
    };
}
macro_rules! formats {
    ($($feature:literal $name:literal $variant:ident $module:ident $ty:ident),*)=>{
        /// One open container with a common source and allocator type.
        pub enum AnyDemuxer<S,A>{
            $(#[cfg(feature=$feature)] #[doc=$name] $variant(Box<crate::$module::$ty<S,A>>),)*
        }
        impl<S:ByteSource,A:Allocator> AnyDemuxer<S,A>{
            /// Open by the short name returned by the format detector.
            pub fn open(format:&str,source:S,alloc:A,limits:Limits)->Result<Self,Error>{
                Self::open_with(format,source,alloc,limits,&OpenOptions::default())
            }
            /// Open with host-supplied decoding preferences.
            pub fn open_with(format:&str,source:S,alloc:A,limits:Limits,_options:&OpenOptions)->Result<Self,Error>{
                match format {
                    $(#[cfg(feature=$feature)] $name=>{use crate::$module::$ty; Ok(Self::$variant(Box::new(open_format!($ty,source,alloc,limits,_options)?)))},)*
                    _=>Err(Error::Unsupported("unsupported format".into()))
                }
            }
            /// Tracks in container order.
            pub fn tracks(&self)->&[Track]{match self {$(#[cfg(feature=$feature)] Self::$variant(d)=>d.tracks(),)*}}
            /// Next packet, or None at end.
            pub fn read_packet(&mut self)->Result<Option<Packet>,Error>{match self {$(#[cfg(feature=$feature)] Self::$variant(d)=>Ok(d.read_packet()?),)*}}
            /// Drain pending rule events.
            pub fn take_diagnostics(&mut self)->Vec<huitzil_core::Diagnostic>{match self {$(#[cfg(feature=$feature)] Self::$variant(d)=>d.take_diagnostics(),)*}}
            /// Validate and switch to a reopened stream.
            pub fn resume(&mut self,source:S,timeline:crate::Timeline)->Result<(),Error> where A:Clone {
                match self {$(#[cfg(feature=$feature)] Self::$variant(d)=>Ok(d.resume(source,timeline)?),)*}
            }
            /// Seek in microseconds.
            pub fn seek(&mut self,time_us:i64)->Result<SeekOutcome,Error>{match self {$(#[cfg(feature=$feature)] Self::$variant(d)=>Ok(d.seek(time_us)?),)*}}
        }
    }
}
formats!(
"ass" "ass" Ass ass AssDemuxer,
"sup" "sup" Sup sup SupDemuxer,
"srt" "srt" Srt srt SrtDemuxer,
"webvtt" "webvtt" WebVtt webvtt WebVttDemuxer,
"isobmff" "mp4" Mp4 isobmff FragmentedMp4Demuxer,
"mpegts" "ts" Ts mpegts TsDemuxer,
"matroska" "mkv" Mkv matroska MkvDemuxer,
"avi" "avi" Avi avi AviDemuxer,
"wav" "wav" Wav wav WavDemuxer,
"ogg" "ogg" Ogg ogg OggDemuxer,
"flac" "flac" Flac flac FlacDemuxer,
"rawaudio" "rawaudio" RawAudio rawaudio RawAudioDemuxer
);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Alloc(s) | Self::Limit(s) | Self::Data(s) | Self::Unsupported(s) => {
                f.write_str(s)
            }
            Self::NotContinuation => f.write_str("resumed stream is not a continuation"),
        }
    }
}

impl std::error::Error for Error {}

impl<S: ByteSource, A: Allocator> AnyDemuxer<S, A> {
    /// First packet times in track ticks and the audio/video origin in microseconds.
    pub fn first_times(&mut self) -> Result<crate::FirstTimes, Error> {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => Ok(d.first_times()?),
            #[cfg(feature = "isobmff")]
            Self::Mp4(d) => Ok(d.first_times()?),
            #[cfg(feature = "mpegts")]
            Self::Ts(d) => Ok(d.first_times()),
            #[cfg(feature = "avi")]
            Self::Avi(d) => Ok(d.first_times()),
            _ => Err(Error::Unsupported("first times".into())),
        }
    }
    /// Whether tracks() says all about the pictures that the first keyframe could add,
    /// such as the brightness of an HDR film. For MKV call it after first_times().
    pub fn picture_known(&self) -> bool {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => d.pending_keyframes.known(d.tracks()),
            #[cfg(feature = "isobmff")]
            Self::Mp4(d) => d.pending_keyframes.known(d.tracks()),
            #[cfg(feature = "mpegts")]
            Self::Ts(d) => d
                .tracks()
                .iter()
                .filter(|t| t.kind == huitzil_core::TrackKind::Video)
                .all(|t| t.codec.video.is_some() && !t.codec.extradata.is_empty()),
            _ => false,
        }
    }
    /// Like seek(), but where the index of an MKV names the keyframe, reading there is
    /// left to the next packet. `landed_us` is then the time in the index. If that is
    /// wrong, the packets begin where seek() would have landed.
    pub fn seek_by_index(&mut self, time_us: i64) -> Result<SeekOutcome, Error> {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => Ok(d.seek_by_index(time_us)?),
            _ => self.seek(time_us),
        }
    }
    /// Whether [`Self::seek_by_index`] can tell the landing at once. False if the index of an MKV
    /// has yet to arrive, or doesn't have the place.
    pub fn landing_ready(&mut self, time_us: i64) -> bool {
        let _ = time_us;
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => d.landing_ready(time_us),
            _ => true,
        }
    }
    /// Tells the source of an MKV or MP4 that playback goes on from here and soon needs `len`
    /// bytes. They can load while nobody reads.
    pub fn announce_playback(&mut self, len: u64) {
        let _ = len;
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => d.announce_playback(len),
            #[cfg(feature = "isobmff")]
            Self::Mp4(d) => d.announce_playback(len),
            _ => {}
        }
    }
    /// Counts of automatic packet/timestamp repairs performed so far.
    #[must_use]
    pub fn repair_stats(&self) -> crate::RepairStats {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => crate::RepairStats {
                packets_sanitized: d.pending_keyframes.packets_sanitized(),
                pts_repaired: 0,
            },
            #[cfg(feature = "isobmff")]
            Self::Mp4(d) => d.repair_stats(),
            _ => crate::RepairStats::default(),
        }
    }

    /// Return None at EOF or (for MKV and MP4) if the next payload exceeds the remaining budget.
    pub fn read_bounded(&mut self, _budget: usize) -> Result<Option<Packet>, Error> {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => Ok(d.read_bounded(_budget)?),
            #[cfg(feature = "isobmff")]
            Self::Mp4(d) => Ok(d.read_bounded(_budget)?),
            #[cfg(feature = "mpegts")]
            Self::Ts(d) => Ok(d.read_packet()?),
            #[cfg(feature = "avi")]
            Self::Avi(d) => Ok(d.read_packet()?),
            _ => Err(Error::Unsupported("bounded reads".into())),
        }
    }
    /// Allow MKV and seekable MP4 to skip payloads of these track IDs. The caller still filters
    /// the packets that come anyway: those buffered before, and those of the track whose keyframes
    /// decide where a seek lands (MKV-D58).
    pub fn ignore_payloads(&mut self, _ids: Vec<u32>) {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => d.ignore(_ids),
            #[cfg(feature = "isobmff")]
            Self::Mp4(d) => d.ignored = _ids,
            _ => {}
        }
    }
    /// The subtitle tracks that the app shows, none at first. After a seek in an MKV, what began
    /// earlier in them and is still on the screen there follows the first picture with its real
    /// time, before the next packet of its track. The index has to list it, which most have.
    /// Call this before the seek.
    pub fn deliver_earlier_subtitles(&mut self, _ids: Vec<u32>) {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => d.earlier.tracks = _ids,
            _ => {}
        }
    }
    /// Embedded files in source order, without loading their decoded payloads.
    pub fn attachments(&self) -> &[huitzil_core::Attachment] {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => d.attachments(),
            #[cfg(feature = "ass")]
            Self::Ass(d) => d.attachments(),
            _ => &[],
        }
    }
    /// Read one attachment into allocator-owned storage.
    pub fn read_attachment(&mut self, _index: usize) -> Result<huitzil_core::PacketBuf, Error> {
        #[allow(unreachable_patterns)]
        match self {
            #[cfg(feature = "matroska")]
            Self::Mkv(d) => Ok(d.read_attachment(_index)?),
            #[cfg(feature = "ass")]
            Self::Ass(d) => d.read_attachment(_index),
            _ => Err(Error::Unsupported("attachments".into())),
        }
    }
}
