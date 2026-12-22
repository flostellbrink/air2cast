#!/bin/bash
# usage: startup.sh [air2cast arguments]
# Starts air2cast in the background and prints the time until its RTSP port
# accepts connections. air2cast keeps running; stop it with SIGTERM.
set -u
bin="$(dirname "$0")/../target/release/air2cast"
start=$(date +%s.%N)
"$bin" "$@" &
for _ in $(seq 400); do
  if nc -z 127.0.0.1 7000 2>/dev/null; then
    awk -v s="$start" -v n="$(date +%s.%N)" 'BEGIN { printf "RTSP port open after %.0f ms\n", (n - s) * 1000 }'
    exit 0
  fi
  sleep 0.01
done
echo "RTSP port not open after 4 s"
