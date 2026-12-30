# Container × audio codec instruction, seek & RSS matrix

Measures user-space CPU instructions per byte, instructions per packet, peak RSS (`VmHWM` delta), and 8-point seek latency/instructions across MKV, MP4, fragmented MP4 (`fmp4`), TS, and AVI with 12 audio formats using `perf stat`. Instruction counts vary by under 0.5% between runs, making outliers (such as per-sample packetization, byte-by-byte header scans, or linear seeks) stand out immediately.

## Usage

1. Build the `compare/ffmpeg` harness (`compare/ffmpeg/build.sh`).
2. Generate the clips from any film with at least two minutes of video and audio:

```sh
./make.sh /path/to/film.mkv /path/to/work-dir
```

3. Run the matrix for HuitzilAV (`huitzil`) or FFmpeg (`ffmpeg`) (pass `--no-seeks` to run only the full-read table):

```sh
./run.py /path/to/work-dir /path/to/compare-bin huitzil
./run.py /path/to/work-dir /path/to/compare-bin ffmpeg
```
