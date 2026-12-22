#!/bin/bash
# usage: longrun.sh <hours> <tone.aac> <rate>
# Plays one continuous session of a steady tone (the file repeats) through
# air2cast for <hours>, records the Chromecast output in pieces of one hour
# and prints, for each hour, the 5 ms windows more than 5 dB below the mean,
# and the RSS and CPU time of air2cast. FREQ, AIR2CAST and MIC as in dips.sh.
set -u
bin="$(dirname "$0")/../target/release/examples"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"; kill $ap_pid 2>/dev/null' EXIT
secs=$(($1 * 3600))
env LOOP=1 STOP_AFTER_S=$((secs + 1)) "$bin/aptest" "${AIR2CAST:-127.0.0.1:7000}" "$2" "$3" \
  "$secs" > "$tmp/aptest.txt" 2>&1 &
ap_pid=$!
sleep 5
for hour in $(seq 1 "$1"); do
  "$bin/record" "${MIC:-MacBook Air Microphone}" 3590 "$tmp/rec.raw" > "$tmp/rec.txt" 2>/dev/null
  result=$("$bin/levels" 48000 "${FREQ:-1000}" 5 < "$tmp/rec.raw" | awk '
    { n++; v[n] = $2; s += $2 }
    END { m = s / n; for (i = 1; i <= n; i++) if (v[i] < m - 5) low++
          printf "mean %.1f dB, %d of %d windows more than 5 dB below the mean", m, low, n }')
  stats=$(ps -o rss=,time= -p "$(pgrep -x air2cast | head -1)" | awk '{print "rss_kb " $1 ", cpu time " $2}')
  echo "hour $hour: $result; $stats"
  rm -f "$tmp/rec.raw"
done
wait $ap_pid
echo "aptest: $(tail -1 "$tmp/aptest.txt")"
