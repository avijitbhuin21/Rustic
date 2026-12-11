#!/bin/sh
set -eu

# The built-in browser (medon, headless) uses WebKitGTK, which needs an X
# display even when no window is shown. Start a virtual one when medon is
# present and nothing else provides DISPLAY.
if [ -x "${MEDON_BIN:-/opt/medon/medon}" ] && command -v Xvfb >/dev/null 2>&1; then
    DISPLAY="${DISPLAY:-:99}"
    export DISPLAY
    if ! [ -e "/tmp/.X11-unix/X${DISPLAY#:}" ]; then
        Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp >/dev/null 2>&1 &
    fi
fi

if [ "$(id -u)" = "0" ] && [ "${RUSTIC_RUN_AS_ROOT:-0}" != "1" ]; then
    mkdir -p /data
    if [ "$(stat -c %u /data)" != "1000" ]; then
        chown -R rustic:rustic /data
    fi
    exec setpriv --reuid=rustic --regid=rustic --init-groups \
        env HOME=/home/rustic USER=rustic rustic-server "$@"
fi

exec rustic-server "$@"
