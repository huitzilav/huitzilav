#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Builds the engine as a static library, then the program $CARGO_TARGET_DIR/compare-ffmpeg.
# Needs: CARGO_TARGET_DIR (a folder of its own), cargo, a C++20 compiler (CXX, default g++), and FFmpeg's
# development files, found through pkg-config or in the folder FFMPEG (with include/ and lib/).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
: "${CARGO_TARGET_DIR:?folder for build output}"

if [ -n "${FFMPEG:-}" ]; then
	# --disable-new-dtags: FFmpeg's libraries find each other in this folder too.
	include=(-isystem "$FFMPEG/include")
	libraries=(-L "$FFMPEG/lib" -lavformat -lavcodec -lavutil "-Wl,--disable-new-dtags,-rpath,$FFMPEG/lib")
else
	modules=(libavformat libavcodec libavutil)
	read -ra include <<< "$(pkg-config --cflags-only-I "${modules[@]}" | sed 's/-I/-isystem /g')"
	read -ra libraries <<< "$(pkg-config --libs "${modules[@]}")"
fi

cargo build --release --locked --manifest-path "$here/engine/Cargo.toml"
"${CXX:-g++}" -std=c++20 -O2 -Wall -Wextra "${include[@]}" "$here/main.cpp" \
	"$CARGO_TARGET_DIR/release/libcompare_engine.a" "${libraries[@]}" -lpthread -ldl -lm \
	-o "$CARGO_TARGET_DIR/compare-ffmpeg"
echo "built $CARGO_TARGET_DIR/compare-ffmpeg"
