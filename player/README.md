<!-- SPDX-License-Identifier: MPL-2.0 -->
# HuitzilAV audio test player

Use `huitzil-player` on Linux to listen to a file or HTTP stream, try seeks and track
changes, or check playback without a sound device. It has its own Cargo workspace.
Building HuitzilAV alone requires no SDL installation.

## Build and run

Install a current stable Rust toolchain, a C toolchain, pkg-config and SDL3 development
files (for example, `SDL3-devel` on Fedora or `libsdl3-dev` on Debian). Run these commands
from the player directory.

```sh
cargo build --release
cargo run --release -- ../test-media/open/avc.mp4
cargo run --release -- --hidden --report --play 'wait 0.4; go 1; pause 0.2; skip -0.5; wait 0.5' ../test-media/open/avc.ts
cargo run --release -- --hidden --fast --report ../test-media/open/tone.flac
```

```text
huitzil-player [--track ID] [-H 'Name: value']... [--play SCRIPT] [--hidden [--fast]] [--report] INPUT
```

Give a filename or HTTP(S) URL. HuitzilAV detects the container, including HLS.
For a master playlist the player picks the first variant. It plays the available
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

## Controls

With a terminal on standard input, press space to pause or resume, left or right
to skip 10 seconds, and down or up to skip 60 seconds. Press `a` for the next
decodable track, `i` to print the current numbers to standard error and `q` to quit.
Ctrl-C stops playback. Keys are disabled for scripts and nonterminal input.

`--play` starts a script at the first sound and stops at its end or at end of input.
Separate commands with a semicolon. Times are in seconds and may have decimals.
`wait 5` lets playback run for five seconds of wall time. `pause 1` pauses for
one second. `skip -10` goes back ten seconds and `go 60` goes to minute one.
`track 3` switches tracks at the current position. Consecutive seeks without a
wait resolve to one target. `quit` ends the script.

`--hidden` uses SDL's dummy audio driver. If its timer falls behind, the player
also reads overdue frames from SDL's converter and discards them. `--hidden --fast`
skips SDL and counts decoded frames immediately. It cannot run scripts.

## Report

`--report` writes one JSON object to standard output when playback finishes.
On playback failure some fields may still be zero or empty.

| Field | Meaning |
| --- | --- |
| `codec`, `rate`, `channels` | Selected codec and last output sample rate in Hz and channel count |
| `first_sound_ms` | Milliseconds from starting the session until the first samples reach the output, or null if none did |
| `wall_seconds` | Monotonic wall time since the first submission after the last seek or start, excluding pauses and empty waits. Zero in fast mode |
| `played_seconds` | Total sample time consumed, including replacement silence, excluding pauses, discarded pre-roll and queued audio |
| `position` | Seconds since the start of the film, measured from the end of submitted audio minus frames still queued in SDL, respecting timestamp changes |
| `underruns`, `underrun_seconds` | Number and total duration of empty audio waits during playback |
| `jumps` | Packet timestamps more than 100 ms from the expected sample time. Playback follows the new timestamp |
| `damaged_packets` | Decode failures. Silence replaces the packet duration, using the previous frame count if duration is missing |
| `skips` | Completed seeks, including track changes. Each has target `asked` and first submitted time `landed` in seconds, and `sound_ms` from request to submission |
| `queue_bytes`, `queue_seconds` | Independent high-water marks for compressed packet payloads and buffered time. The reader limits these to 64 MiB and 10 seconds |
| `cpu_seconds` | Process user and system CPU time combined |
| `peak_kib` | Peak resident memory in KiB |

The reader discards unselected packets. The decoder feeds SDL in chunks of at most
50 ms while its queue contains at most 200 ms. The clock counts frames SDL takes
from the stream, before any extra latency in the hardware.

Exit codes are 0 for success, 1 for invalid arguments, 2 for an input or audio
device that cannot open, 3 for a playback or read error and 4 for no decodable
audio on the requested track or input.

## Checks

Install Python 3 for the JSON checks, cargo-nextest and cargo-deny. The tests use
repository fixtures, generated in-memory PCM and a loopback HTTP server. They
need neither speakers nor access to external media.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo nextest run
cargo deny --config ../deny.toml check
```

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
and hash each 23,040-byte or 46,080-byte frame separately. The sync clip
uses 5.25 seconds of blue at 1920×1080 and 24 fps with a 48 kHz sine wave,
encoded as H.264 and FLAC.
