#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Run a command in its own network, where loopback behaves like a real link: Linux TCP with its slow start, one shared
# line, and a queue. The bench server's own delay and rate limits model none of that. No root needed.
# One packet at a time (gso_max_segs), or the queue counts bundles of up to 64 KiB as one packet.
# Usage: real-link.sh <one-way ms> <Mbit/s> <queue packets> <command...>   (TC=<path> if tc isn't on PATH)
set -euo pipefail
[[ $# -ge 4 ]] || { echo "usage: $0 <one-way ms> <Mbit/s> <queue packets> <command...>" >&2; exit 2; }
delay=$1 rate=$2 queue=$3
shift 3
export TC=${TC:-tc} DELAY=$delay RATE=$rate QUEUE=$queue
# shellcheck disable=SC2016
exec unshare -Urn bash -ec 'ip link set lo mtu 1500 gso_max_segs 1 up
ethtool -K lo tso off gso off gro off 2> /dev/null || true
"$TC" qdisc add dev lo root netem delay "${DELAY}ms" rate "${RATE}mbit" limit "$QUEUE"
exec "$@"' _ "$@"
