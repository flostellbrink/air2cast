#!/bin/bash
# usage: switch.sh <AirPlay name>
# Plays the beep track in Music, switches to the tone track without a stop,
# records the Chromecast output, stops Music and counts 5 ms windows that are
# more than 5 dB below the mean (seconds 1 to 6 after the switch). Frames of
# the old track that are not flushed show as dips every 21 ms.
# Run tools/make-audio.sh first. MIC selects the input.
set -eu
here="$(dirname "$0")"
bin="$here/../target/release/examples"
audio="$here/../target/test-audio"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"; bash "$here/music.sh" stop' EXIT
bash "$here/music.sh" device "$1"
bash "$here/music.sh" play "$audio/air2cast-beeps.m4a" > /dev/null
sleep 4
"$bin/record" "${MIC:-MacBook Air Microphone}" 10 "$tmp/rec.raw" > "$tmp/rec.txt" 2>/dev/null &
rec_pid=$!
sleep 0.5
play=$(bash "$here/music.sh" play "$audio/air2cast-tone.m4a" | awk '{print $2}')
wait $rec_pid
rec=$(awk '/first_sample_unix/{print $2}' "$tmp/rec.txt")
eff=$(awk '/effective_rate/{print $2}' "$tmp/rec.txt")
"$bin/levels" 48000 1000 5 < "$tmp/rec.raw" | awk -v rec="$rec" -v eff="$eff" -v p="$play" '
  { d = rec + $1 * 48000 / eff - p; if (d > 1.5 && d < 6.5) { n++; s += $2; v[n] = $2 } }
  END { m = s / n; for (i = 1; i <= n; i++) if (v[i] < m - 5) low++
        printf "after the switch: mean %.1f dB, %d of %d windows more than 5 dB below the mean\n", m, low, n }'
