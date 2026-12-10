#!/usr/bin/env bash
# usage: GROK_TAG=<tag> .github/build-grok.sh <prefix>, then PKG_CONFIG_PATH=<prefix>/lib/pkgconfig finds libgrokj2k
set -euo pipefail
prefix=$1
[ -f "$prefix/lib/pkgconfig/libgrokj2k.pc" ] && exit 0
src=$(mktemp -d)
git init -q "$src"
git -C "$src" remote add origin https://github.com/GrokImageCompression/grok.git
git -C "$src" fetch --depth 1 origin "$GROK_TAG"
git -C "$src" checkout -q FETCH_HEAD
git -C "$src" submodule update --init --recursive
cmake -S "$src" -B "$src/build" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX="$prefix" \
  -DCMAKE_INSTALL_LIBDIR=lib \
  -DGRK_BUILD_CODEC=OFF \
  -DGRK_BUILD_CORE_EXAMPLES=OFF \
  -DGRK_BUILD_CORE_SWIG_BINDINGS=OFF \
  -DGRK_BUILD_JPEG=OFF \
  -DGRK_BUILD_MERCURY=OFF
cmake --build "$src/build" -j"$(nproc)"
cmake --install "$src/build"
