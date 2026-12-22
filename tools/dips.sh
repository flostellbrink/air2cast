#!/bin/bash
# usage: dips.sh <tone.aac> <rate> <seconds>
# Plays a steady tone through air2cast with aptest while the microphone
# records the Chromecast output, then counts 5 ms windows that are more than
# 5 dB below the mean (seconds 1 to 4 after the last play command, so after
# the resume with PAUSE_AT and RESUME_AFTER_S). A clean path gives 0.
# AIR2CAST (default 127.0.0.1:7000) and MIC (default "MacBook Air
# Microphone") select the receiver and the input. FREQ (default 1000) is the
# tone frequency. aptest options such as AHEAD_S and STOP_AFTER_S pass
# through.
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
"$bin/levels" 48000 "${FREQ:-1000}" 5 < "$tmp/rec.raw" | awk -v rec="$rec" -v eff="$eff" -v p="$play" '
  { d = rec + $1 * 48000 / eff - p; if (d > 1 && d < 4) { n++; s += $2; v[n] = $2 } }
  END { m = s / n
        for (i = 1; i <= n; i++) if (v[i] < m - 5) { low++; at = at sprintf(" %d", 1000 + i * 5) }
        printf "mean %.1f dB, %d of %d windows more than 5 dB below the mean\n", m, low, n
        if (low) printf "dips at ms after play:%s\n", at }'
