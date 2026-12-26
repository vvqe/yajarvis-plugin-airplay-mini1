#!/bin/bash
# Собирает dist/jarvis-plugin-arm64.zip и dist/jarvis-plugin-armv7.zip. Нужны цели musl из rustup, компилятор C не нужен.
set -eu
cd "$(dirname "$0")"
for arch in ${1:-arm64 armv7}; do
  case $arch in arm64) t=aarch64-unknown-linux-musl;; armv7) t=armv7-unknown-linux-musleabihf;; *) exit 1;; esac
  cargo build --release --target $t
  d=dist/$arch; mkdir -p $d
  cp target/$t/release/airplay icon.svg $d/
  sed "s/\"arch\": \"[a-z0-9]*\"/\"arch\": \"$arch\"/" plugin.json > $d/plugin.json
  (cd $d && rm -f ../jarvis-plugin-$arch.zip && zip -q ../jarvis-plugin-$arch.zip plugin.json airplay icon.svg)
  ls -l dist/jarvis-plugin-$arch.zip
done
