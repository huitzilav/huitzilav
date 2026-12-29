<!-- SPDX-License-Identifier: MPL-2.0 -->
# HuitzilAV test player

Use `huitzil-player` on Linux to play a file or HTTP stream, try seeks and track
changes, or check playback without a window or sound device. It has its own Cargo workspace.
Building HuitzilAV alone requires neither SDL nor VA-API.

## Build and run

Install stable Rust, a C toolchain, pkg-config, libclang and the development
files for SDL3, libva and GBM. On Fedora these include `SDL3-devel`, `libva-devel`,
`mesa-libgbm-devel` and `clang-devel`. On Debian use `libsdl3-dev`, `libva-dev`,
`libgbm-dev` and `libclang-dev`. The tested libva headers are 2.22. Newer
headers may be incompatible with cros-libva 0.0.12. Text subtitles need a font and the
settings of fontconfig, on a bare Debian `fonts-dejavu-core` and `fontconfig-config`.

Run these commands from the player directory.

```sh
cargo build --release
cargo run --release -- ../test-media/open/avc.mp4
cargo run --release -- --hidden --report --play 'wait 0.4; go 1; pause 0.2; skip -0.5; wait 0.5' ../test-media/open/avc.ts
cargo run --release -- --hidden --fast --report ../test-media/open/tone.flac
```

```text
huitzil-player [--track ID] [--subtitle ID] [-H 'Name: value']... [--play SCRIPT] [--no-picture] [--hidden [--fast [--pictures FILE]]] [--report] INPUT
```

Give a filename or HTTP(S) URL. HuitzilAV detects the container, including HLS.
For a master playlist the player picks the first variant, with its sound if that has a
playlist of its own. It plays the available
playlist and stops at its end. A seek on a forward-only source may reopen the
input and decode from the beginning. Repeat `-H` for more headers. The player
supplies them to HLS requests of the same origin and omits input names, URLs,
titles and headers from its output. Command-line arguments may still appear in
shell history and process listings.

The first decodable default audio track wins, then the first decodable audio
track. Use the track ID shown by `huitzil-probe` with `--track`. The player uses
the built-in decoders and the Ruaac AAC adapter. Build with `--features fdk-aac` to also play
AAC in LATM, the low-delay kinds and xHE-AAC. See the [codec notes](../docs/known-issues.md)
before distributing a build with either. Dolby and DTS tracks have no decoder here.

## Picture and sound

The first video track plays through VA-API on hardware supporting its format
(H.264, HEVC, VP8 or VP9). Install the VA driver for the GPU and give the user
access to its render node. The window needs OpenGL ES 3 and EGL DMA-BUF import
with modifiers. Use `--no-picture` for audio alone. This needs no working VA
driver at runtime. If decoding or importing the picture fails, audio continues.
Pictures are decoded with [a copy of `cros-codecs` 0.0.6](https://github.com/huitzilav/cros-codecs)
that has one fix. The original stops at most 4K HEVC films made with x265, because they
have more entry points per slice than it has room for
([issue 108](https://github.com/chromeos/cros-codecs/issues/108)).

After a decode error or panic, the player discards dependent pictures and
starts a new decoder at the next key frame. Three consecutive failures without
a decoded picture stop video. A stream that ends before producing a picture
after an error also fails. The diagnostic distinguishes an unsupported codec
from a decoder failure.

SDL displays the film in a resizable window with the track's pixel aspect ratio.
The shader handles BT.601, BT.709 and BT.2020, limited or full range. HDR10 and HLG are fitted to an SDR screen
with the curve from Report ITU-R BT.2390, where 203 cd/m² is white. The brightest light comes from the film's
MaxCLL or its mastering display. If neither is known, the player assumes 4,000 cd/m², and always 1,000 for HLG. On
seven real scenes the picture was on average 6 of 255 steps away from FFmpeg's `libplacebo` filter with the same curve,
which measures every picture instead. Strong colours such as fire stay redder. The player ignores HDR10+ and Dolby
Vision metadata, so films in profile 5 show wrong colours.

Sound drives the clock. With video enabled, leading gaps and forward timestamp
jumps in sound are filled with silence. The player treats differences of up to
2 ms between packets as timestamp rounding. Without decodable sound, the monotonic
clock starts at the first picture. Seeking discards earlier queued work, restarts
the decoder at a key frame and shows the first picture at or after the target,
even while paused. H.264 and HEVC pictures before the target that no other picture
refers to are not decoded.

## Subtitles

Subtitles start off. Use `--subtitle ID` with the track ID from `huitzil-probe`.
For example, try `huitzil-player --subtitle 2 ../test-media/open/lines.mkv`.
The player shows embedded PGS, DVD and DVB subtitles, SRT and WebVTT with their
styles and places, and the bare words of ASS. `huitzil-subtitles` draws them, with the letters
from [`ass-rs`](https://github.com/Zorro92/ass-rs) and the fonts of the system.

CEA-608 closed captions lie inside the video itself, so a file doesn't list them. Use `--subtitle cc1`
to `cc4`, for example `huitzil-player --subtitle cc1 ../test-media/open/captions.mkv`. When a channel
first appears in an HLS stream whose playlist has a name for it, the player prints the name and the
language. A caption track of its own in an MP4 file has an ID like other subtitles, and shows CC1.

After a skip, and when you switch subtitles on, a line that is already on the screen appears
too if the MKV file lists it in its index. Captions are missing until the next one comes.

They are drawn up to two seconds ahead on a thread of their own, so a slow one never
holds up the film. The first text needs up to a quarter of a second for finding the
fonts. [Known issues](../docs/known-issues.md#drawing-subtitles) lists what is missing.

## Controls

In the window or a terminal, press space to pause or resume, left or right
to skip 10 seconds, and down or up to skip 60 seconds. Press `a` for the next
decodable audio track, `s` for the next subtitle track, then the captions found so far, then
off, `i` to print the current numbers to standard error and `q` to quit.
Press `f` for full screen. Closing the window or pressing Ctrl-C stops playback.
Terminal keys are disabled for scripts and nonterminal input.

`--play` starts a script at the first sound or picture and stops at its end or at end of input.
Separate commands with a semicolon. Times are in seconds and may have decimals.
`wait 5` lets playback run for five seconds of wall time. `pause 1` pauses for
one second. `skip -10` goes back ten seconds and `go 60` goes to minute one.
`track 3` switches audio tracks at the current position. `subtitle 3` selects
subtitle track 3 and seeks to the current position. `subtitle cc3` does the same for
captions, `subtitle next` does what `s` does, and `subtitle off` removes them.
Consecutive seeks without a wait resolve to one target. `quit` ends the script.

`--hidden` uses SDL's dummy video and audio drivers. If its timer falls behind, the player
also reads overdue frames from SDL's converter and discards them. `--hidden --fast`
skips real-time scheduling and counts all decoded pictures without drawing. It cannot run scripts.

## Report

`--report` writes one JSON object to standard output when playback finishes.
On playback failure some fields may still be zero or empty.

| Field | Meaning |
| --- | --- |
| `codec`, `rate`, `channels` | Selected codec and last output sample rate in Hz and channel count |
| `first_sound_ms` | Milliseconds from starting the session until the first samples reach the output, or null if none did |
| `wall_seconds` | Monotonic wall time since the first submission after the last seek or start, excluding pauses and empty waits. Zero in fast mode or without sound |
| `played_seconds` | Total sample time consumed, including replacement silence, excluding pauses, discarded pre-roll and queued audio |
| `position` | Seconds since the start of the film, measured from the end of submitted audio minus frames still queued in SDL, respecting timestamp changes. Uses the monotonic clock for silent video |
| `underruns`, `underrun_seconds` | Number and total duration of empty audio waits during playback |
| `jumps` | Packet timestamps more than 100 ms from the expected sample time. Playback follows the new timestamp |
| `damaged_packets` | Decode failures. Silence replaces the packet duration, using the previous frame count if duration is missing |
| `skips` | Seeks and track changes. `asked`, `landed` and `picture_time` are target, first audio time (or picture if silent), and first picture time in seconds. `sound_ms` and `picture_ms` measure request to first submission. Missing results are null |
| `video_codec`, `width`, `height`, `bits` | Selected video codec, visible dimensions in pixels and decoded bit depth |
| `first_picture_ms` | Milliseconds from session start to the first picture selected for display, or null |
| `damaged_pictures` | Video decode failures, including caught decoder panics. Packets skipped until the next key frame do not count |
| `pictures_shown` | Pictures presented, including simulated presentations in hidden mode |
| `pictures_dropped` | Pictures more than one frame behind the clock skipped because a newer picture was already due |
| `pictures_late` | Presented pictures more than half a frame behind the clock |
| `longest_gap_ms` | Longest wall-time gap between presentations within one seek generation, including pauses |
| `offset_ms` | Picture timestamp minus clock at presentation, in milliseconds. `median`, `p95` and `worst` rank by absolute offset and retain the sign. Fast mode has zero offset |
| `subtitle_codec` | Selected subtitle codec, `Cea608` for captions or null when off |
| `captions` | Channels found in the played video, for example `["CC1","CC3"]` |
| `subtitles_shown` | Changes to a new subtitle, including simulated ones in hidden mode. With overlapping lines each change of the set counts. A seek can show a subtitle again |
| `subtitle_late_ms` | Worst delay in milliseconds from the time of a subtitle to its presentation, excluding those already due at a seek target |
| `queue_bytes`, `queue_seconds` | High-water marks for queued packet bytes (including 256 bytes per packet for overhead) and buffered seconds on the fuller track |
| `cpu_seconds` | Process user and system CPU time combined |
| `peak_kib` | Peak resident memory in KiB |

One reader serves both tracks from one input until both have ten seconds
buffered or the queues reach 64 MiB together. Uneven interleaving can take
one track past ten seconds. Only if the next packet cannot fit and a decoder
is waiting on an empty queue does the reader split. The waiting track continues
at the current cursor. The second cursor replays the backed-up track from the
last seek, skipping packets already consumed. This frees room for both tracks
and can cost extra HTTP traffic. The next seek returns to one cursor.
At most four finished pictures wait for presentation.
The main thread feeds SDL in chunks of at most
50 ms while its queue contains at most 200 ms. The clock counts frames SDL takes
from the stream, before any extra latency in the hardware. For picture timing
only, the player advances between device updates by at most the length of the
last block consumed. This clock never moves backwards between seeks and stops
on pause or an empty audio buffer. Audio position and drift measurements still
use the actual frames taken by SDL.

Exit codes are 0 for success, 1 for invalid arguments, 2 for an input or audio
device that cannot open, 3 for a playback or read error and 4 for no playable
track, a missing audio track ID, a subtitle ID that does not name a subtitle track, or
captions in a video that can't have any.
Selecting a track with an unsupported codec still lets the picture play silently.

## Checks

Install Python 3 for the JSON checks, cargo-nextest and cargo-deny. The tests use
repository fixtures, generated in-memory PCM and a loopback HTTP server. They
need neither speakers nor access to external media. Picture tests skip if
VA-API cannot open a display.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo nextest run
cargo deny --config ../deny.toml check
```

## Playback over slowed lines

`lines.py` plays films from a real nginx over the kernel's own TCP with a set delay and speed, and checks
the player's numbers. It uses [testing/servers](../testing/servers/README.md), which lists what has to be
installed and the folders `WWW`, `WORK` and `CERT`. It also needs `ffmpeg` with `libx264`, `ffprobe` and VA-API.

```sh
cargo build --release
./lines.py make    # two films of one minute, 1080p with 7 Mbit/s, about 110 MB in $WWW
./lines.py play    # about 40 s
```

Each film plays, skips to two places, skips on twice at once, and plays again, on three lines:

| Line | Round trip | Speed |
| --- | --- | --- |
| `near` | 10 ms | 100 Mbit/s |
| `far` | 120 ms | 100 Mbit/s |
| `tight` | 50 ms | twice what the film needs |

A run fails if the sound runs dry, a picture takes too long after the start or a skip, no new picture comes for
250 ms, sound and picture drift apart, or anything is damaged or missing. The exit code is then 1. Other films in
`$WWW`, lines, speeds and scripts can be given: `./lines.py play --help`. On a line slower than the film every run has to
fail, which shows that the checks work: `./lines.py play --lines tight --rate 6`.

## Picture comparisons

`--hidden --fast --pictures FILE` creates a new text file. Each line has the
picture time in seconds and a 64-bit FNV-1a checksum in hexadecimal, in display
order. The checksum covers the visible Y rows followed by interleaved UV rows
in NV12 for 8 bits or P010LE for 10 bits. It excludes pitch padding. Only this
comparison mode reads decoded pixels back from the driver.

The short comparison fixtures use FFmpeg's `testsrc2=s=160x96:r=12:d=1`,
a six-frame GOP and bitexact flags. The encoders are libx264, libx265 (8-bit
and 10-bit) and libvpx-vp9. To make each reference, decode the stored clip
with `ffmpeg -i INPUT -pix_fmt nv12 -f rawvideo -` (use `p010le` for Main 10)
and hash each 23,040-byte or 46,080-byte frame separately. The rows clip is
160×576 in HEVC with `-x265-params ctu=16:wpp=1`, which gives each slice 35 entry
points, and has frames of 138,240 bytes. The sync clip
uses 5.25 seconds of blue at 1920×1080 and 24 fps with a 48 kHz sine wave,
encoded as H.264 and FLAC. The gap clip pairs 1.5 seconds of black video at
160×96 and 12 fps with 48 kHz PCM. The FFmpeg audio filter
`aselect='not(between(t,0.5,0.56))'` removes 64 ms of samples while preserving
the timestamps of the remaining packets.
