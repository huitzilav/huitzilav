/* SPDX-License-Identifier: MPL-2.0 */
#ifndef HUITZIL_PACKET_SOURCE_H
#define HUITZIL_PACKET_SOURCE_H
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
/* Zero descriptors including outputs, set struct_size to sizeof each.
 * All pointers required except ctx and documented nullable fields.
 * Larger sizes accepted. Supply aligned live disjoint pointers and UTF-8 strings.
 * Outputs change only on success. */
typedef struct huitzil_pks_source huitzil_pks_source;
enum {
    HUITZIL_PKS_OK=0, HUITZIL_PKS_END=1, HUITZIL_PKS_END_EMPTY=2, HUITZIL_PKS_E_ARG=-1,
    HUITZIL_PKS_E_UNSUPPORTED=-2, HUITZIL_PKS_E_DATA=-3, HUITZIL_PKS_E_NETWORK=-4, HUITZIL_PKS_E_LIST_STALLED=-5,
    HUITZIL_PKS_E_NOT_LISTED=-6, HUITZIL_PKS_E_CANCELLED=-7, HUITZIL_PKS_E_NOMEM=-8, HUITZIL_PKS_E_INTERNAL=-9,
    HUITZIL_PKS_E_INTERRUPTED=-10, HUITZIL_PKS_E_BEHIND_WINDOW=-11, HUITZIL_PKS_E_NOT_CONTINUATION=-12
};
enum { HUITZIL_PKS_LIST=1, HUITZIL_PKS_INIT, HUITZIL_PKS_MEDIA };                       /* request kinds */
enum { HUITZIL_PKS_WORKING=1, HUITZIL_PKS_WAITING_FOR_LIST, HUITZIL_PKS_QUEUE_FULL, HUITZIL_PKS_FINISHED };

/* Network functions
 *
 * Supply every callback. The worker calls all of them except interrupt.
 * Callbacks must never throw or call back into this library.
 *
 * open borrows the request and its UTF-8 URI for this call only.
 * The range uses bytes. Offset 0 and length UINT64_MAX select the whole resource.
 * Only media requests have a sequence number.
 * HUITZIL_PKS_SEPARATE_AUDIO allows sound in another playlist. Otherwise
 * such masters are refused. Both lists may have open requests at once.
 * Allow one init and one media segment per list, or one media segment
 * and one prepared segment per list. Opening and seeking can start the
 * sound segment before the picture arrives.
 *
 * Set the stream and return 0 once the request is sent. For lists, wait for
 * redirects first. final_uri returns NULL or a UTF-8 string valid until close.
 * Each successful open gets one close, even after cancellation.
 *
 * read starts at the beginning of the range and advances by the number of
 * bytes returned. Short reads are allowed. Return 0 at the end of the range.
 * Buffer at most 1 MiB per request.
 *
 * The caller of seek or cancel invokes interrupt under a lock. Return at once.
 * interrupt(1) unblocks pending calls and interrupts new ones until interrupt(0).
 * A pending call stays interrupted even if the flag clears before it wakes.
 * close must still work. Cancellation leaves the interrupt set.
 */
typedef struct huitzil_pks_request { uint32_t struct_size, kind; const char *uri; uint64_t offset, len, sequence;
    uint32_t list, reserved32; /* 0 master or picture, 1 sound */
    uint64_t reserved[1];
} huitzil_pks_request;

typedef struct huitzil_pks_net {                /* supplied by the app */
    uint32_t struct_size; void *ctx;
    int32_t (*open)(void *ctx, const huitzil_pks_request *, void **stream);
    int64_t (*read)(void *ctx, void *stream, uint8_t *, uint64_t len);   /* 0 = end, -1 = interrupted, below = failed */
    const char *(*final_uri)(void *ctx, void *stream);                   /* lists only: the address after redirects */
    void (*close)(void *ctx, void *stream);
    void (*interrupt)(void *ctx, int32_t on);
    void (*released)(void *ctx);                                         /* last call, exactly once */
    uint64_t reserved[2];
} huitzil_pks_net;

enum { HUITZIL_PKS_LIVE=1, HUITZIL_PKS_SEPARATE_AUDIO=2 };
typedef struct huitzil_pks_config {
    uint32_t struct_size, list_wait_ms;                 /* 0 = 60,000 */
    int64_t  start_us;                                  /* from first segment at open, 0 = beginning or live join */
    uint64_t tolerance_us, queue_bytes;                 /* queue_bytes 0 = 16 MiB, may exceed by one allocation */
    uint64_t flags, reserved[1]; /* unknown flags give HUITZIL_PKS_E_ARG */
} huitzil_pks_config;

enum { HUITZIL_PKS_ENDED=1, HUITZIL_PKS_ROLLING=2 };
typedef struct huitzil_pks_window {
    uint32_t struct_size, flags;
    int64_t oldest_us, newest_us, live_us; /* packet clock, estimated end, recommended join point */
    uint64_t reserved[2];
} huitzil_pks_window;

typedef struct huitzil_pks_info {
    uint32_t struct_size, track_count, container, reserved32;
    int64_t  landed_us, list_position_us, duration_us, zero_us;  /* packet clock, position in the list, INT64_MIN = unknown */
    /* HLS only, PKS-D31: milliseconds from the start of the open until the lists were read, the setup segment
     * was read, the first byte of the first media segment came and the first packet was ready.
     * UINT32_MAX if there is no such step. */
    uint32_t open_playlist_ms, open_init_ms, open_first_byte_ms, open_first_packet_ms;
} huitzil_pks_info;

typedef struct huitzil_pks_state {                              /* short lock only */
    uint32_t struct_size, phase; int32_t status; int64_t net_error;
    uint64_t queued_bytes, queued_us; /* allocated packet bytes and longest queued track duration */
    uint64_t packets_sanitized, pts_repaired; /* PKS-D31: packets cut or rewritten and times made up so far */
} huitzil_pks_state;

enum {
    HUITZIL_PKS_VIDEO=1, HUITZIL_PKS_AUDIO=2, HUITZIL_PKS_H264=1, HUITZIL_PKS_HEVC=2, HUITZIL_PKS_AV1=3,
    HUITZIL_PKS_VP9=4, HUITZIL_PKS_MPEG2=5, HUITZIL_PKS_VC1=6, HUITZIL_PKS_MPEG4=7, HUITZIL_PKS_AAC=16,
    HUITZIL_PKS_AC3=17, HUITZIL_PKS_EAC3=18, HUITZIL_PKS_DTS=19, HUITZIL_PKS_TRUEHD=20, HUITZIL_PKS_FLAC=21,
    HUITZIL_PKS_OPUS=22, HUITZIL_PKS_VORBIS=23, HUITZIL_PKS_MP3=24, HUITZIL_PKS_MP2=25, HUITZIL_PKS_ALAC=26,
    HUITZIL_PKS_PCM=27, HUITZIL_PKS_PCM_BLURAY=28, HUITZIL_PKS_DVD_SUB=48, HUITZIL_PKS_DVB_SUB=49, HUITZIL_PKS_PGS=50,
    HUITZIL_PKS_SRT=51, HUITZIL_PKS_ASS=52, HUITZIL_PKS_WEBVTT=53
};
enum { HUITZIL_PKS_SUBTITLE=3, HUITZIL_PKS_OTHER=4 };
enum { HUITZIL_PKS_NOT_READ=1 };
enum { HUITZIL_PKS_HLS=1, HUITZIL_PKS_MKV=2, HUITZIL_PKS_MP4=3, HUITZIL_PKS_TS=4, HUITZIL_PKS_AVI=5 };
enum {
    HUITZIL_PKS_INT_LE=1, HUITZIL_PKS_INT_BE=2, HUITZIL_PKS_FLOAT_LE=3, HUITZIL_PKS_FLOAT_BE=4, HUITZIL_PKS_UNSIGNED=5
};
enum {
    HUITZIL_PKS_NONE=0, HUITZIL_PKS_LENGTH_1=1, HUITZIL_PKS_LENGTH_2=2, HUITZIL_PKS_LENGTH_4=4,
    HUITZIL_PKS_ANNEX_B=8, HUITZIL_PKS_ADTS=16
};
enum { HUITZIL_PKS_KEY=1, HUITZIL_PKS_CORRUPT=2 };
enum { HUITZIL_PKS_PROGRESSIVE=1, HUITZIL_PKS_TOP_FIRST, HUITZIL_PKS_BOTTOM_FIRST, HUITZIL_PKS_INTERLACED };
enum {
    HUITZIL_PKS_WIDTH=1, HUITZIL_PKS_HEIGHT=2, HUITZIL_PKS_FPS=4, HUITZIL_PKS_SAR=8, HUITZIL_PKS_FIELD_ORDER=16,
    HUITZIL_PKS_ROTATION=32, HUITZIL_PKS_COLOR=64, HUITZIL_PKS_FULL_RANGE=128, HUITZIL_PKS_MASTERING=256,
    HUITZIL_PKS_LIGHT=512, HUITZIL_PKS_SAMPLE_RATE=1024, HUITZIL_PKS_CHANNELS=2048, HUITZIL_PKS_BITS=4096,
    HUITZIL_PKS_FOURCC=8192, HUITZIL_PKS_FIRST_KEYFRAME=16384
};

/* Video uses HUITZIL_PKS_NONE (AV1, VP9, MPEG-2, VC-1, MPEG-4), a 1, 2 or 4 byte length prefix or Annex B (8).
 * HUITZIL_PKS_ADTS means every AAC packet includes its ADTS header.
 * For ADTS, extradata is NULL and extradata_size is zero. Other audio uses HUITZIL_PKS_NONE.
 * File extradata is STREAMINFO (34 bytes) for FLAC, a complete alac box for ALAC,
 * OpusHead for Opus, Xiph-laced headers for Vorbis, VobSub index text for DVD,
 * page ids for DVB, script header for ASS and header bytes if present for WebVTT.
 * DTS, TrueHD, MP3, MP2, PCM, PGS and SRT need no setup.
 * Zero-based tracks. Borrowed bytes survive until last release. Check valid bits.
 * Width and height in pixels, sample rate in Hz, fps and SAR as ratios.
 * Times in ticks of tb_num/tb_den seconds, INT64_MIN if unknown. */
typedef struct huitzil_pks_track {
    uint32_t struct_size, kind, codec, packaging, tb_num, tb_den;
    int64_t start; /* first audible sample or picture in file, first queued packet for HLS */
    const uint8_t *extradata;
    uint64_t extradata_size;
    uint32_t valid, width, height, fps_num, fps_den, sar_num, sar_den, field_order, rotation; /* clockwise degrees for display */
    uint32_t primaries, transfer, matrix, full_range; /* CICP including unspecified 2, then independent boolean */
    uint16_t mastering_xy[8]; /* R,G,B,white x/y pairs in 0.00002 */
    uint32_t max_luminance, min_luminance; /* 0.0001 cd/m2 */
    uint32_t max_cll, max_fall; /* cd/m2 */
    const uint8_t *dolby_vision; /* raw container record */
    uint64_t dolby_vision_size;
    uint32_t sample_rate, channels; /* for HE-AAC the output rate */
    uint32_t bits_per_sample, pcm, flags, fourcc; /* bits: lossless sound only; fourcc: LE 4-byte tag (HUITZIL_PKS_FOURCC) */
    const uint8_t *first_keyframe; /* first video keyframe payload when primed (HUITZIL_PKS_FIRST_KEYFRAME) */
    uint64_t first_keyframe_size;
} huitzil_pks_track;

typedef struct huitzil_pks_packet {
    uint32_t struct_size, track, flags;
    int64_t pts, dts, duration; /* track ticks, INT64_MIN if unknown */
    uint8_t *data; /* writable, aligned to 64 with 64 zero bytes after payload */
    uint64_t size;
    void *token; /* empty packets have NULL data and token */
    const uint8_t *new_extradata; /* apply before decoding, borrowed until next read, seek or last release */
    uint64_t new_extradata_size;
    uint32_t trim_start, trim_end; /* samples to discard */
    uint64_t reserved[2];
} huitzil_pks_packet;

/* Files
 *
 * Rust file_source returns one reference. wait_open does the work on the
 * calling thread. File order includes NOT_READ tracks (codec zero if unknown).
 * Sound the library can't describe stays an AUDIO track with codec zero and
 * NOT_READ, so audio ordinals match the file. If no readable sound is left,
 * opening returns HUITZIL_PKS_E_UNSUPPORTED.
 * zero_us is the first picture or audible sample, unknown for HLS.
 * If the index and the header say enough, wait_open doesn't wait for the place
 * it starts from. landed_us then comes from the index, and connection errors
 * there come from read. If the index of a file is wrong, the packets begin at
 * another keyframe close by.
 * If the index of an MKV has yet to arrive, wait_open doesn't wait for it
 * either. landed_us and list_position_us are then unknown, and a thread looks
 * up the place meanwhile. The first video packet is the keyframe it starts at.
 * list_position_us is landed_us minus zero_us for files. File seeks ignore
 * tolerance and go back to a video keyframe. Interrupt also stops a file seek.
 * Files have no queue, and no other worker than this. create is HLS only, unsupported without hls.
 *
 * Threads
 *
 * Hold a reference throughout each call. Serialize read and seek with each other.
 * Other calls may run concurrently. Only wait_open, read and seek may block.
 * interrupt_read(1) makes read return HUITZIL_PKS_E_INTERRUPTED without consuming a
 * packet. Call interrupt_read(0) to resume reading.
 *
 * Opening and seeking
 *
 * create copies the inputs and returns one reference. If it fails, the worker
 * never calls released. Repeated calls to wait_open return the same result.
 * Until opening succeeds, window, track, read and seek return HUITZIL_PKS_E_ARG.
 * Seek targets use packet clock microseconds. A seek may land early within
 * the requested tolerance. HUITZIL_PKS_E_NOT_LISTED preserves playback. Other seek
 * errors persist until a successful seek.
 *
 * Live lists
 *
 * HUITZIL_PKS_LIVE allows segments to leave the list. With start_us zero,
 * join a rolling list at EXT-X-START or three target durations from the end.
 * list_position_us still counts from the first segment listed at open.
 * window gives the listed interval on the packet clock. After
 * HUITZIL_PKS_E_BEHIND_WINDOW seek to oldest_us or live_us. Earlier targets
 * land at the first playable place. Reopen on HUITZIL_PKS_E_NOT_CONTINUATION
 * (restart or track change). Without LIVE these errors give E_UNSUPPORTED.
 *
 * While the queue is full or playback is behind, LIVE refreshes an unfinished
 * list once per target duration (250 ms to 5 s). Failed refreshes leave the
 * queue and status alone, except for a restart.
 *
 * Errors
 *
 * open and read on the network return -1 on interruption or a lower value
 * on failure. A request that returns -1 without an interrupt also fails.
 * Outside idle refreshes, network failure stops loading until a seek. net_error holds the host code.
 * With Rust list_source there are no callbacks. net_error is then an HTTP status, or a reason HUITZIL_HTTP_*
 * of huitzil.h as a negative number.
 *
 * state.status is zero while loading. It shows the final status immediately.
 * read delivers queued packets before returning that status. HUITZIL_PKS_E_DATA may
 * be recoverable. HUITZIL_PKS_END follows at least one packet since opening or seeking.
 * HUITZIL_PKS_END_EMPTY means there were none.
 *
 * Closing
 *
 * cancel discards queued packets and wakes all waiters. From then on,
 * wait_open, window, track, read and seek return HUITZIL_PKS_E_CANCELLED.
 * The last release cancels automatically. Neither call joins the worker.
 * Keep ctx alive through released. The worker calls it exactly once after
 * closing every stream. It is the last callback.
 *
 * Memory
 *
 * Call free_packet once per non-NULL token. Any thread can do this, even
 * after released. Keep the library loaded until the worker has exited and
 * all packets have been freed.
 */
typedef struct huitzil_pks_api {
    uint32_t struct_size, version;
    int32_t (*create)(const char *uri, const huitzil_pks_net *, const huitzil_pks_config *, huitzil_pks_source **);
    int32_t (*wait_open)(huitzil_pks_source *, huitzil_pks_info *);
    int32_t (*track)(huitzil_pks_source *, uint32_t index, huitzil_pks_track *);
    int32_t (*read)(huitzil_pks_source *, huitzil_pks_packet *);
    int32_t (*seek)(huitzil_pks_source *, int64_t target_us, uint64_t tolerance_us, int64_t *landed_us);
    void (*state)(huitzil_pks_source *, huitzil_pks_state *);
    void (*interrupt_read)(huitzil_pks_source *, int32_t on);
    void (*cancel)(huitzil_pks_source *);
    void (*retain)(huitzil_pks_source *);
    void (*release)(huitzil_pks_source *);
    void (*free_packet)(void *token);
    uint64_t reserved[2];
    /* Version 2 keeps the old prefix. Check struct_size >= sizeof(huitzil_pks_api)
     * before using window. Any thread, short lock only, no requests.
     * All HLS streams support it. Files return HUITZIL_PKS_E_UNSUPPORTED. */
    int32_t (*window)(huitzil_pks_source *, huitzil_pks_window *);
} huitzil_pks_api;

/* Static table, NULL unless version is 2. */
const huitzil_pks_api *huitzil_packet_source_get_api(uint32_t version);
#ifdef __cplusplus
}
#endif
#endif
