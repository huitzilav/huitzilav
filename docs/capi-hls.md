# HLS in the C interface

For HTTP and HTTPS without your own network code, use [`huitzil_open_http`](capi.md#files-from-the-network)
with capability `http_hls`. The callback interface below lets an app supply its own transport.

This page is part of [the C interface](capi.md), ABI 1.21. The library parses the playlist, picks segments, demuxes and seeks. The host does all the
fetching, so its login headers, connection pool and cancelling stay in one place.

## What the host does

1. It fills a `huitzil_hls_io` with callbacks and calls `huitzil_open_hls` with the playlist's address.
2. From then on the handle is an ordinary one: the same track, packet, seek, interrupt, diagnostics and destroy calls as for a file.

The declarations below are taken from [the header](../crates/huitzil-capi/include/huitzil.h). The host guide has
[an example](host-guide.md#c-callbacks-for-hls).

```c
enum { HUITZIL_FORMAT_HLS = 13 };
enum { HUITZIL_E_NOT_READY = -10, HUITZIL_E_NO_MEDIA = -11, HUITZIL_E_BEHIND_WINDOW = -12 };
enum { HUITZIL_HLS_PLAYLIST = 1, HUITZIL_HLS_INIT, HUITZIL_HLS_MEDIA };
enum { HUITZIL_HLS_SEPARATE_AUDIO = 1 };
enum { HUITZIL_HLS_UNCHANGED = 1 };          /* open result, playlist reloads only */
enum { HUITZIL_HLS_ENDED = 1, HUITZIL_HLS_ROLLING = 2 };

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
    uint64_t reserved[3];
} huitzil_hls_info;

typedef struct huitzil_hls_window {
    uint32_t struct_size, flags;
    int64_t oldest_us, newest_us, live_us;
    uint64_t dropped;                   /* segments that left the front of the list since open */
    uint64_t reserved[3];
} huitzil_hls_window;

int32_t huitzil_hls_get_window(huitzil_handle *, huitzil_hls_window *);
int32_t huitzil_hls_refresh(huitzil_handle *);
int32_t huitzil_open_hls(const char *playlist_uri, const huitzil_hls_io *, const huitzil_allocator *,
                    const huitzil_config *, huitzil_handle **);
int32_t huitzil_hls_get_info(huitzil_handle *, huitzil_hls_info *);
int32_t huitzil_hls_set_seek_tolerance(huitzil_handle *, uint64_t tolerance_us);
```

## Callback rules

- **`open`** starts one request and returns 0, or a negative value on failure.
  - It should return once the request is **sent**, without waiting for the response. A failure may then show up in the first `read_at`.
    This lets the init segment and the first media segment load at the same time. Waiting costs one round trip per fMP4 open.
  - Playlists are the exception: when a redirect is followed, `open` waits for the final address and reports it in `uri`, because
    segment addresses are relative to it. This also applies to reloads. Earlier versions ignored the reported address on reload.
  - A byte range is part of the request. Stream offset 0 is the first byte of the range.
- **`read_at`** follows the `huitzil_io` contract: short reads are fine, 0 is the end, negative is an error. Without `HUITZIL_IO_SEEKABLE` the
  offsets only go forward, without gaps.
- **`close`** is called exactly once for every successful `open`, also after an interrupt, an error, a caught panic or destroy. At most
  one init and one media stream are open at a time. A host should cancel what is still loading.
- **`upcoming` must return at once.** It names the one media segment likely to be opened next, so the host can start it in the background.
  A newer call replaces an older one. The host matches address and range before it uses what it prepared. There is no call that withdraws
  a hint: the host drops its last one after `huitzil_destroy`.
- **`abort`** is polled as for files, before and after `open` and `read_at`.
- All callbacks run on the thread that is inside the library call. They must not call the library again, except for `huitzil_interrupt`. The
  library starts no threads and never sleeps.

As for files, a blocked callback can't be broken by the library: the host cancels its own request when it calls `huitzil_interrupt`.

## Playlists

- **The library asks for the playlist through `open`,** like any other resource, instead of taking its bytes. One path then covers the
  first load, the variant behind a master playlist and reloads. A host that already has the bytes serves them from memory.
- **Master playlists** must have one distinct variant address. Several qualities return `HUITZIL_E_UNSUPPORTED`.
- **Separate sound** requires `hls_separate_audio` (ABI 1.18, 65554). HTTP follows it automatically.
  For callbacks set `HUITZIL_HLS_SEPARATE_AUDIO` in `huitzil_hls_io.flags`, or the call returns `HUITZIL_E_UNSUPPORTED`.
  With this flag the open stream limits, hint replacement and reload timing apply per list.
  Check `request.list` on opens and hints. Zero identifies the master and picture, one identifies sound.
  The first variant’s audio group supplies the first DEFAULT, then the first AUTOSELECT, then the first entry.
  There is no manual choice or switching. Sound must be in TS or fragmented MP4.
  One handle reports both sets of tracks and their common window. List counts, durations and start come from the picture.
  Both lists must end for ENDED. While one list has nothing new, the other goes on for one target duration.
  Meanwhile the waiting list is requested again after every half target duration of packets, not with each one. If sound is late after a seek, read again after NOT_READY.
  After a seek the first sound can be up to 100 ms, or one packet if that is longer, behind the picture (HLS-D42). Its times are exact, so play it at its time.
- **Growing playlists** (for example Silo's streams with copied video): the library reloads when it needs a segment that isn't listed yet. If there is nothing
  new, the call returns `HUITZIL_E_NOT_READY`. This is not the end and not a failure: the host waits and calls again. To limit the request
  rate, `open` may answer `HUITZIL_HLS_UNCHANGED` without asking the server. Reloads ask for the media playlist's final address, the one its segment
  addresses are relative to.
- **Empty runs** without a map are skipped. Opening an ended list with only byte-free runs returns `HUITZIL_E_NO_MEDIA`.
  A seek into an empty tail lands at the estimated segment start and reads end immediately.
- **Seeks near the end of a growing list:** a seek past the listed end reloads the list once. If the target is still not listed, it returns
  `HUITZIL_E_NOT_READY` and playback stays where it was. A seek close to the end lands on the best keyframe already found (HLS-D21, HLS-D22).
- **Encrypted streams** are out of scope and return `HUITZIL_E_UNSUPPORTED`.
- Addresses never appear in diagnostics or errors (HLS-D05).

## Live lists

Check `huitzil_has_capability("hls_live")` (ABI 1.17, 65553). Live TV needs one quality.
A list rolls when it drops segments, or starts without a playlist type at a positive media sequence. ENDLIST clears the rolling flag.

- **Start.** Open normally to join three target durations before the end, or at EXT-X-START when present.
  The media list takes precedence over the master. A nonnegative start hint wins over both, even at zero.
- **Show the window.** Set `struct_size` and call `huitzil_hls_get_window`. This makes no requests. Show the interval from
  `oldest_us` to `newest_us` on the packet clock. The latter is an estimated end. Use `live_us` for a Go live button.
  It follows a negative EXT-X-START or the default delay. Check `HUITZIL_HLS_ROLLING` and `HUITZIL_HLS_ENDED` in `flags`.
  The original `start_us` stays fixed, but can't be reached any more once `dropped` is above zero. The listed duration and segment count cover the current window.
- **Pause.** Call `huitzil_hls_refresh` to update the display or on return. It keeps the reader in place and returns OK even when
  too early or unchanged. The callback host controls request timing. Wait one target duration from the previous request start,
  half that after an unchanged list. The built-in HTTP transport does this automatically.
- **Resume.** Read on to use buffered packets and any old segments still available. A rolling seek refreshes first.
  Seeking too far back lands at the first playable listed segment. The following results tell the app what to do.

| Result | Action |
|---|---|
| `HUITZIL_E_NOT_READY` | Nothing new yet. Wait and retry. |
| `HUITZIL_E_BEHIND_WINDOW` | Get the window and seek to `oldest_us` or `live_us`. Reads keep returning this result until a seek succeeds. |
| `HUITZIL_E_NOT_CONTINUATION` | The channel restarted or its tracks changed. Open it again. |
| `HUITZIL_E_IO` | Check `http_status` for HTTP. A 404 can mean a missing segment or list. A 410 on the list is reported even if a segment failed first. Then open the address again. |

HTTP retries a 503 within the configured retry time. After a long gap, missing durations are estimates based on the target duration.

## How the existing calls behave

| Call | On an HLS handle |
|---|---|
| `huitzil_has_capability("hls")` | 1 when built with the `hls` feature (on by default) |
| `huitzil_probe` | Returns `HUITZIL_FORMAT_HLS` for a playlist |
| `huitzil_open` | `HUITZIL_E_UNSUPPORTED` for a playlist: it has no way to fetch segments |
| `huitzil_open_hls` config | `format` must be 0 or `HUITZIL_FORMAT_HLS`. See [Start hint](#start-hint) for `start_time_us` |
| `huitzil_format_info` | `seekable` 1. Duration is the listed sum once the list is complete, otherwise unknown |
| `huitzil_read_packet` | As for files. After `HUITZIL_E_IO`, calling again resumes at the failed byte (HLS-D17). With the library's own network, a segment that was cut first goes on by itself for up to `retry_ms` (HTTP-D116). `pos` is `UINT64_MAX`, since no single file exists |
| `huitzil_seek` | `HUITZIL_OK` with the landing time, never `HUITZIL_NEEDS_REOPEN` |
| `huitzil_resume` | `HUITZIL_E_UNSUPPORTED` |
| Chapters and attachments | None |
| `huitzil_take_diagnostics` | For `HLS-*` rules `offset` is the segment's sequence number |
| `huitzil_counters` | Counts `read_at` calls and bytes, playlists included |

- **Clock.** Packet times pass through unchanged, and seek targets use the same clock. It may not start at zero: Silo for example adds
  10 s in TS segments and nothing in fMP4. `huitzil_hls_get_info` reports `start_us`, so a host can show time from zero. The call is a pure lookup.
  Its other fields reflect the latest reload.
- **Track changes** at a discontinuity (HLS-D12) return `HUITZIL_E_NOT_CONTINUATION`.

## Limits

- **Memory per list:** the init segment is cached up to 1 MiB, a playlist is at most 16 MiB, and a seek holds at most 32 MiB of packets.
  What the host loads ahead (one segment) comes on top.
- **Copies:** payloads go into the host's packet memory as for files. The C layer adds no copy.
- **Threads:** none in the library. The host needs one background request for `upcoming`.

## Start hint

Check `huitzil_has_capability("hls_start_hint")`, set `HUITZIL_START_HINT` and give `start_time_us` relative to the first listed segment (HLS-D28).
After open, get `huitzil_hls_info` and seek to `start_us + start_time_us`.

- A position in the first continuous run can open directly, including in the first playable segment. The library then has the landing ready
  for that seek, and reading without a seek starts there.
- A positive hint can override `EXT-X-START`. Outside rolling lists, zero honours a tag behind the start and preserves ordinary playback until a seek. Negative hints open normally.
- `start_us` stays fixed for the handle. It is exact for segment zero. For later segments it is estimated from the listed durations before them,
  including gaps.

## Seek tolerance

A seek normally scans on to find the last keyframe before the target. A player that starts at the landing anyway can accept an earlier keyframe
and save that download.

Check `huitzil_has_capability("hls_seek_tolerance")` and set `HUITZIL_SEEK_TOLERANCE` in `huitzil_config.flags` with the full 56-byte config.
`seek_tolerance_us` then accepts a keyframe of the main track at most that many microseconds before the target (HLS-D29, CAPI-D19).
Zero preserves the usual scan. Values above `INT64_MAX` count as `INT64_MAX`. The tolerance applies to hints, `EXT-X-START` and later seeks
until it is changed. Other formats ignore it.

To change it, check `huitzil_has_capability("hls_set_seek_tolerance")` or `huitzil_abi_version() >= 65545` (ABI 1.9) and call
`huitzil_hls_set_seek_tolerance` outside callbacks (CAPI-D20). It uses the same cap, keeps buffered packets, makes no requests and leaves interrupts
untouched. A buffered hint serves targets from the landing through the hint. If tolerance alone stopped that scan, a smaller tolerance
forces a fresh scan on the next seek. A proven landing remains reusable.

## Decoder configuration

A stream can switch to another decoder configuration after a break in the list. The first packet that needs it carries side data of kind
`HUITZIL_NEW_EXTRADATA` (since ABI 1.10). Apply it before decoding that packet, also after seeks. Copy the bytes if they are needed beyond the next read, seek
or destroy.

- Track info remains the snapshot from open.
- A disabled track keeps only its latest configuration. It is reported on delivery if it differs from the one the host last got.
- A change between Annex B and length-prefixed video returns `HUITZIL_E_NOT_CONTINUATION`.
- Video in TS never reports a new configuration, since its headers are in the packets.
