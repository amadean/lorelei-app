#!/bin/bash
set -u
OUT=$1
BIN=${LORELEI_BIN:-${CARGO_TARGET_DIR:-src-tauri/target}/release/lorelei}
export WEBKIT_DISABLE_COMPOSITING_MODE=1
export WEBKIT_DISABLE_DMABUF_RENDERER=1
export GDK_BACKEND=x11
export LIBGL_ALWAYS_SOFTWARE=1
xvfb-run -a -s "-screen 0 1280x900x24" bash -c "
  '$BIN' > ${OUT}-app.log 2>&1 &
  APP=\$!
  sleep 6; import -window root ${OUT}-ui.png 2>/dev/null || echo 'shot1 failed'
  sleep 10; import -window root ${OUT}-probe.png 2>/dev/null || echo 'shot2 failed'
  kill \$APP 2>/dev/null
  wait \$APP 2>/dev/null
"
