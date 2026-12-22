#!/bin/bash
# usage: diptimes.sh <pieces>
# Records the microphone in pieces of 10 minutes while something else plays
# a steady tone, and prints the Unix time, depth and length of each run of
# 5 ms windows that are more than 5 dB below the mean of the piece.
# FREQ (default 18000) and MIC as in dips.sh.
set -u
bin="$(dirname "$0")/../target/release/examples"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for piece in $(seq 1 "$1"); do
  "$bin/record" "${MIC:-MacBook Air Microphone}" 600 "$tmp/rec.raw" > "$tmp/rec.txt" 2>/dev/null
  rec=$(awk '/first_sample_unix/{print $2}' "$tmp/rec.txt")
  eff=$(awk '/effective_rate/{print $2}' "$tmp/rec.txt")
  "$bin/levels" 48000 "${FREQ:-18000}" 5 < "$tmp/rec.raw" | awk -v rec="$rec" -v eff="$eff" -v p="$piece" '
    { n++; t[n] = rec + $1 * 48000 / eff; v[n] = $2; s += $2 }
    END { m = s / n; low = 0
      for (i = 1; i <= n + 1; i++) {
        if (i <= n && v[i] < m - 5) { if (!low) { start = i; deep = v[i] } low++; if (v[i] < deep) deep = v[i] }
        else if (low) { printf "piece %d: dip at %.3f, %d ms, %.1f dB below the mean\n", p, t[start], low * 5, m - deep; low = 0; c++ }
      }
      printf "piece %d: mean %.1f dB, %d dips\n", p, m, c; fflush() }'
  rm -f "$tmp/rec.raw"
done
