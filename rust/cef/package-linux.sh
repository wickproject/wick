#!/bin/bash
# Build wick-renderer + wick-helper for Linux and package them with the CEF
# runtime as one directory that `wick install cef` unpacks into ~/.wick/cef.
#
# Usage: rust/cef/package-linux.sh OUTPUT.tar.gz
# Run where the binaries should be built (the release does it on Debian 11,
# glibc 2.31, so the renderer runs on the same systems as wick).
set -euo pipefail

out=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
cd "$(dirname "$0")"
bash build-linux.sh >/dev/null

# The exact CEF build-linux.sh compiled against (an older SDK directory may
# also be lying around).
CEF_VERSION=$(sed -n 's/^CEF_VERSION="\(.*\)"$/\1/p' build-linux.sh)
CEF_DIR="cef_binary_${CEF_VERSION}_linux64_minimal"
[ -d "$CEF_DIR" ] || { echo "missing $CEF_DIR" >&2; exit 1; }
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/cef"
cp wick-renderer wick-helper "$stage/cef/"
strip "$stage/cef/wick-renderer" "$stage/cef/wick-helper"
# Everything CEF loads at runtime: the library, its GL/Vulkan software
# fallbacks, the V8 snapshot, ICU data, resource packs and locales.
cp "$CEF_DIR"/Release/*.so* "$CEF_DIR"/Release/*.bin "$stage/cef/"
cp "$CEF_DIR"/Release/vk_swiftshader_icd.json "$stage/cef/" 2>/dev/null || true
cp "$CEF_DIR"/Resources/*.pak "$CEF_DIR"/Resources/icudtl.dat "$stage/cef/"
# The renderer runs with an en-US locale; the other ~200 locale packs only
# translate browser UI it never shows.
mkdir "$stage/cef/locales"
cp "$CEF_DIR"/Resources/locales/en-US.pak "$stage/cef/locales/"
# The minimal distribution's libraries keep their symbol tables.
strip --strip-unneeded "$stage"/cef/*.so "$stage"/cef/libvulkan.so.1 2>/dev/null || true
tar czf "$out" -C "$stage" cef
echo "packaged $(du -h "$out" | cut -f1): $out"
