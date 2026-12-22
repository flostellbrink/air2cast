#!/bin/bash
# Drives the Music app on macOS as an AirPlay sender, for tests.
# usage: music.sh device <AirPlay name> | play <file> | resume | pause | stop
#        | volume <AirPlay name> <0-100> | get-volume <AirPlay name>
# Prints the Unix time of play, resume and pause commands.
set -eu
music() { osascript -e 'with timeout of 30 seconds' -e "tell application \"Music\" to $1" -e 'end timeout'; }
case "$1" in
  device) music "set current AirPlay devices to {AirPlay device \"$2\"}" ;;
  play)
    # Music copies a played file into its library, and a later play of the
    # same path does nothing. So play the library track of that name, and
    # add the file only once.
    path=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
    name=$(basename "$2" | sed 's/\.[^.]*$//')
    music "if not (exists (some file track of library playlist 1 whose name is \"$name\")) then add (POSIX file \"$path\")" > /dev/null
    echo "play_unix $(date +%s.%N)"
    music "play (some file track of library playlist 1 whose name is \"$name\")"
    ;;
  resume) echo "play_unix $(date +%s.%N)"; music "play" ;;
  pause) echo "pause_unix $(date +%s.%N)"; music "pause" ;;
  stop) music "stop" ;;
  volume) music "set sound volume of AirPlay device \"$2\" to $3" ;;
  get-volume) music "get sound volume of AirPlay device \"$2\"" ;;
  *) echo "unknown command $1" >&2; exit 2 ;;
esac
