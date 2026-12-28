#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# tool.sh nextest|deny: downloads the released program, checks it and puts it next to cargo
set -euo pipefail
nextest=https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154
deny=https://github.com/EmbarkStudios/cargo-deny/releases/download/0.22.3/cargo-deny-0.22.3
case "$1-$(uname -s)" in
nextest-Linux) url=$nextest-x86_64-unknown-linux-gnu.tar.gz sum=4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31 ;;
nextest-Darwin) url=$nextest-universal-apple-darwin.tar.gz sum=0418664e66de28e13d9e2cf8c3e0db947b2f59c6d5133c593538aef4e23f4ca8 ;;
nextest-MINGW*) url=$nextest-x86_64-pc-windows-msvc.tar.gz sum=f87b8ed439cdcee1a9d623a9535babf964ab02854904c8a25380d8bded267b40 ;;
deny-Linux) url=$deny-x86_64-unknown-linux-musl.tar.gz sum=f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c ;;
*) echo "no $1 for this system" >&2; exit 1 ;;
esac
check=(sha256sum -c -)
command -v sha256sum > /dev/null || check=(shasum -a 256 -c -)
dir=$(mktemp -d)
curl -sSfL --retry 3 -o "$dir/tool.tar.gz" "$url"
(cd "$dir" && echo "$sum  tool.tar.gz" | "${check[@]}" && tar -xzf tool.tar.gz)
mkdir -p "$HOME/.cargo/bin"
find "$dir" -type f \( -name "cargo-$1" -o -name "cargo-$1.exe" \) -exec mv {} "$HOME/.cargo/bin/" \;
rm -rf "$dir"
