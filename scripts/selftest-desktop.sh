#!/usr/bin/env bash
# Drive the real app headlessly and prove the whole flow.
#
#   scripts/selftest-desktop.sh [path-to-binary] [output-dir]
#
# The app must be a debug build (the self-test commands exist only there). It runs against a
# fresh data dir, pastes the real Fish key from ~/.config/lorelei/env (or
# LORELEI_SELFTEST_KEY), imports a text, reads six seconds aloud, exports an MP3, writes a
# JSON report, and this script takes a screenshot at every stage.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${1:-${CARGO_TARGET_DIR:-$HOME/.cache/lorelei-cargo-target}/debug/lorelei}
OUT=${2:-$ROOT/artifacts/selftest}
DATA=$(mktemp -d /tmp/lorelei-selftest-XXXXXX)
DISP=:97
mkdir -p "$OUT"

export XDG_DATA_HOME="$DATA"
export DISPLAY=$DISP
# A sound server, because WebKitGTK's media pipeline needs a real audio sink: with none it
# hangs in ALSA probing and the web process stops answering. PulseAudio with a null sink
# gives GStreamer a device that consumes samples in real time on a box with no sound card.
export XDG_RUNTIME_DIR="$DATA/run"
mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
pulseaudio --kill 2>/dev/null
rm -f "$XDG_RUNTIME_DIR/pulse/pid"
pulseaudio -n --exit-idle-time=-1 --disallow-exit \
  --load="module-native-protocol-unix" --load="module-null-sink sink_name=lorelei" \
  >"$OUT/pulse.log" 2>&1 &
PA=$!
Xvfb $DISP -screen 0 1280x900x24 >/dev/null 2>&1 &
XPID=$!
cleanup() { kill "${APP:-}" 2>/dev/null; kill "${XPID:-}" 2>/dev/null; kill "${PA:-}" 2>/dev/null; }
trap cleanup EXIT
sleep 2

echo "data dir: $DATA"
env LORELEI_SELFTEST=1 \
    LORELEI_SELFTEST_OUT="$OUT" \
    WEBKIT_DISABLE_COMPOSITING_MODE=1 \
    WEBKIT_DISABLE_DMABUF_RENDERER=1 \
    WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1 \
    LIBGL_ALWAYS_SOFTWARE=1 \
    GDK_BACKEND=x11 \
    "$BIN" >"$OUT/app.log" 2>&1 &
APP=$!

STATUS="$DATA/app.lorelei.reader/selftest-status.json"
winid() { DISPLAY=$DISP xwininfo -root -tree 2>/dev/null | awk '/"Lorelei"/{print $1; exit}'; }
shot() {
  local id; id=$(winid)
  if [ -n "${id:-}" ]; then DISPLAY=$DISP import -window "$id" "$OUT/$1.png" 2>/dev/null || echo "  (screenshot $1 failed)"
  else echo "  (no window yet for $1)"; fi
}

seen=""
deadline=$((SECONDS + 480))
while [ $SECONDS -lt $deadline ]; do
  if [ -f "$STATUS" ]; then
    stage=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["stage"])' "$STATUS" 2>/dev/null)
    note=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1])).get("note",""))' "$STATUS" 2>/dev/null)
    if [ -n "${stage:-}" ] && [ "$stage" != "$seen" ]; then
      seen=$stage
      echo "stage: $stage${note:+ — $note}"
      case "$stage" in
        onboarding|validated|library|settings|playing|exported|plugins|done) shot "$stage" ;;
      esac
      [ "$stage" = "done" ] && break
    fi
  fi
  if ! kill -0 "$APP" 2>/dev/null; then echo "app exited early"; break; fi
  sleep 0.4
done

sleep 2
kill "$APP" 2>/dev/null
wait "$APP" 2>/dev/null

REPORT="$DATA/app.lorelei.reader/selftest-report.json"
[ -f "$REPORT" ] || REPORT="$OUT/selftest-report.json"
if [ -f "$REPORT" ]; then
  cp "$REPORT" "$OUT/selftest-report.json"
  echo "---- report ----"
  cat "$OUT/selftest-report.json"
  echo
  FILE=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1])).get("export",{}).get("file",""))' "$REPORT")
  if [ -n "$FILE" ] && [ -f "$FILE" ]; then
    echo "---- exported file ----"
    ls -l "$FILE"
    ffprobe -v error -show_entries format=duration -of default=nw=1:nk=1 "$FILE" | sed 's/^/ffprobe duration: /'
  fi
else
  echo "no report was written; see $OUT/app.log"
  tail -40 "$OUT/app.log"
fi
echo "screenshots in $OUT"
