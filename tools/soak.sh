#!/bin/bash
# usage: soak.sh <minutes> <tone.aac> <rate>
# Plays sessions of 20 s with aptest, one after the other, for <minutes>, and
# prints the RSS of the running air2cast after each session. With PAUSE_AT
# and RESUME_AFTER_S, each session also pauses and resumes. AIR2CAST as in
# dips.sh.
set -u
bin="$(dirname "$0")/../target/release/examples"
end=$(( $(date +%s) + $1 * 60 ))
n=0
fail=0
while [ "$(date +%s)" -lt "$end" ]; do
  if ! "$bin/aptest" "${AIR2CAST:-127.0.0.1:7000}" "$2" "$3" 20 > /dev/null 2>&1; then
    fail=$((fail + 1))
  fi
  n=$((n + 1))
  rss=$(ps -o rss= -p "$(pgrep -x air2cast | head -1)")
  echo "session $n failed $fail rss_kb $rss"
done
