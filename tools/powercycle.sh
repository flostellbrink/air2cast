#!/bin/bash
# usage: powercycle.sh <Chromecast IP> <tone.aac> <rate>
# Plays a steady tone through air2cast with aptest for 240 s and records it,
# while someone unplugs the Chromecast and plugs it in again. Prints when the
# Cast port went away, when it was back, and when the tone was heard again.
# FREQ, AIR2CAST and MIC as in dips.sh.
set -u
bin="$(dirname "$0")/../target/release/examples"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
"$bin/record" "${MIC:-MacBook Air Microphone}" 245 "$tmp/rec.raw" > "$tmp/rec.txt" 2>/dev/null &
rec_pid=$!
sleep 0.5
"$bin/aptest" "${AIR2CAST:-127.0.0.1:7000}" "$2" "$3" 240 > /dev/null 2>&1 &
sleep 10
echo "playing; unplug the Chromecast now"
# One failed probe can be Wi-Fi loss, so the port counts as gone after 3.
misses=0
while [ "$misses" -lt 3 ]; do
  if nc -z -G 1 "$1" 8009 2> /dev/null; then misses=0; else misses=$((misses + 1)); fi
  sleep 0.2
done
gone=$(date +%s.%N)
echo "Cast port gone"
sleep 2
until nc -z -G 1 "$1" 8009 2> /dev/null; do sleep 0.2; done
back=$(date +%s.%N)
echo "Cast port back after $(awk -v a="$gone" -v b="$back" 'BEGIN { printf "%.1f", b - a }') s"
wait $rec_pid
rec=$(awk '/first_sample_unix/{print $2}' "$tmp/rec.txt")
eff=$(awk '/effective_rate/{print $2}' "$tmp/rec.txt")
"$bin/levels" 48000 "${FREQ:-1000}" 5 < "$tmp/rec.raw" \
  | awk -v rec="$rec" -v eff="$eff" -v gone="$gone" -v back="$back" '
  { t = rec + $1 * 48000 / eff; n++; at[n] = t; v[n] = $2
    if (t > gone - 6 && t < gone - 1) { s += $2; c++ } }
  END {
    if (c == 0) { print "no recording before the power cycle"; exit }
    level = s / c
    for (i = 1; i <= n; i++) if (at[i] > back && v[i] > level - 6) {
      ok = 1; for (j = i; j < i + 40 && j <= n; j++) if (v[j] < level - 6) ok = 0
      if (ok) { heard = at[i]; break }
    }
    if (heard) printf "tone heard again %.2f s after the Cast port was back\n", heard - back
    else print "tone not heard again" }'
