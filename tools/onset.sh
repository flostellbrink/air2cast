#!/bin/bash
# usage: onset.sh <tone.aac> <rate> <seconds>
# Plays a steady tone through air2cast with aptest, records the Chromecast
# output and prints when the tone is first heard after the last play
# command, and the dips after that. aptest options pass through, so with
# PAUSE_AT and RESUME_AFTER_S it measures a resume. FREQ (default 1000) is
# the tone frequency. AIR2CAST and MIC as in dips.sh.
set -eu
bin="$(dirname "$0")/../target/release/examples"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
rec_s=$(awk -v s="${STOP_AFTER_S:-$3}" -v p="${PAUSE_AT:-0}" -v r="${RESUME_AFTER_S:-0}" \
  'BEGIN { if (r == 0) p = 0; printf "%d", s + p + r + 5 }')
"$bin/record" "${MIC:-MacBook Air Microphone}" "$rec_s" "$tmp/rec.raw" \
  > "$tmp/rec.txt" 2>/dev/null &
rec_pid=$!
sleep 0.5
play=$("$bin/aptest" "${AIR2CAST:-127.0.0.1:7000}" "$1" "$2" "$3" \
  | awk '/^play_unix/{p = $2} END {print p}')
wait $rec_pid
rec=$(awk '/first_sample_unix/{print $2}' "$tmp/rec.txt")
eff=$(awk '/effective_rate/{print $2}' "$tmp/rec.txt")
stop=$(awk -v s="${STOP_AFTER_S:-$3}" 'BEGIN { print s - 0.3 }')
"$bin/levels" 48000 "${FREQ:-1000}" 5 < "$tmp/rec.raw" \
  | awk -v rec="$rec" -v eff="$eff" -v p="$play" -v stop="$stop" '
  BEGIN { peak = -1000 }
  { d = rec + $1 * 48000 / eff - p; if (d < -0.5 || d > stop) next; n++; t[n] = d; v[n] = $2; if ($2 > peak) peak = $2 }
  END {
    if (n == 0) { print "no samples after play"; exit }
    for (i = 1; i <= n; i++) if (v[i] > peak - 10) { on = t[i]; first = i; break }
    s = 0; c = 0
    for (i = first + 40; i <= n; i++) { s += v[i]; c++ }
    m = c ? s / c : peak
    for (i = first + 40; i <= n; i++) if (v[i] < m - 5) low++
    printf "peak %.1f dB, first heard %.0f ms after play, then %d of %d windows more than 5 dB below the mean\n", peak, on * 1000, low, c }'
