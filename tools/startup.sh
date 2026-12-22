#!/bin/bash
# usage: startup.sh [air2cast arguments]
# Starts air2cast in the background and prints the time until its RTSP port
# accepts connections. air2cast keeps running; stop it with SIGTERM. With
# STOP=1, the script stops it after the measurement.
set -u
bin="$(dirname "$0")/../target/release/air2cast"
start=$(date +%s.%N)
"$bin" "$@" 2> /dev/null &
pid=$!
result="RTSP port not open after 20 s"
for _ in $(seq 2000); do
  if nc -z 127.0.0.1 7000 2>/dev/null; then
    result=$(awk -v s="$start" -v n="$(date +%s.%N)" \
      'BEGIN { printf "RTSP port open after %.0f ms", (n - s) * 1000 }')
    break
  fi
  sleep 0.01
done
echo "$result"
if [ -n "${STOP:-}" ]; then
  kill -TERM "$pid"
  wait "$pid"
fi
