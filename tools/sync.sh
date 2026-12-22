#!/bin/bash
# usage: sync.sh <beeps.aac> <rate>
# Plays beeps (one per second) through air2cast with aptest as PTP master,
# frame 0 due 1 s after the play command. Prints the play error of the
# session: the mean and the spread of (heard - due) over the beeps, less the
# 1024-sample encoder delay of the test file. air2cast must run with PTP.
# FREQ (default 18000), AIR2CAST and MIC as in dips.sh. THRESHOLD_DB (default
# -80) is the onset level.
set -eu
bin="$(dirname "$0")/../target/release/examples"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
"$bin/record" "${MIC:-MacBook Air Microphone}" 12 "$tmp/rec.raw" > "$tmp/rec.txt" 2>/dev/null &
rec_pid=$!
sleep 0.5
play=$(env PTP_LEAD_MS=1000 "$bin/aptest" "${AIR2CAST:-127.0.0.1:7000}" "$1" "$2" 9 \
  | awk '/^play_unix/{p = $2} END {print p}')
wait $rec_pid
rec=$(awk '/first_sample_unix/{print $2}' "$tmp/rec.txt")
eff=$(awk '/effective_rate/{print $2}' "$tmp/rec.txt")
"$bin/levels" 48000 "${FREQ:-18000}" 1 < "$tmp/rec.raw" \
  | awk -v rec="$rec" -v eff="$eff" -v p="$play" -v rate="$2" -v th="${THRESHOLD_DB:--80}" '
  { t = rec + $1 * 48000 / eff; n++; at[n] = t; v[n] = $2 }
  END {
    delay = 1024 / rate
    for (i = 2; i <= n; i++) {
      if (v[i] > th && v[i - 1] <= th && at[i] - last > 0.5) {
        held = 1; for (j = i; j < i + 20 && j <= n; j++) if (v[j] <= th) held = 0
        if (!held) continue
        last = at[i]; k = int(at[i] - p + 0.5)
        if (k >= 1 && k <= 8 && at[i] - p - k < 0.3 && at[i] - p - k > -0.3) { e = (at[i] - p - k - delay) * 1000; c++; s += e; ss += e * e
          if (c == 1 || e < lo) lo = e; if (c == 1 || e > hi) hi = e }
      }
    }
    if (c == 0) { print "no beeps found"; exit }
    printf "%d beeps, play error mean %.1f ms, min %.1f, max %.1f\n", c, s / c, lo, hi }'
