# Container × audio codec instruction matrix

Measures user-space CPU instructions per byte and per packet across MKV, MP4 and TS with 12 audio formats using `perf stat`. Instruction counts vary by under 0.5% between runs, making outliers (such as per-sample packetization or byte-by-byte header scans) stand out immediately.

## Usage

1. Build the `compare/ffmpeg` harness (`compare/ffmpeg/build.sh`).
2. Generate the clips from any film with at least two minutes of video and audio:

```sh
./make.sh /path/to/film.mkv /path/to/work-dir
```

3. Run the matrix for HuitzilAV (`huitzil`) or FFmpeg (`ffmpeg`):

```sh
./run.py /path/to/work-dir /path/to/compare-bin huitzil
./run.py /path/to/work-dir /path/to/compare-bin ffmpeg
```
