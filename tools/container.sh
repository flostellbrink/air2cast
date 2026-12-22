#!/bin/bash
# usage: container.sh [air2cast arguments]
# Runs the Linux AArch64 build of air2cast in an OrbStack container on the
# VM's network. It then has its own IP address and PTP ports, so an AirPlay
# sender on this Mac can play to it with PTP, like to another device. Build
# first with tools/build-all.sh. AIR2CAST_DEBUG and AIR2CAST_TRACE pass through.
set -eu
dist="$(cd "$(dirname "$0")/.." && pwd)/target/dist"
exec docker run --rm --name air2cast-ct --network host \
  -e AIR2CAST_DEBUG -e AIR2CAST_TRACE \
  -v "$dist:/d:ro" alpine:3.20 /d/air2cast-aarch64-unknown-linux-musl "$@"
