#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Builds the engine for ARM Android, the native part, the test server and the app.
# Needs: ANDROID_HOME (SDK with NDK 30, platform 37, build-tools 37.0.0), JAVA_HOME (17 or newer), gradle on PATH or in GRADLE,
# CARGO_TARGET_DIR (a directory of its own), and `rustup target add aarch64-linux-android`.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
: "${ANDROID_HOME:?}" "${JAVA_HOME:?}" "${CARGO_TARGET_DIR:?}"
ndk=${ANDROID_NDK_HOME:-$(find "$ANDROID_HOME/ndk" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -1)}/toolchains/llvm/prebuilt/linux-x86_64/bin
export CC_aarch64_linux_android=$ndk/aarch64-linux-android29-clang AR_aarch64_linux_android=$ndk/llvm-ar
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$CC_aarch64_linux_android
cargo build --release --manifest-path "$here/srv/Cargo.toml"
cargo build --release --target aarch64-linux-android --manifest-path "$here/srv/Cargo.toml"
cargo build --release --target aarch64-linux-android --manifest-path "$here/rust/Cargo.toml"
libs=$here/app/src/main/jniLibs/arm64-v8a
mkdir -p "$libs"
"$CC_aarch64_linux_android++" -std=c++17 -O2 -Wall -Wextra -Wno-unused-parameter -fPIC -shared -static-libstdc++ -I"$here/../../crates/huitzil-capi/include" \
  -Wl,--gc-sections -Wl,-z,max-page-size=16384 -o "$libs/libmb.so" "$here/app/src/main/cpp/mb.cpp" \
  "$CARGO_TARGET_DIR/aarch64-linux-android/release/libmbrust.a" -llog -ldl -lm
cd "$here"
"${GRADLE:-gradle}" --console=plain -q :app:assembleRelease
ls -l app/build/outputs/apk/release/
