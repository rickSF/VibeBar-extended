#!/usr/bin/env bash
# Run the real GTK/WebKit app in a private desktop session. Add and remove a tray host.
set -euo pipefail

if [[ ${1:-} != --inside-xvfb ]]; then
  exec dbus-run-session -- xvfb-run -a bash "$0" --inside-xvfb "${1:-src-tauri/target/debug/vibebar}"
fi
binary=$(realpath "$2")
scratch=$(mktemp -d)
cleanup() {
  kill "${app_pid:-}" "${wm_pid:-}" "${panel_pid:-}" 2>/dev/null || true
  wait || true
  rm -rf "$scratch"
}
trap cleanup EXIT
export HOME="$scratch" XDG_CONFIG_HOME="$scratch/config" XDG_DATA_HOME="$scratch/data"
export XDG_CACHE_HOME="$scratch/cache" XDG_RUNTIME_DIR="$scratch/runtime"
export GDK_BACKEND=x11 LIBGL_ALWAYS_SOFTWARE=1 MESA_SHADER_CACHE_DISABLE=true WEBKIT_DISABLE_DMABUF_RENDERER=1
mkdir -m 700 -p "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME/vibebar"
# Simulate a saved tray-only preference on a desktop that no longer has a panel.
cat > "$XDG_CONFIG_HOME/vibebar/settings.json" <<JSON
{"refresh_mode":"manual","auto_check_updates":false,"hide_dock_icon":true,
 "language":"en","tray_quota_providers":["codex"],"custom_codebuddy_path":"$scratch/version-probe"}
JSON
# An offline version probe fails to reach its first line if Python inherits
# AppRun's PYTHONHOME. Also check that the bundle flags have been cleared.
cat > "$scratch/version-probe" <<'PY'
#!/usr/bin/python3
import os
import sys
from pathlib import Path

assert sys.argv[1:] == ["--version"]
assert "APPDIR" not in os.environ and "APPIMAGE" not in os.environ
Path.home().joinpath("probe-ok").touch()
print("1.2.3")
PY
chmod +x "$scratch/version-probe"

openbox --sm-disable >"$scratch/openbox.log" 2>&1 &
wm_pid=$!
timeout 10 bash -c 'until wmctrl -m >/dev/null 2>&1; do sleep 0.1; done'
"$binary" &
app_pid=$!
window=$(timeout 30 xdotool search --sync --onlyvisible --all --pid "$app_pid" --name '^VibeBar$' | head -n 1)
wait_state() {
  for _ in {1..100}; do
    kill -0 "$app_pid"
    if xprop -id "$window" WM_STATE | grep -q "window state: $1"; then
      return
    fi
    sleep 0.1
  done
  xprop -id "$window" WM_STATE _NET_WM_STATE
  exit 1
}

check_taskbar() {
  wait_state Iconic
  if xprop -id "$window" _NET_WM_STATE | grep -q _NET_WM_STATE_SKIP_TASKBAR; then
    echo 'Minimized window is missing from the taskbar' >&2
    exit 1
  fi
}

wait_state Normal
timeout 10 bash -c 'until [[ -e "$1" ]]; do sleep 0.1; done' _ "$scratch/probe-ok"
echo 'Host Python probe passed.'
wmctrl -ic "$window"
check_taskbar
# The second process must exit and bring the original window back.
timeout 15 "$binary"
wait_state Normal
echo 'Linux startup, taskbar fallback and single-instance restore passed.'

start_panel() {
  : > "$scratch/item"
  /usr/bin/python3 "$(dirname "$0")/ci-linux-panel.py" "$1" > "$scratch/item" &
  panel_pid=$!
  timeout 15 bash -c 'until [[ -s "$1" ]]; do sleep 0.1; done' _ "$scratch/item"
}
stop_panel() {
  kill "$panel_pid"
  wait "$panel_pid" || true
  unset panel_pid
}
set_host() {
  gdbus call --session --dest org.kde.StatusNotifierWatcher --object-path /StatusNotifierWatcher \
    --method org.vibebar.Test.SetHost "$1" >/dev/null
}
wait_tray_only() {
  timeout 10 bash -c 'until xprop -id "$1" _NET_WM_STATE | grep -q SKIP_TASKBAR; do sleep 0.1; done' _ "$window"
}
close_to_tray() {
  wmctrl -ic "$window"
  timeout 10 bash -c 'until xwininfo -id "$1" | grep -q IsUnMapped; do sleep 0.1; done' _ "$window"
}

# A panel that hosts other apps but refuses ours must not enable tray-only mode.
start_panel reject
timeout 10 bash -c 'until grep -q rejected "$1" && grep -q items-checked "$1"; do sleep 0.1; done' _ "$scratch/item"
wmctrl -ic "$window"
check_taskbar
stop_panel
timeout 15 "$binary"
wait_state Normal

start_panel accept
wait_tray_only
menu=$(gdbus call --session --dest "$(head -1 "$scratch/item")" --object-path /MenuBar \
  --method com.canonical.dbusmenu.GetLayout 0 1 "['label']")
[[ $menu == *"Codex · Weekly"* && $menu == *"Quit VibeBar"* ]]

# The watcher can stay alive while the host goes away and comes back.
close_to_tray
set_host false
check_taskbar
timeout 15 "$binary"
wait_state Normal
set_host true
wait_tray_only
close_to_tray
stop_panel
check_taskbar
echo 'Linux tray registration, quota menu, host and watcher recovery passed.'
