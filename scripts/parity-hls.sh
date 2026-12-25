#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/examples/hls_dump}"
FIX_DIR="$ROOT_DIR/crates/huitzil-hls/tests/fixtures"

if [ ! -x "$BIN" ]; then
  echo "error: hls_dump binary not found or not executable at $BIN" >&2
  exit 1
fi

TMP_HUITZIL="$(mktemp)"
TMP_DIAG="$(mktemp)"
TMP_FF="$(mktemp)"
trap 'rm -f "$TMP_HUITZIL" "$TMP_DIAG" "$TMP_FF"' EXIT

check_fixture() {
  local name="$1"
  local m3u8="$FIX_DIR/$name/index.m3u8"
  local exp="$FIX_DIR/$name/expected_packets.json"

  "$BIN" "$m3u8" > "$TMP_HUITZIL" 2> "$TMP_DIAG"
  local diag_count
  diag_count="$(grep -c '^diag:' "$TMP_DIAG" || true)"

  jq -r '
    .packets[]
    | [
        .stream_index,
        (.pts // "N/A"),
        (.dts // "N/A"),
        (.duration // 0),
        (.size | tonumber),
        (if (.flags // "") | startswith("K") then 1 else 0 end),
        (.data_hash // "")
      ]
    | @tsv
  ' "$exp" > "$TMP_FF"

  python3 - "$name" "$TMP_HUITZIL" "$TMP_FF" "$diag_count" <<'PY'
import sys
from collections import defaultdict

name, huitzil_path, ff_path, diag_count = sys.argv[1:5]
with open(huitzil_path) as f:
    huitzil_rows = [line.rstrip("\n").split("\t") for line in f if line.strip()]
with open(ff_path) as f:
    ff_rows = [line.rstrip("\n").split("\t") for line in f if line.strip()]

huitzil_by_track = defaultdict(list)
ff_by_track = defaultdict(list)
for r in huitzil_rows:
    huitzil_by_track[r[0]].append(r)
for r in ff_rows:
    ff_by_track[r[0]].append(r)

n_huitzil = len(huitzil_rows)
n_ff = len(ff_rows)
denom = max(n_huitzil, n_ff, 1)

fields = ["track", "pts", "dts", "duration", "size", "keyframe", "hash"]
matches = [0] * len(fields)

for tid in sorted(set(huitzil_by_track.keys()) | set(ff_by_track.keys())):
    mr = huitzil_by_track[tid]
    fr = ff_by_track[tid]
    for i in range(min(len(mr), len(fr))):
        for j in range(len(fields)):
            if mr[i][j] == fr[i][j]:
                matches[j] += 1

pct = [100.0 * m / denom for m in matches]
print(
    f"{name}: huitzil={n_huitzil} ff={n_ff} diags={diag_count} | "
    + " ".join(f"{col}={p:.1f}%" for col, p in zip(fields, pct))
)
PY
}

check_fixture ts_vod
check_fixture fmp4_vod
check_fixture byterange
check_fixture discontinuity
