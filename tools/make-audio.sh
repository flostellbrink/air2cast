#!/bin/bash
# Generates the test signals in target/test-audio (needs ffmpeg):
# - beeps (100 ms each second) and a steady tone, as ADTS AAC at 44.1 kHz
#   and 48 kHz, for aptest: at 1 kHz and at 18 kHz. Most adults do not hear
#   18 kHz, and the Chromecast path passes it.
# - M4A tracks for the Music app at 1 kHz only: Music encodes again at about
#   100 kbps and removes everything above about 14 kHz.
set -eu
out="$(dirname "$0")/../target/test-audio"
mkdir -p "$out"
aac() { ffmpeg -hide_banner -loglevel error -y -f lavfi -i "$1" -c:a aac -b:a 256k -cutoff 20000 "${@:2}"; }
for freq in 1000 18000; do
  beep="if(lt(mod(t\,1)\,0.1)\,0.3*sin(2*PI*$freq*t)\,0)"
  for rate in 44100 48000; do
    aac "aevalsrc='$beep|$beep':s=$rate:d=600" -f adts "$out/beeps-$freq-$rate.aac"
    aac "aevalsrc='0.3*sin(2*PI*$freq*t)|0.3*sin(2*PI*$freq*t)':s=$rate:d=600" \
      -f adts "$out/tone-$freq-$rate.aac"
  done
done
beep="if(lt(mod(t\,1)\,0.1)\,0.3*sin(2*PI*1000*t)\,0)"
aac "aevalsrc='$beep|$beep':s=44100:d=600" "$out/air2cast-beeps.m4a"
aac "aevalsrc='0.3*sin(2*PI*1000*t)|0.3*sin(2*PI*1000*t)':s=44100:d=600" \
  "$out/air2cast-tone.m4a"
echo "$out"
