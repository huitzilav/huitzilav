# huitzil-probe

Run `cargo run -p huitzil-probe -- [options] <file-or-url>` from the workspace.

```sh
cargo run -p huitzil-probe -- crates/huitzil-container/tests/fixtures/tiny_h264_aac.mp4
cargo run -p huitzil-probe -- --decode excerpt.wav --track 1 --seek 5 --duration 10 concert.mkv
cargo run -p huitzil-probe -- --seek 1 --packets 5 --json clip.mkv
cargo run -p huitzil-probe -- --stats --packets --duration 2 https://example.org/index.m3u8
```

The probe detects the format from the first 4 KiB. Use `--format` to override that:
`mp4`, `mkv`, `ts`, `hls`, `rawaudio`, `flac`, `ogg`, `wav`, `avi`, `srt`, `webvtt`, `ass` or `sup`.
An HLS master lists variants in playlist order and selects the first (index 0),
with its sound if that has a playlist of its own.
Media playlists use their existing segments.

By default the probe shows tracks, known duration and opening diagnostics.

Use `--decode FILE` to write the first audio track to a new 32-bit floating-point WAV file.
Use `--track ID` with the id from the track listing to choose another. PCM, FLAC, ALAC, MP1, MP2, MP3, Vorbis and Opus are supported.
The output needs a seekable file for the final sizes. Existing files are refused.
`--seek` skips earlier audio using packet timestamps when available. `--duration` limits the number of output frames.
Damaged audio packets become silence for their duration and the probe reports their count on stderr.
A format change or the RIFF size limit stops export with an error and leaves the completed audio in the file.

Use `--packets` separately from `--decode`. `--packets [N]` streams packets in both text and JSON with no default count cap.
`--duration SECONDS` stops at the first packet that reaches the limit relative
to the first timestamp after opening or seeking (PTS, falling back to DTS).
When a forward-only seek requires reopening, the probe reports the target,
prints a hint on stderr and skips packets unless you supply `--reopen-url TEMPLATE`.
For example, for a server that preserves timestamps:

```sh
cargo run -p huitzil-probe -- --progressive --seek 1.5 --packets 3 \
  --reopen-url 'https://example.org/movie.mkv?StartTimeTicks={ticks}&CopyTimestamps=true' \
  --reopen-timeline continues https://example.org/movie.mkv
```

The template uses the requested reopen time. Use `{us}` for microseconds,
`{ms}` for milliseconds rounded down, `{s}` for seconds with up to six
decimal places, or `{ticks}` for 100 ns ticks. Unknown placeholders are errors.
The default `--reopen-timeline starts-at` shifts timestamps starting at zero
by the reopen time. Use `continues` for timestamps on the original clock.

For MP4, Matroska and MPEG-TS, a successful resume keeps `needs_reopen=true`
in the seek report and adds `reopened=true` and `reopen_url` without userinfo,
query or fragment. Packet listing continues from the new response. The same fields
appear under `seek` in JSON. HLS handles its own seeks and never follows the
template. Ordinary local seeks also leave it unused.

HTTP requests connect directly by default and ignore proxy environment variables.
Use `--proxy URL` to route requests through an HTTP CONNECT proxy.

HTTP uses automatic mode. `--timeout SECONDS` caps each HTTP retry window and
connection timeout (default 15 seconds, minimum 0.001). This applies per
operation, including HLS requests. It does not limit total playback time.
Use `--progressive` for sequential access and repeat
`-H` or `--header 'Name: value'` for headers. The probe supplies headers to
HLS and reopen requests on the original input origin and omits input URLs and header values from reports.
`--stats` adds open and seek times and aggregate HTTP counters.
Use `--help` or `--version` for command information.

Exit codes are 0 for success, 1 for usage, 2 for open, resume or recognition failure,
and 3 for HTTP, read, seek or output failure.
