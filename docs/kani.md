# Kani Model Checker Trial

This document records the Kani (`kani-verifier` 0.68.0 / CBMC 6.11.0) trial on this workspace.
All proof harnesses live in `#[cfg(kani)] mod kani_proofs` modules next to the functions they check, so normal builds,
tests, clippy, and fuzzing are untouched.

## Setup

Install the small CLI wrapper, then point `KANI_HOME` (and `RUSTUP_HOME` if `~/.rustup/toolchains` is on a different
filesystem than `~/.rustup/tmp`) at a directory with room for it before running setup:

```bash
cargo install --locked kani-verifier
export KANI_HOME="<directory>/kani"
export RUSTUP_HOME="$KANI_HOME/rustup"
cargo-kani setup
```

Optionally symlink `~/.kani -> "$KANI_HOME"` so default invocations find the same install.

## Running harnesses

Run a single harness:

```bash
export KANI_HOME="<directory>/kani"
export RUSTUP_HOME="$KANI_HOME/rustup"
cargo-kani -p huitzil-container --harness kani_wrap_unwrapper
```

Run all harnesses in a crate:

```bash
cargo-kani -p huitzil-container
cargo-kani -p huitzil-hls
cargo-kani -p huitzil-transport-http
```

## Trial results (2026-12-17)

| Harness | Crate / File | Property proved | Bounds | Result | Kani time |
| --- | --- | --- | --- | --- | --- |
| `kani_us_to_90k_and_ticks_90k_to_us` | `huitzil-container` (`mpegts/mod.rs`) | No panic/overflow for all `i64`; round trip `ticks_90k_to_us(us_to_90k(us))` within 11 µs | Unbounded for no-panic; `\|us\| <= 10_000` for round trip | PASS | 5.64 s |
| `kani_align_unit` | `huitzil-container` (`mpegts/mod.rs`) | No panic; `res >= first_off`; `res <= offset` when `offset >= first_off`; `(res - first_off) % stride == 0` when `stride > 0` | `offset, first_off <= 2^32`, `stride ∈ {0, 188, 192}` | PASS | 2.67 s |
| `kani_wrap_unwrapper` | `huitzil-container` (`mpegts/pes.rs`) | No panic/overflow on 33-bit inputs; forward step `< 2^32` across `2^33` wrap increases by exact delta; bounded distance from `ref_ts` | `raw < 2^33`, `ref_ts ∈ [-2^50, 2^50]` | PASS | 1.49 s |
| `kani_matroska_ticks_to_us` | `huitzil-container` (`matroska/mod.rs`) | No panic/overflow for all `(i64, u64)` | Unbounded | PASS | 0.20 s |
| `kani_isobmff_ticks_to_us` | `huitzil-container` (`isobmff/mod.rs`) | No panic/overflow for all `(i64, u32)`; returns `0` when `timescale == 0` | Unbounded | PASS | 0.08 s |
| `kani_hls_ticks_to_us` | `huitzil-hls` (`demuxer.rs`) | No panic/overflow for all `(i64, Rational)`; `None` when `den == 0`; `Some(0)` when `den > 0 && (ticks == 0 \|\| num == 0)` | Unbounded | PASS | 0.72 s |
| `kani_read_element_id` | `huitzil-container` (`matroska/ebml.rs`) | No panic; on `Ok((id, len))`: `1 <= len <= 4`, `len <= slice.len()`, `id != 0` | Slice len `0..=9`, `unwind(6)` | PASS | 0.77 s |
| `kani_read_vint_size_uint_sint` | `huitzil-container` (`matroska/ebml.rs`) | No panic; on `Ok`: `1 <= len <= 8`, `len <= slice.len()`; `read_vint_size` returns `None` iff all `7*len` data bits are 1 | Slice len `0..=9`, `unwind(10)` | PASS | 5.84 s |
| `kani_days_from_civil` | `huitzil-transport-http` (`http.rs`) | No panic/overflow; `0 <= days <= 2_932_896`; Unix-second calculation `<= 253_402_300_800` | `year 1970..=9999`, `month 1..=12`, `day 1..=31`, `hour <= 23`, `min <= 59`, `sec <= 60` | PASS | 0.66 s |

### Skipped harnesses and findings

- **`parse_content_range` and `parse_http_date` (string-level harnesses, skipped):** CBMC symbolic execution blows up
  unwinding `std::str` internals (`run_utf8_validation`, `str::trim` / `char::is_whitespace`, and
  `core::slice::memchr::memchr_aligned::runtime`), exceeding 1.3 GB and timing out even on an 11-byte fixed-separator
  input. `days_from_civil` was verified directly instead.
- **Found by inspection and fixed (`parse_content_range`):** it did not check `start <= end` or `end < total`, so `"bytes 9-0/1"` and
  `"bytes 0-5/5"` were accepted.
- **Timestamp truncation, fixed.** Matroska, ISOBMFF, MPEG-TS and HLS now clamp integer
  conversion results to the signed 64-bit range, including ISOBMFF empty edit durations. HLS
  `ticks_to_us` still returns `None` on overflow.

### Saturation checks after the fix

Full-range reference comparisons timed out after 310 seconds. The four original harnesses retain
full-range arithmetic safety checks. The exact comparisons below cover inputs within eight units
of each listed boundary, including the boundary itself. All five passed.

| Harness | Reference comparison | Kani time |
| --- | --- | --- |
| `kani_matroska_ticks_to_us` | Both directions at half the signed limits, scales 0, 500 and 2,000 | 8.83 s |
| `kani_isobmff_ticks_to_us` | Both directions including floor and ceil at half the signed limits, scales 0, 500,000 and 2,000,000 | 79.06 s |
| `kani_empty_edit_offset` | One empty edit at half the positive limit, movie scale 1 and track scale 2 | 0.42 s |
| `kani_hls_ticks_to_us` | Microseconds to ticks at half the signed limits, two ticks per microsecond | 5.85 s |
| `kani_us_to_90k_and_ticks_90k_to_us` | Microseconds at the signed limits and ticks at ±floor(9 × i64::MAX / 100). Original round-trip bound retained | 33.43 s |

## C interface

| Harness | Crate / File | Property proved | Bounds | Result | Kani time |
| --- | --- | --- | --- | --- | --- |
| `kani_fits_slice` | `huitzil-capi` (`lib.rs`) | Length fits in `isize` and the end address does not wrap | Unbounded | PASS | 0.07 s |
| `kani_sample_count` | `huitzil-capi` (`audio.rs`) | Exact frame count times channels if the bytes fit in `isize`, otherwise `None` | Unbounded | PASS | 17.17 s |
| `kani_image_bytes` | `huitzil-capi` (`subtitles.rs`) | Exact RGBA or mask byte count if it fits in `isize`, otherwise `None`. Reject other kinds | Unbounded | PASS | 13.49 s |
