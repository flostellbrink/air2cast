#!/bin/bash
# usage: sync.sh <beeps.aac> <rate>
# Plays beeps (one per second) through air2cast with aptest as PTP master,
# frame 0 due 1 s after the play command. Prints the play error of the
# session: the mean and the spread of (heard - due) over the beeps, less the
# 1024-sample encoder delay of the test file, and its drift against the Mac
# clock. air2cast must run with PTP. With PTP_SKEW_PPM (see aptest), a
# receiver that follows the sender's clock shows a drift of minus that value.
# SECS (default 9) is the length of the session. Sessions of more than 60 s
# also print the mean error of each minute.
# FREQ (default 18000), AIR2CAST and MIC as in dips.sh. THRESHOLD_DB (default
# -70) is the onset level; the level must stay above it for 50 ms.
set -eu
bin="$(dirname "$0")/../target/release/examples"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
secs=${SECS:-9}
"$bin/record" "${MIC:-MacBook Air Microphone}" $((secs + 3)) "$tmp/rec.raw" \
  > "$tmp/rec.txt" 2>/dev/null &
rec_pid=$!
sleep 0.5
play=$(env PTP_LEAD_MS=1000 "$bin/aptest" "${AIR2CAST:-127.0.0.1:7000}" "$1" "$2" "$secs" \
  | awk '/^play_unix/{p = $2} END {print p}')
wait $rec_pid
rec=$(awk '/first_sample_unix/{print $2}' "$tmp/rec.txt")
eff=$(awk '/effective_rate/{print $2}' "$tmp/rec.txt")
"$bin/levels" 48000 "${FREQ:-18000}" 1 < "$tmp/rec.raw" \
  | awk -v rec="$rec" -v eff="$eff" -v p="$play" -v rate="$2" -v last_k=$((secs - 1)) \
    -v th="${THRESHOLD_DB:--70}" '
  { t = rec + $1 * 48000 / eff; n++; at[n] = t; v[n] = $2 }
  END {
    delay = 1024 / rate
    for (i = 2; i <= n; i++) {
      if (v[i] > th && v[i - 1] <= th && at[i] - last > 0.5) {
        held = 1; for (j = i; j < i + 50 && j <= n; j++) if (v[j] <= th) held = 0
        if (!held) continue
        last = at[i]; k = int(at[i] - p + 0.5)
        if (k >= 1 && k <= last_k && at[i] - p - k < 0.3 && at[i] - p - k > -0.3) {
          e = (at[i] - p - k - delay) * 1000; c++; s += e; ss += e * e
          sk += k; skk += k * k; ske += k * e
          m = int(k / 60); ms[m] += e; mc[m]++
          if (c == 1 || e < lo) lo = e; if (c == 1 || e > hi) hi = e }
      }
    }
    if (c == 0) { print "no beeps found"; exit }
    if (last_k >= 60) for (m = 0; m <= int(last_k / 60); m++) if (mc[m])
      printf "minute %d: %d beeps, mean %.2f ms\n", m, mc[m], ms[m] / mc[m]
    slope = c > 1 ? (c * ske - sk * s) / (c * skk - sk * sk) * 1000 : 0
    printf "%d beeps, play error mean %.1f ms, min %.1f, max %.1f, drift %.1f ppm\n", \
      c, s / c, lo, hi, slope }'
