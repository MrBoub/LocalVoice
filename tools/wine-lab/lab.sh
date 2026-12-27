#!/bin/bash
# Two virtual PCs that run the real Windows build of LocalVoice under Wine:
# separate networks, screens, Wine prefixes and virtual headsets. For
# end-to-end checks of the app itself (window, tray, pairing, WASAPI path) on
# a Linux machine. See README.md in this directory.
#
#   ./lab.sh deps      install what is needed (Ubuntu, root)
#   ./lab.sh up        create the two PCs
#   ./lab.sh start     build and (re)start LocalVoice on both ("fresh": forget settings)
#   ./lab.sh open [A|B]  open the settings window (a second start does that)
#   ./lab.sh click A x y | ./lab.sh shot out.png | ./lab.sh log A
#   ./lab.sh talk | ./lab.sh quiet    conversation into both microphones on/off
#   ./lab.sh stop | ./lab.sh down
set -u
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
W=${LAB_DIR:-/tmp/localvoice-lab}
OUT=${OUT:-$REPO/target/gnu/x86_64-pc-windows-gnu/debug} # or .../release
export PULSE_SERVER=unix:$W/pulse.sock
mkdir -p "$W"

display() { [ "$1" = B ] && echo :12 || echo :11; }

# Runs a command on PC $1. `env -i`: Wine 9 crashes on some inherited
# environments ("free(): invalid pointer"). Own host name = own COMPUTERNAME.
pc() {
  local p=$1; shift
  ip netns exec "pc$p" unshare --uts sh -c 'hostname "$0"; exec "$@"' "SPEL-PC-$p" \
    env -i HOME="$HOME" PATH="/usr/lib/wine:$PATH" LANG=C.UTF-8 \
    DISPLAY="$(display "$p")" WINEPREFIX="$W/wine$p" WINEDEBUG="${WINEDEBUG:--all}" \
    PULSE_SERVER="$PULSE_SERVER" PULSE_SINK="ear$p" PULSE_SOURCE="mic$p.monitor" \
    LIBGL_ALWAYS_SOFTWARE=1 "$@"
}

appdata() { find "$W/wine$1/drive_c/users" -type d -path '*Roaming/LocalVoice' 2>/dev/null | head -1; }

case ${1:-} in
deps)
  apt-get install -y -qq --no-install-recommends wine wine64 gcc-mingw-w64-x86-64 pulseaudio \
    pulseaudio-utils libgl1-mesa-dri libglx-mesa0 xvfb openbox xdotool imagemagick iproute2
  rustup target add x86_64-pc-windows-gnu ;;
up)
  for p in A B; do ip netns add pc$p; ip netns exec pc$p ip link set lo up; done
  ip link add vA netns pcA type veth peer name vB netns pcB
  ip netns exec pcA ip addr add 10.77.0.1/24 brd + dev vA; ip netns exec pcA ip link set vA up
  ip netns exec pcB ip addr add 10.77.0.2/24 brd + dev vB; ip netns exec pcB ip link set vB up
  # A default route, or 255.255.255.255 has nowhere to go.
  ip netns exec pcA ip route add default via 10.77.0.2
  ip netns exec pcB ip route add default via 10.77.0.1
  { echo "load-module module-native-protocol-unix socket=$W/pulse.sock auth-anonymous=1"
    for p in A B; do
      echo "load-module module-null-sink sink_name=mic$p rate=48000 channels=1"
      echo "load-module module-null-sink sink_name=ear$p rate=48000"
    done; } > "$W/pulse.pa"
  rm -f "$W/pulse.sock"
  setsid pulseaudio -n --exit-idle-time=-1 --use-pid-file=no -F "$W/pulse.pa" >"$W/pulse.log" 2>&1 &
  for p in A B; do
    setsid Xvfb "$(display $p)" -screen 0 1280x1000x24 >/dev/null 2>&1 &
  done
  sleep 1.5
  for p in A B; do
    DISPLAY=$(display $p) setsid openbox >/dev/null 2>&1 &
    pc $p wine64 wineboot -i >/dev/null 2>&1 &
  done
  sleep 1; wait $(jobs -p | tail -1) 2>/dev/null
  python3 "$REPO/tools/wine-lab/voices.py" "$W" ;;
start)
  (cd "$REPO" && CARGO_TARGET_DIR=target/gnu cargo build -q --target x86_64-pc-windows-gnu --bins) || exit 1
  "$0" stop; mkdir -p "$W/exe"; cp "$OUT"/LocalVoice.exe "$OUT"/LocalVoiceCli.exe "$W/exe/"
  for p in A B; do
    d=$(appdata $p)
    if [ -n "$d" ]; then
      rm -f "$d/localvoice.log"
      [ "${2:-}" = fresh ] && rm -rf "$d"
    fi
    pc $p setsid wine64 "$W/exe/LocalVoice.exe" >"$W/app$p.log" 2>&1 &
  done
  # Running = the log says so. A second start before that would race the first.
  for p in A B; do
    for _ in $(seq 100); do
      "$0" log $p 2>/dev/null | grep -q 'Verbinding:' && continue 2; sleep 0.2
    done
    echo "PC $p did not start"; exit 1
  done ;;
open)
  shift
  for p in ${*:-A B}; do pc $p setsid wine64 "$W/exe/LocalVoice.exe" >/dev/null 2>&1 & done ;;
click) DISPLAY=$(display "$2") xdotool mousemove "$3" "$4" sleep 0.2 click "${5:-1}" ;;
shot)
  for p in A B; do import -display "$(display $p)" -window root "$W/shot$p.png"; done
  convert "$W/shotA.png" "$W/shotB.png" +append "${2:-$W/shot.png}" ;;
log) cat "$(appdata "$2")/localvoice.log" ;;
talk)
  for p in A B; do
    setsid bash -c "while :; do paplay --device=mic$p '$W/voice$p.wav' || sleep 1; done # lab-voice" >/dev/null 2>&1 &
  done ;;
quiet) pkill -f lab-voice; pkill -x paplay; true ;;
# Only the app: Wine itself stays up, so the next start takes 2 s, not 12.
# (an app that restarted itself has a Windows path as its command line)
stop) pkill -f "$W/exe/LocalVoice"; pkill -f "lab.exe.LocalVoice.exe --herstart"; sleep 0.5 ;;
down)
  "$0" quiet; "$0" stop; for p in A B; do pc $p wineserver64 -k; done; pkill -f "Xvfb :1[12]"; pkill -f "$W/pulse.pa"
  for p in A B; do ip netns del pc$p; done ;;
pc) shift; pc "$@" ;;
*) sed -n '2,17p' "$0" ;;
esac
