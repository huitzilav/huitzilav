#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail

SEEKABLE_ONLY=0
if [ "${1:-}" = "--seekable-only" ]; then
  SEEKABLE_ONLY=1
  shift
fi

if [ "$#" -lt 1 ]; then
  echo "usage: $0 [--seekable-only] <mkv-file> [mkv_dump-binary]" >&2
  exit 2
fi

INPUT="$1"
BIN="${2:-${CARGO_TARGET_DIR:-target}/debug/examples/mkv_dump}"

if [ ! -x "$BIN" ]; then
  echo "error: mkv_dump binary not found or not executable at $BIN" >&2
  exit 1
fi

TMP_HUITZIL_SEEK="$(mktemp)"
TMP_DIAG_SEEK="$(mktemp)"
TMP_HUITZIL_FWD="$(mktemp)"
TMP_DIAG_FWD="$(mktemp)"
TMP_FF="$(mktemp)"
trap 'rm -f "$TMP_HUITZIL_SEEK" "$TMP_DIAG_SEEK" "$TMP_HUITZIL_FWD" "$TMP_DIAG_FWD" "$TMP_FF"' EXIT

"$BIN" "$INPUT" > "$TMP_HUITZIL_SEEK" 2> "$TMP_DIAG_SEEK"
DIAG_SEEK="$(grep -c '^diag:' "$TMP_DIAG_SEEK" || true)"

if [ "$SEEKABLE_ONLY" -eq 0 ]; then
  "$BIN" --forward-only "$INPUT" > "$TMP_HUITZIL_FWD" 2> "$TMP_DIAG_FWD"
  DIAG_FWD="$(grep -c '^diag:' "$TMP_DIAG_FWD" || true)"
fi

ffprobe -v error -show_streams -show_packets -show_data_hash adler32 -of json "$INPUT" \
  | jq -r '
      (.streams | map(select((.disposition.attached_pic // 0) == 0) | {key: (.index | tostring), value: (.index + 1)}) | from_entries) as $idmap
      | .packets[]
      | select($idmap[(.stream_index | tostring)] != null)
      | [
          $idmap[(.stream_index | tostring)],
          (.pts // "N/A"),
          (.dts // "N/A"),
          (.duration // 0),
          (.size | tonumber),
          (if (.flags // "") | startswith("K") then 1 else 0 end),
          (.data_hash // ""),
          (.pos // "-1")
        ]
      | @tsv
    ' > "$TMP_FF"

compare_mode() {
  local mode="$1"
  local huitzil_file="$2"
  local diag_count="$3"
  python3 - "$INPUT" "$mode" "$huitzil_file" "$TMP_FF" "$diag_count" <<'PY'
import sys
from collections import defaultdict

inp, mode, huitzil_path, ff_path, diag_count = sys.argv[1:6]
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
pos_checked = 0
pos_matched = 0

for tid in sorted(set(huitzil_by_track.keys()) | set(ff_by_track.keys())):
    mr = huitzil_by_track[tid]
    fr = ff_by_track[tid]
    for i in range(min(len(mr), len(fr))):
        for j in range(len(fields)):
            if mr[i][j] == fr[i][j]:
                matches[j] += 1
        if len(fr[i]) > 7 and fr[i][7] not in ("-1", "N/A", ""):
            pos_checked += 1
            if len(mr[i]) > 7 and mr[i][7] == fr[i][7]:
                pos_matched += 1

pct = [100.0 * m / denom for m in matches]
pos_str = f"pos={100.0 * pos_matched / pos_checked:.1f}%" if pos_checked > 0 else "pos=N/A"
print(
    f"{inp} [{mode}]: huitzil={n_huitzil} ff={n_ff} diags={diag_count} | "
    + " ".join(f"{name}={p:.1f}%" for name, p in zip(fields, pct))
    + f" {pos_str}"
)
PY
}

compare_mode "seekable" "$TMP_HUITZIL_SEEK" "$DIAG_SEEK"
if [ "$SEEKABLE_ONLY" -eq 0 ]; then
  compare_mode "forward-only" "$TMP_HUITZIL_FWD" "$DIAG_FWD"
fi
