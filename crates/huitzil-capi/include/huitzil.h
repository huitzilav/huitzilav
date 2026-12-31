/* SPDX-License-Identifier: MPL-2.0 */
#ifndef HUITZIL_H
#define HUITZIL_H
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
/* ABI 1.21. Zero initialize descriptors and set struct_size = sizeof(object)
 * including on outputs. Future trailing bytes are ignored. All pointers must
 * be aligned, live, and non-overlapping. Serialize calls except for huitzil_interrupt and the network calls below. Callbacks
 * must not throw, reenter (except huitzil_interrupt and login as below), or retain borrowed buffers. Keep opaque contexts
 * alive through destroy (or successful I/O replacement), including when moving a handle between threads. */
typedef struct huitzil_handle huitzil_handle;
enum { HUITZIL_OK=0, HUITZIL_END=1, HUITZIL_NEEDS_REOPEN=2, HUITZIL_E_ARG=-1, HUITZIL_E_DATA=-2,
 HUITZIL_E_IO=-3, HUITZIL_E_UNSUPPORTED=-4, HUITZIL_E_NOMEM=-5, HUITZIL_E_LIMIT=-6,
 HUITZIL_E_ABORTED=-7, HUITZIL_E_NOT_CONTINUATION=-8, HUITZIL_E_INTERNAL=-9, HUITZIL_E_NOT_READY=-10, HUITZIL_E_NO_MEDIA=-11, HUITZIL_E_BEHIND_WINDOW=-12 };
enum { HUITZIL_FORMAT_AUTO, HUITZIL_FORMAT_MKV, HUITZIL_FORMAT_MP4, HUITZIL_FORMAT_TS, HUITZIL_FORMAT_FLAC,
 HUITZIL_FORMAT_OGG, HUITZIL_FORMAT_WAV, HUITZIL_FORMAT_AVI, HUITZIL_FORMAT_RAWAUDIO,
 HUITZIL_FORMAT_SRT, HUITZIL_FORMAT_WEBVTT, HUITZIL_FORMAT_ASS, HUITZIL_FORMAT_SUP, HUITZIL_FORMAT_HLS=13 };
enum { HUITZIL_IO_SEEKABLE=1, HUITZIL_KEY=1, HUITZIL_CORRUPT=2, HUITZIL_DISCARD=4 };
enum { HUITZIL_VIDEO=1, HUITZIL_AUDIO, HUITZIL_SUBTITLE, HUITZIL_OTHER };
enum { HUITZIL_DEFAULT=1, HUITZIL_FORCED=2, HUITZIL_HEARING_IMPAIRED=4, HUITZIL_VISUALLY_IMPAIRED=8,
 HUITZIL_ORIGINAL=16, HUITZIL_COMMENTARY=32 };
enum { HUITZIL_NONE=0, HUITZIL_LENGTH_PREFIXED_1=1, HUITZIL_LENGTH_PREFIXED_2=2,
 HUITZIL_LENGTH_PREFIXED_4=4, HUITZIL_ANNEX_B=8 };
enum { HUITZIL_WIDTH=1, HUITZIL_HEIGHT=2, HUITZIL_FRAME_RATE=4, HUITZIL_SAR=8, HUITZIL_FIELD_ORDER=16,
 HUITZIL_ROTATION=32, HUITZIL_COLOR=64, HUITZIL_FULL_RANGE=128, HUITZIL_MASTERING=256,
 HUITZIL_LIGHT=512, HUITZIL_SAMPLE_RATE=1024, HUITZIL_CHANNELS=2048, HUITZIL_BITS=4096, HUITZIL_PROFILE=8192 };
enum { HUITZIL_PROGRESSIVE=1, HUITZIL_TOP_FIRST, HUITZIL_BOTTOM_FIRST, HUITZIL_INTERLACED };
enum { HUITZIL_WILL_READ=1, HUITZIL_INDEX_AT, HUITZIL_SEEK_TARGET, HUITZIL_SEQUENTIAL, HUITZIL_KEEP, HUITZIL_LANDING };
enum { HUITZIL_NOW=1, HUITZIL_SOON };
enum { HUITZIL_CODEC_UNKNOWN=0,
       HUITZIL_CODEC_H264=1,
       HUITZIL_CODEC_HEVC=2,
       HUITZIL_CODEC_AV1=3,
       HUITZIL_CODEC_VP9=4,
       HUITZIL_CODEC_AAC=5,
       HUITZIL_CODEC_AC3=6,
       HUITZIL_CODEC_EAC3=7,
       HUITZIL_CODEC_OPUS=8,
       HUITZIL_CODEC_FLAC=9,
       HUITZIL_CODEC_MPEG1VIDEO=10,
       HUITZIL_CODEC_MPEG2VIDEO=11,
       HUITZIL_CODEC_MPEG4VISUAL=12,
       HUITZIL_CODEC_VC1=13,
       HUITZIL_CODEC_MP1=14,
       HUITZIL_CODEC_MP2=15,
       HUITZIL_CODEC_MP3=16,
       HUITZIL_CODEC_AACLATM=17,
       HUITZIL_CODEC_DTS=18,
       HUITZIL_CODEC_TRUEHD=19,
       HUITZIL_CODEC_PCMBLURAY=20,
       HUITZIL_CODEC_DVBSUBTITLE=21,
       HUITZIL_CODEC_DVBTELETEXT=22,
       HUITZIL_CODEC_HDMVPGS=23,
       HUITZIL_CODEC_HDMVTEXT=24,
       HUITZIL_CODEC_BINDATA=25,
       HUITZIL_CODEC_VP8=26,
       HUITZIL_CODEC_THEORA=27,
       HUITZIL_CODEC_MJPEG=28,
       HUITZIL_CODEC_MSMPEG4V3=29,
       HUITZIL_CODEC_WMV3=30,
       HUITZIL_CODEC_VORBIS=31,
       HUITZIL_CODEC_MLP=32,
       HUITZIL_CODEC_ALAC=33,
       HUITZIL_CODEC_PCM=34,
       HUITZIL_CODEC_SUBRIP=35,
       HUITZIL_CODEC_ASS=36,
       HUITZIL_CODEC_WEBVTT=37,
       HUITZIL_CODEC_DVDSUBTITLE=38,
       HUITZIL_CODEC_PNG=39,
       HUITZIL_CODEC_GIF=40,
       HUITZIL_CODEC_TIFF=41,
       HUITZIL_CODEC_TTF=42,
       HUITZIL_CODEC_OTF=43,
       HUITZIL_CODEC_CEA608=44, /* a QuickTime sample: cdat and cdt2 boxes with byte pairs */
       HUITZIL_CODEC_PCM_S8=45
};
enum { HUITZIL_PROFILE_UNKNOWN=0,
       HUITZIL_PROFILE_DTSCORE=1,
       HUITZIL_PROFILE_DTSES=2,
       HUITZIL_PROFILE_DTS9624=3,
       HUITZIL_PROFILE_DTSHDHRA=4,
       HUITZIL_PROFILE_DTSHDMA=5,
       HUITZIL_PROFILE_DTSEXPRESS=6,
       HUITZIL_PROFILE_DTSX=7,
       HUITZIL_PROFILE_DTSUHD=8,
       HUITZIL_PROFILE_TRUEHD=9,
       HUITZIL_PROFILE_TRUEHDATMOS=10,
       HUITZIL_PROFILE_EAC3=11,
       HUITZIL_PROFILE_EAC3ATMOS=12
};
enum { HUITZIL_CONTINUES=0, HUITZIL_STARTS_AT=1, HUITZIL_NO_PADDING=1, HUITZIL_START_HINT=2, HUITZIL_SEEK_TOLERANCE=4 };
enum { HUITZIL_DOLBY_VISION=1, HUITZIL_BLOCK_MAPPING, HUITZIL_BLOCK_ADDITIONAL, HUITZIL_HDR10_PLUS, HUITZIL_NEW_EXTRADATA, HUITZIL_HDR_VIVID, HUITZIL_DOLBY_VISION_RPU };
enum { HUITZIL_DV_BL=1, HUITZIL_DV_EL=2, HUITZIL_DV_RPU=4 };
/* Track entries live through destroy. HUITZIL_DOLBY_VISION (full record) precedes
 * HUITZIL_BLOCK_MAPPING entries (id, mapping_type, extra bytes or NULL/0, id zero when absent).
 * Packets carry HUITZIL_BLOCK_ADDITIONAL or HUITZIL_HDR10_PLUS (complete T.35 payload),
 * with stored id and mapping_type (0 if absent). WebVTT uses id 1 with UTF-8
 * settings LF identifier LF. Packet lists and bytes survive huitzil_packet_free
 * until huitzil_read_packet, huitzil_seek, huitzil_resume or huitzil_destroy on the same handle.
 * Missing profile, level or compatibility is UINT8_MAX. HUITZIL_NEW_EXTRADATA
 * replaces the track decoder configuration before this packet (id and
 * mapping_type zero). HUITZIL_DISCARD is reserved. */
typedef struct huitzil_side_data {
    uint32_t struct_size, kind;
    const uint8_t *data;
    uint64_t size, id;
    uint8_t profile, level, flags, compatibility;
    uint64_t mapping_type, reserved[2];
} huitzil_side_data;
typedef struct huitzil_chapter {
    uint32_t struct_size;
    uint64_t uid;
    int64_t start_us, end_us;
    const char *title;
    uint64_t reserved[4];
} huitzil_chapter;
typedef struct huitzil_attachment {
    uint32_t struct_size;
    const char *name, *media_type;
    uint64_t size, reserved[4];
} huitzil_attachment;
typedef struct huitzil_diagnostic {
    uint32_t struct_size, track;
    const char *rule;
    uint64_t offset, reserved[4];
} huitzil_diagnostic;
typedef struct huitzil_stats {
    uint32_t struct_size;
    uint64_t reads, bytes_read, bytes_direct, bytes_copied, resyncs, dropped_packets;
    uint64_t reserved[4];
} huitzil_stats;
typedef struct huitzil_hint {
    uint32_t struct_size;
    uint32_t kind;
    uint64_t offset;
    uint64_t len;
    uint32_t priority;
    uint64_t reserved[4];
} huitzil_hint;
typedef struct huitzil_io {
    uint32_t struct_size;
    uint32_t flags;
    uint64_t size;
    void *opaque;
    int64_t (*read_at)(void *, uint64_t, uint8_t *, uint64_t);
    int32_t (*abort)(void *);
    /* Ignore unknown hint kinds. HUITZIL_KEEP (priority 0) suggests loading
     * offset and len behind all other work and keeping the bytes until close.
     * HUITZIL_LANDING (priority 0) says reading resumes at offset for len bytes
     * once the index arrives. Earlier hints still apply. */
    void (*hint)(void *, const huitzil_hint *);
    /* ABI 1.11, "resident". Nonzero if the range can be read without waiting.
     * NULL means unknown and is treated as yes. Runs on the caller thread. */
    int32_t (*resident)(void *opaque, uint64_t offset, uint64_t len);
    uint64_t reserved[3];
} huitzil_io;
enum { HUITZIL_HLS_PLAYLIST = 1, HUITZIL_HLS_INIT, HUITZIL_HLS_MEDIA };
enum { HUITZIL_HLS_SEPARATE_AUDIO = 1 };
enum { HUITZIL_HLS_UNCHANGED = 1 };          /* open result, playlist reloads only */
enum { HUITZIL_HLS_ENDED = 1, HUITZIL_HLS_ROLLING = 2 }; /* window flags, info reports ENDED only */

typedef struct huitzil_hls_request {
    uint32_t struct_size, kind;
    const char *uri;                    /* resolved, UTF-8, valid during the call only */
    uint64_t offset, len;               /* byte range. 0 and UINT64_MAX: the whole resource */
    uint64_t sequence;                  /* media sequence number, HUITZIL_HLS_MEDIA only */
    uint32_t list, padding;             /* 0 master or picture, 1 sound */
    uint64_t reserved[3];
} huitzil_hls_request;

typedef struct huitzil_hls_stream {          /* filled in by open */
    uint32_t struct_size, flags;        /* HUITZIL_IO_SEEKABLE or 0 */
    uint64_t size;                      /* bytes in this range, UINT64_MAX if unknown */
    void *opaque;
    const char *uri;                    /* playlists: address after redirects, or NULL. Copied before close */
    uint64_t reserved[4];
} huitzil_hls_stream;

typedef struct huitzil_hls_io {
    uint32_t struct_size, flags;        /* 0 or HUITZIL_HLS_SEPARATE_AUDIO */
    void *opaque;
    int32_t (*open)(void *, const huitzil_hls_request *, huitzil_hls_stream *);
    int64_t (*read_at)(void *, void *stream, uint64_t offset, uint8_t *, uint64_t);
    void (*close)(void *, void *stream);
    void (*upcoming)(void *, const huitzil_hls_request *);   /* optional */
    int32_t (*abort)(void *);                           /* optional */
    uint64_t reserved[4];
} huitzil_hls_io;

typedef struct huitzil_hls_info {
    uint32_t struct_size, flags;        /* HUITZIL_HLS_ENDED: the list is complete */
    int64_t start_us;                   /* packet clock origin, estimated for a direct open past segment zero */
    int64_t listed_us;                  /* sum of the listed segment durations */
    uint64_t segment_count;
    uint64_t target_duration_us;        /* latest EXT-X-TARGETDURATION, zero if absent */
    /* CAPI-D50. Milliseconds from the start of the open: lists read, setup segment read, first byte
     * of the first media segment, first packet. UINT32_MAX if not reached or not there. */
    uint32_t open_playlist_ms, open_init_ms, open_first_byte_ms, open_first_packet_ms;
    uint32_t packets_sanitized, pts_repaired; /* repaired packets and times so far */
} huitzil_hls_info;

typedef struct huitzil_hls_window {
    uint32_t struct_size, flags;
    int64_t oldest_us, newest_us, live_us; /* on the packet clock */
    uint64_t dropped;                   /* segments that left the front of the list since open */
    uint64_t reserved[3];
} huitzil_hls_window;

typedef struct huitzil_allocator {
    uint32_t struct_size;
    void *opaque;
    void *(*alloc)(void *, uint64_t, uint64_t, void **);
    void (*release)(void *, void *);
    uint64_t reserved[4];
} huitzil_allocator;
typedef struct huitzil_config {
    uint32_t struct_size;
    uint32_t format;
    uint64_t padding;
    uint64_t align;
    uint64_t flags;
    uint64_t text_code_page; /* SRT and ASS fallback Windows code page, 0 selects 1252 */
    int64_t start_time_us; /* HUITZIL_START_HINT only. For MP4, <=0 predicts playback from zero.
                              MP4 and Matroska use the packet clock. HLS uses time from the
                              first listed segment. See huitzil_open_hls. */
    uint64_t seek_tolerance_us; /* HUITZIL_SEEK_TOLERANCE only, with struct_size >= 56. HLS may land this many
                                 * microseconds early on open and seek. Zero keeps the usual scan.
                                 * Values above INT64_MAX count as INT64_MAX. Other formats ignore it. */
} huitzil_config;
typedef struct huitzil_format {
    uint32_t struct_size;
    uint32_t format;
    int64_t duration_us;
    uint32_t track_count;
    uint32_t chapter_count;
    uint32_t attachment_count;
    uint32_t seekable;
    uint64_t reserved[4];
} huitzil_format;
typedef struct huitzil_track {
    uint32_t struct_size;
    uint32_t kind;
    uint32_t codec;
    uint8_t fourcc[4];
    uint32_t tb_num;
    uint32_t tb_den;
    int64_t duration;
    const char *language;
    const char *name;
    uint32_t flags;
    uint32_t bitstream;
    int64_t codec_delay_ns;
    int64_t seek_preroll_ns;
    const uint8_t *extradata;
    uint64_t extradata_size;
    uint32_t valid;
    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t fps_den;
    uint32_t sar_num;
    uint32_t sar_den;
    uint32_t field_order;
    uint32_t rotation;
    uint32_t primaries;
    uint32_t transfer;
    uint32_t matrix;
    uint32_t full_range;
    uint16_t mastering_xy[8];
    uint32_t max_luminance;
    uint32_t min_luminance;
    uint32_t max_cll;
    uint32_t max_fall;
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t bits_per_sample;
    uint32_t profile;
    uint32_t pcm_float;
    uint32_t pcm_big_endian;
    uint32_t side_data_count;
    const huitzil_side_data *side_data;
    uint64_t reserved[3];
} huitzil_track;
typedef struct huitzil_packet {
    uint32_t struct_size;
    uint32_t track;
    int64_t pts;
    int64_t dts;
    int64_t duration;
    uint64_t pos;
    uint32_t flags;
    uint32_t trim_start; /* samples per channel to cut off, at the rate of the decoded sound */
    uint32_t trim_end;
    uint32_t side_data_count;
    void *data;
    uint64_t size;
    void *token;
    const huitzil_side_data *side_data;
    uint64_t reserved[3];
} huitzil_packet;

/* Sound decoders. Check the capability "audio". */
typedef struct huitzil_audio huitzil_audio;
enum { HUITZIL_BUILTIN_FIRST=1 };
typedef struct huitzil_audio_format {
    uint32_t struct_size;
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t layout;     /* WAVE speaker mask, 0 if unknown */
    const char *codec;   /* name of the decoder in use, lives until the next huitzil_audio_info or destroy */
    uint64_t reserved[4];
} huitzil_audio_format;
typedef struct huitzil_samples {
    uint32_t struct_size;
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t layout;
    const float *data;   /* frames x channels, interleaved in WAVE order, NULL without frames. Full scale is 1,
                          * and sound from lossy formats can go beyond it */
    uint64_t frames;     /* samples per channel */
    uint64_t cut_start;  /* frames cut off at the front: the first one left is that much later than the packet's pts */
    uint32_t format_changed; /* rate, channels or layout differ from the last samples, or for the first
                              * ones from huitzil_audio_info before them. Always 0 without frames */
    uint64_t reserved[3];
} huitzil_samples;
/* A decoder of the host's own, for any format. All callbacks run on the thread that makes the library call.
 * They return HUITZIL_OK, HUITZIL_E_UNSUPPORTED, HUITZIL_E_NOMEM or HUITZIL_E_DATA.
 * open makes a decoder for a track, which lives only for this call and has no language, name or side data.
 * Anything but HUITZIL_OK leaves the track to the built-in decoders. While this decoder is in use, open is
 * called again for new settings in the middle of a film.
 * decode returns the samples of this packet in the same call: a decoder that hands them out one or more packets
 * later doesn't fit. Of the packet only data and size are filled in. In out, fill in everything up to frames
 * except struct_size, rate and channels also without frames. Cut nothing off, and keep the samples until the next callback.
 * reset is optional and follows a seek. Every decoder from a successful open gets one close. */
typedef struct huitzil_audio_codec {
    uint32_t struct_size;
    uint32_t flags;      /* HUITZIL_BUILTIN_FIRST: only for what the built-in decoders don't take */
    const char *name;    /* copied */
    void *opaque;
    int32_t (*open)(void *opaque, const huitzil_track *track, void **decoder);
    int32_t (*decode)(void *decoder, const huitzil_packet *packet, huitzil_samples *out);
    void (*reset)(void *decoder);
    void (*close)(void *decoder);
    uint64_t reserved[3];
} huitzil_audio_codec;

/* Conversion of decoded sound for the output of the app: form of the samples, speakers and rate. It works behind any
 * decoder. Check the capability "convert". Layouts are WAVE speaker masks. 0, or one with another number of speakers than
 * channels, means the usual one for that many channels. */
typedef struct huitzil_converter huitzil_converter;
enum { HUITZIL_U8=1, HUITZIL_S16=2, HUITZIL_S32=3, HUITZIL_F32=4, HUITZIL_F64=5 }; /* form of samples, in the byte order of the machine */
enum { HUITZIL_MAY_EXCEED=1 };
typedef struct huitzil_convert_config {
    uint32_t struct_size;
    uint32_t sample_rate;
    uint32_t channels;    /* 1 to 8 */
    uint32_t layout;
    float bass;           /* how much of the bass channel goes to left and right if the output has none. Normally 0 */
    uint32_t flags;       /* HUITZIL_MAY_EXCEED: mix fewer speakers at full level, for an app with a limiter. Otherwise it is
                           * turned down so far that mixing can't go beyond full scale. A change of rate still can, a little:
                           * limit or clamp the samples before you turn them into integers */
    uint64_t reserved[4];
} huitzil_convert_config;
typedef struct huitzil_raw_samples {
    uint32_t struct_size;
    uint32_t sample_rate;
    uint32_t channels;    /* 1 to 8 */
    uint32_t layout;
    uint32_t form;
    const void *data;          /* frames x channels, interleaved in WAVE order. 24-bit samples belong in the upper bits of S32 */
    const void *const *planes; /* or one pointer per channel, to frames samples each. If it isn't NULL, data doesn't count */
    uint64_t frames;           /* samples per channel */
    uint64_t reserved[3];
} huitzil_raw_samples;
typedef struct huitzil_converted {
    uint32_t struct_size;
    uint32_t channels;
    const float *data;    /* frames x channels, interleaved in WAVE order, NULL without frames */
    uint64_t frames;      /* a change of rate works in blocks, so there can be none, or more than went in */
    uint64_t early_ns;    /* how much earlier than the first sample that went in with this call the first one here belongs.
                           * After huitzil_converter_finish: than the end of the sound */
    uint64_t reserved[3];
} huitzil_converted;

/* Subtitle drawing. Check the capability "subtitles". */
typedef struct huitzil_subtitles huitzil_subtitles;
enum { HUITZIL_RGBA=1, HUITZIL_MASK=2 };          /* kind of an image */
enum { HUITZIL_IMAGE_FORCED=1 };                  /* flag of an image */
enum { HUITZIL_TEXT_BOLD=1, HUITZIL_TEXT_BOX=2 }; /* flags of a text style */
enum { HUITZIL_CC1=1, HUITZIL_CC2=2, HUITZIL_CC3=4, HUITZIL_CC4=8 }; /* closed caption channels */

typedef struct huitzil_image {
    uint32_t struct_size;
    uint32_t kind;        /* RGBA: 4 bytes per pixel, premultiplied. MASK: 1 byte per pixel, how much of color covers it */
    uint64_t id;          /* the same number means the same pixels, over all pictures of this handle. Place, color and flags can differ */
    int32_t x, y;         /* on the canvas. Images can reach beyond it */
    uint32_t width, height;
    const uint8_t *pixels; /* rows from top to bottom without gaps */
    uint64_t size;        /* in bytes */
    uint8_t color[4];     /* R, G, B, A for a MASK, not premultiplied */
    uint32_t flags;
    uint64_t reserved[2];
} huitzil_image;

typedef struct huitzil_picture {
    uint32_t struct_size;
    uint32_t changed;       /* anything differs from the last huitzil_subtitles_draw */
    uint32_t canvas_width, canvas_height;
    double place[4];        /* left, top, width, height of the canvas on the screen, from the upper left corner of the film's picture */
    const huitzil_image *images; /* from bottom to top, NULL without images */
    uint64_t image_count;
    int64_t next_change_us; /* INT64_MIN if unknown */
    uint64_t reserved[3];
} huitzil_picture;

typedef struct huitzil_text_style {  /* lengths are parts of the picture's height, 0 to 1 */
    uint32_t struct_size;
    uint32_t flags;         /* HUITZIL_TEXT_BOLD, HUITZIL_TEXT_BOX: background instead of outline and shadow */
    const char *font;       /* family name, UTF-8, copied */
    float size, outline, shadow, margin;
    uint8_t color[4], outline_color[4], background[4]; /* R, G, B, A, not premultiplied */
    uint32_t reserved0;
    uint64_t reserved[3];
} huitzil_text_style;

typedef struct huitzil_text_renderer {  /* the host's own renderer for ASS scripts */
    uint32_t struct_size;
    uint32_t flags;         /* 0 */
    void *opaque;
    /* Draw all lines of a complete ASS script (UTF-8, v4.00+, len bytes and a NUL) as they look at time zero, in a picture of this size.
     * Set *images and *count. They live until the next callback and are copied. id is ignored. Returns HUITZIL_OK or an error. */
    int32_t (*draw)(void *opaque, const char *script, uint64_t len, uint32_t width, uint32_t height, const huitzil_image **images, uint64_t *count);
    void (*close)(void *opaque); /* optional, once for every successful open, at destroy */
    uint64_t reserved[3];
} huitzil_text_renderer;

int32_t huitzil_text_style_default(huitzil_text_style *);   /* fills in the defaults. font points to a static string */
/* Only codec, tb_num, tb_den and extradata count. SRT, WebVTT and plain ASS need a renderer.
 * PGS, DVB and DVD need none. The renderer and style are copied. NULL style selects the defaults. */
int32_t huitzil_subtitles_open(const huitzil_track *, const huitzil_text_renderer *, const huitzil_text_style *, huitzil_subtitles **);
/* Load a complete Blu-ray .sup (PGS) sidecar file directly into a subtitle handle. */
int32_t huitzil_subtitles_from_sup(const uint8_t *data, uint64_t size, huitzil_subtitles **);
/* Load a VobSub (.idx + .sub) sidecar pair into a DVD subtitle handle.
 * Pass track_index < 0 to select the .idx file's default langidx (or first track). */
int32_t huitzil_subtitles_from_vobsub(const uint8_t *idx, uint64_t idx_size, const uint8_t *sub, uint64_t sub_size, int32_t track_index, huitzil_subtitles **);
/* Switch PGS palette interpretation between SDR BT.709 (0, default) and PQ-coded HDR (nonzero). */
int32_t huitzil_subtitles_set_pq_palette(huitzil_subtitles *, int32_t pq);
/* Copies the packet and BlockAdditional entries. On HUITZIL_E_LIMIT try the same packet again later. */
int32_t huitzil_subtitles_push(huitzil_subtitles *, const huitzil_packet *);
/* Draw at increasing times for the given screen size of the film. Reset after a seek.
 * All images live until the next call on this handle. On error show nothing. */
int32_t huitzil_subtitles_draw(huitzil_subtitles *, int64_t time_us, uint32_t width, uint32_t height, huitzil_picture *);
int32_t huitzil_subtitles_reset(huitzil_subtitles *);
int32_t huitzil_subtitles_destroy(huitzil_subtitles *);

/* Closed captions (CEA-608) lie inside H.264, HEVC and MPEG-2 video, where no track lists them, or rarely in an MP4
 * track with HUITZIL_CODEC_CEA608. Take that track instead of the video track then. ABI 1.15, check the
 * capability "captions". Sets the bits of the channels that this packet has commands for, or 0.
 * Cheap enough for every packet: a channel can first appear late in a film. Of the track codec and bitstream count. */
int32_t huitzil_caption_channels(const huitzil_track *, const huitzil_packet *, uint32_t *channels);
/* Draws one channel. Needs a renderer. Then use the calls for subtitles above, and push every packet of the video track
 * in the order they come. A missing pts is fine here, and dts counts. Only the captions are copied. */
int32_t huitzil_captions_open(const huitzil_track *video, uint32_t channel, const huitzil_text_renderer *, const huitzil_text_style *, huitzil_subtitles **);
/* Draws one CEA-708 (DTVCC) service (1..=63, normally 1) from H.264, HEVC or MPEG-2 video packets. Needs a renderer. */
int32_t huitzil_captions_708_open(const huitzil_track *video, uint32_t service, const huitzil_text_renderer *, const huitzil_text_style *, huitzil_subtitles **);
/* Call after the last packet: only then can next_change_us name the last captions. Reset takes it back. */
int32_t huitzil_subtitles_end(huitzil_subtitles *);

/* ABI 1.16. Check "http", "http2" and "http3". Client and download calls may run
 * concurrently. Serialize destroy with other host calls on that object. It waits
 * for callbacks and disables them. Callbacks must not close or destroy anything.
 * Close cancels all cursors. Destroy alone leaves open films playing.
 * Strings are NUL-terminated UTF-8. Callback arguments are borrowed for the call. */
typedef struct huitzil_client huitzil_client;      /* connections, certificates, what is known about servers */
typedef struct huitzil_http huitzil_http;          /* one address */

typedef struct huitzil_header { const char *name, *value; } huitzil_header;          /* never grows */
typedef struct huitzil_bytes { const uint8_t *data; uint64_t size; } huitzil_bytes;  /* never grows */

enum { HUITZIL_NO_HTTP2=1, HUITZIL_NO_HTTP3=2 };   /* flags of a client */
typedef struct huitzil_client_config {             /* NULL or zero: defaults */
    uint32_t struct_size, flags;
    const huitzil_bytes *roots;                    /* DER certificates instead of Mozilla's list */
    uint64_t root_count;
    void *opaque;
    /* Optional. Asked on a thread of the library when the list rejects a server, for example for a
     * certificate that the user installed. Check the name and the whole chain. Nonzero accepts. */
    int32_t (*accept_certificate)(void *opaque, const char *host, const huitzil_bytes *chain, uint64_t count);
    uint32_t connect_timeout_ms, stall_timeout_ms; /* 0: 10 and 20 seconds */
    uint64_t reserved[4];
} huitzil_client_config;

enum { HUITZIL_HTTP_RESUMES=1 };                   /* playback goes on somewhere in the middle */
typedef struct huitzil_http_request {
    uint32_t struct_size, flags;
    const char *url;                               /* all strings are copied */
    const huitzil_header *headers;                 /* for the server of the address only, not after a redirect elsewhere */
    uint64_t header_count;
    const char *proxy;
    uint32_t format;                               /* what the app expects, or AUTO. Decides only what is loaded first */
    uint32_t login_timeout_ms;                     /* how long a request waits for new headers, 0: 15 seconds */
    uint32_t open_retry_ms, retry_ms;              /* how long a lost connection is tried again, 0: 15 seconds
                                                    * before the file is open and 120 seconds afterwards */
    uint64_t buffer_bytes;                         /* read-ahead, 0: 16 MiB */
    void *opaque;
    /* Optional. The server refused the login (401). Runs on a thread of the library: note it, return at
     * once and call huitzil_http_set_headers later, or call it here if the headers are ready. */
    void (*login)(void *opaque, huitzil_http *);
    uint64_t history_bytes;                        /* ABI 1.21. How much of what was read already stays for a skip back,
                                                    * beside buffer_bytes: 1 to 16 MiB, 0: 16 MiB */
    uint64_t reserved[3];
} huitzil_http_request;

enum { HUITZIL_HTTP_CONNECTING, HUITZIL_HTTP_READY, HUITZIL_HTTP_FAILED, HUITZIL_HTTP_CLOSED };
enum { HUITZIL_HTTP_NO_ERROR, HUITZIL_HTTP_STATUS, HUITZIL_HTTP_TLS, HUITZIL_HTTP_UNREACHABLE,
       HUITZIL_HTTP_CHANGED, HUITZIL_HTTP_NO_LENGTH, HUITZIL_HTTP_BAD_ANSWER, HUITZIL_HTTP_BAD_REQUEST };
typedef struct huitzil_http_info {
    uint32_t struct_size, state;
    uint32_t error, http_status;                   /* why, and the server's number, such as 404 */
    uint64_t size;                                 /* UINT64_MAX until it is known */
    uint64_t bytes_received, buffered_bytes, requests, reconnects, retries;
    uint64_t waits, wait_us, longest_wait_us, download_us;
    uint64_t reserved[6];
} huitzil_http_info;

int32_t huitzil_client_open(const huitzil_client_config *, huitzil_client **);
/* Save the HTTP/3 servers for the next app start. Store these names as private app data.
 * Pass NULL and zero to ask for the size. Always supply needed. A buffer that is too
 * short gives HUITZIL_E_LIMIT, and nothing is written to it. */
int32_t huitzil_client_save(huitzil_client *, uint8_t *out, uint64_t cap, uint64_t *needed);
/* Damaged bytes or a different version give HUITZIL_E_DATA and change nothing. */
int32_t huitzil_client_restore(huitzil_client *, const uint8_t *, uint64_t len);
int32_t huitzil_client_network_changed(huitzil_client *);   /* Wi-Fi to cable, or back from standby */
int32_t huitzil_client_destroy(huitzil_client *);

/* With "http_hls", set request format HLS for a playlist. AUTO recognizes
 * .m3u8 paths and the #EXTM3U prefix. Ready includes the media playlist.
 * For playlists use huitzil_open_http with config format AUTO or HLS.
 * Each film may use up to twice the buffer for concurrent segment reads. */
int32_t huitzil_http_start(huitzil_client *, const huitzil_http_request *, huitzil_http **);
/* Waits until the file is open: HUITZIL_OK, HUITZIL_E_NOT_READY after timeout_ms, or why it failed. Not needed before huitzil_open_http. */
int32_t huitzil_http_wait(huitzil_http *, uint32_t timeout_ms);
int32_t huitzil_http_set_headers(huitzil_http *, const huitzil_header *, uint64_t count);
int32_t huitzil_http_set_buffer(huitzil_http *, uint64_t bytes);
int32_t huitzil_http_get_info(huitzil_http *, huitzil_http_info *);      /* never waits */
int32_t huitzil_http_close(huitzil_http *);
int32_t huitzil_http_destroy(huitzil_http *);

int32_t huitzil_open_http(huitzil_http *, const huitzil_allocator *, const huitzil_config *, huitzil_handle **);

/* For an app with its own demuxer. These have the form of the callbacks in huitzil_io, with the download as opaque. */
int64_t huitzil_http_read_at(void *, uint64_t offset, uint8_t *, uint64_t len);
int32_t huitzil_http_resident(void *, uint64_t offset, uint64_t len);
void huitzil_http_hint(void *, const huitzil_hint *);

/* Major in high 16 bits. Capabilities are NUL-terminated format names
 * (mkv, mp4, ts, flac, ogg, wav, avi, rawaudio, srt, webvtt, ass, sup, hls) or
 * "resident", "landing", "start_hint", "hls_start_hint", "hls_seek_tolerance",
 * "hls_set_seek_tolerance", "hls_live", "hls_separate_audio", "audio", "convert", "subtitles", "captions", "http", "http2", "http3", "http_hls" or "earlier_subtitles". */
uint32_t huitzil_abi_version(void);
int32_t huitzil_has_capability(const char *name);
/* kind 0 = header, 1 = packet. needed includes each NUL. Short buffers are unchanged. */
int32_t huitzil_ass_font_names(const uint8_t *data, uint64_t len, uint32_t kind, char *out, uint64_t cap, uint64_t *needed);
int32_t huitzil_probe(const uint8_t *bytes, uint64_t len, uint64_t size, uint32_t *format);
/* read_at returns bytes read (short OK), zero at EOF or negative on error.
 * abort, hint and resident are optional. Unknown size is UINT64_MAX. Config may be
 * NULL. Zero padding and align select defaults of 64 each.
 * Include HUITZIL_NO_PADDING in flags with padding=0 to request zero padding. alloc receives
 * payload size and alignment and must supply payload PLUS padding bytes,
 * exclusively writable until released. release handles undelivered tokens.
 * NULL allocator selects engine heap. */
int32_t huitzil_open(const huitzil_io *, const huitzil_allocator *, const huitzil_config *, huitzil_handle **);
/* HLS callbacks run on the caller thread. Only huitzil_interrupt may reenter.
 * open returns 0 once sent, negative on failure, or HUITZIL_HLS_UNCHANGED on
 * playlist reload only. Report playlist redirects before returning and keep
 * uri valid until close. Offset zero starts the requested range. read_at
 * follows huitzil_io, with contiguous offsets unless seekable. abort is polled
 * before and after open and read_at. Cancel blocked requests in the host.
 * Each success gets one close even on error, interrupt, panic or destroy.
 * With HUITZIL_HLS_SEPARATE_AUDIO the next two limits apply per list.
 * At most one init and one media stream are open at once.
 * upcoming returns immediately, replacing the last hint. Match URI and
 * range before reuse. Drop outstanding hints after destroy.
 * With "hls_start_hint", pass HUITZIL_START_HINT and a playlist position.
 * After open, get huitzil_hls_info and seek to start_us + start_time_us.
 * The first playable segment qualifies. On rolling lists zero overrides
 * EXT-X-START. On other lists zero honors an EXT-X-START behind the start
 * and preserves ordinary playback until a seek. Negative hints open normally.
 * The fixed origin is exact for segment zero. Later direct opens use
 * preceding playlist durations, including gaps.
 * Use format AUTO or HLS. Retry HUITZIL_E_NOT_READY later on growing lists. */
int32_t huitzil_open_hls(const char *playlist_uri, const huitzil_hls_io *, const huitzil_allocator *,
                    const huitzil_config *, huitzil_handle **);
int32_t huitzil_hls_get_info(huitzil_handle *, huitzil_hls_info *);
/* ABI 1.17, hls_live. Lookup leaves interrupts alone. Refresh may fetch a list.
 * After HUITZIL_E_BEHIND_WINDOW seek to oldest_us or live_us to resume. */
int32_t huitzil_hls_get_window(huitzil_handle *, huitzil_hls_window *);
int32_t huitzil_hls_refresh(huitzil_handle *);
/* Check "hls_set_seek_tolerance" or huitzil_abi_version() >= 65545 (ABI 1.9).
 * Set the tolerance for subsequent HLS seeks, capped at INT64_MAX.
 * Zero restores the usual scan. No I/O, packet loss or interrupt change.
 * Call outside callbacks. Returns HUITZIL_OK, HUITZIL_E_ARG for NULL or HUITZIL_E_UNSUPPORTED
 * for other formats. Without HLS support always returns HUITZIL_E_UNSUPPORTED. */
int32_t huitzil_hls_set_seek_tolerance(huitzil_handle *, uint64_t tolerance_us);
int32_t huitzil_format_info(huitzil_handle *, huitzil_format *);
/* Zero-based indices. Borrowed strings and extradata live through destroy.
 * For MP4 and Matroska/WebM, query again after the first AVC or HEVC keyframe
 * for missing colour and HDR fields. Earlier copies stay unchanged.
 * valid is a bitmask. mastering_xy contains R,G,B,white x/y pairs.
 * HUITZIL_COLOR includes unspecified CICP codes (2). HUITZIL_FULL_RANGE marks a known range.
 * Unknown times are INT64_MIN. Track and packet times are track ticks
 * except explicit _ns fields. */
int32_t huitzil_track_info(huitzil_handle *, uint32_t index, huitzil_track *);
/* From the current place on. MKV and seekable MP4 files jump over the packets of a disabled track,
 * except those of the first video track of an MKV, or of its first track if it has no video.
 * dropped_packets counts what was read anyway. */
int32_t huitzil_set_track_enabled(huitzil_handle *, uint32_t index, int32_t on);
/* On OK the host owns its token. For engine heap packets instead call
 * huitzil_packet_free once with the original handle before destroying it. */
int32_t huitzil_read_packet(huitzil_handle *, huitzil_packet *);
int32_t huitzil_packet_free(huitzil_handle *, huitzil_packet *);
/* Before a Matroska seek, select track indices whose earlier subtitles should follow the first picture.
 * Their times can precede the landing. A count of zero switches this off. Other formats ignore the selection. */
int32_t huitzil_deliver_earlier_subtitles(huitzil_handle *, const uint32_t *tracks, uint32_t count);
/* flags must be zero. Output is landing time or requested reopen time. */
int32_t huitzil_seek(huitzil_handle *, int64_t time_us, uint32_t flags, int64_t *out_us);
/* On success only, io replaces the previous descriptor and context. */
int32_t huitzil_resume(huitzil_handle *, const huitzil_io *, uint32_t timeline, int64_t start_us);
/* Interrupt may race any call except destroy. A blocked callback must return
 * before the library can observe the flag. Clear on the owner thread. */
int32_t huitzil_interrupt(huitzil_handle *);
int32_t huitzil_clear_interrupt(huitzil_handle *);
/* Chapter and attachment strings live until successful resume or destroy. */
int32_t huitzil_chapter_info(huitzil_handle *, uint32_t index, huitzil_chapter *);
int32_t huitzil_attachment_info(huitzil_handle *, uint32_t index, huitzil_attachment *);
/* Same ownership and free as packets. Matroska requires seekable I/O. ASS fonts are resident. */
int32_t huitzil_read_attachment(huitzil_handle *, uint32_t index, huitzil_packet *);
/* Initialize struct_size for each slot. Drains up to cap, oldest first.
 * Rule strings are static. UINT32_MAX means no track. */
int32_t huitzil_take_diagnostics(huitzil_handle *, huitzil_diagnostic *, uint64_t cap, uint64_t *out_count);
int32_t huitzil_counters(huitzil_handle *, huitzil_stats *);
/* Returns HUITZIL_OK or HUITZIL_E_INTERNAL for a poisoned handle. */
int32_t huitzil_state(huitzil_handle *);
int32_t huitzil_destroy(huitzil_handle *);
/* A sound decoder has its own handle and no link to a demuxer, so it can run on another thread. codec may be NULL
 * and is copied. Of the track only codec, fourcc, tb_num, tb_den, sample_rate, channels, bits_per_sample, pcm_float,
 * pcm_big_endian and extradata count. docs/capi.md lists what extradata has to hold.
 * HUITZIL_E_UNSUPPORTED: no decoder for this track. HUITZIL_E_DATA: its extradata is damaged or missing. */
int32_t huitzil_audio_open(const huitzil_track *, const huitzil_audio_codec *codec, huitzil_audio **);
/* The format as the track says it until the first packet, then as it really is. */
int32_t huitzil_audio_info(huitzil_audio *, huitzil_audio_format *);
/* Pass on what huitzil_read_packet gave, for this track only. data, size, duration, trim_start, trim_end and
 * HUITZIL_NEW_EXTRADATA side data count. If you drop packets, for example on a seek, keep the last
 * HUITZIL_NEW_EXTRADATA among them and add it to the next packet you decode. On another thread than the demuxer,
 * copy side data first. huitzil_packet_free is a call on the demuxer handle, so serialize it with the reads.
 * The samples are already cut to size and live until the next call on this decoder. After an error there are none.
 * HUITZIL_E_DATA: this packet is damaged. Play silence for its duration less trim_start and go on with the next one.
 * HUITZIL_E_UNSUPPORTED or HUITZIL_E_NOMEM: no decoder for the new settings. The next packet tries again. */
int32_t huitzil_audio_decode(huitzil_audio *, const huitzil_packet *, huitzil_samples *);
/* Call it after every seek. */
int32_t huitzil_audio_reset(huitzil_audio *);
int32_t huitzil_audio_destroy(huitzil_audio *);
/* A converter for one output. HUITZIL_E_UNSUPPORTED: not 1 to 8 channels, an unknown speaker, a rate of 0 or above
 * 768000, a bass that isn't a finite number, or neither a centre nor both left and right among the speakers. */
int32_t huitzil_converter_open(const huitzil_convert_config *, huitzil_converter **);
/* The samples out live until the next call on this converter. After an error there are none, and the converter is as it
 * was before. If the format changes between two calls, the rest of the old sound comes first.
 * HUITZIL_E_UNSUPPORTED: a form, a speaker or a number of channels it doesn't know, or a rate of 0, above 768000, or 256 times
 * that of the output or more, or the other way round. */
int32_t huitzil_converter_run(huitzil_converter *, const huitzil_raw_samples *, huitzil_converted *);
/* What is still inside at the end of the sound. Afterwards the converter is like new. */
int32_t huitzil_converter_finish(huitzil_converter *, huitzil_converted *);
/* Factors of the app's own for sound in one format, of which only sample_rate, channels and layout count: one row per
 * speaker out, with one factor per channel in, count in all. They count from the next sound in that format on, replace earlier
 * ones then, are used as they are and stay after a reset. */
int32_t huitzil_converter_set_matrix(huitzil_converter *, const huitzil_raw_samples *from, const float *factors, uint64_t count);
/* Call it after every seek or gap. */
int32_t huitzil_converter_reset(huitzil_converter *);
int32_t huitzil_converter_destroy(huitzil_converter *);
#ifdef __cplusplus
}
#endif
#endif
