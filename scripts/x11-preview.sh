#!/usr/bin/env bash
# Headless X11 screenshots for the desktop layout. Runs only in CI; see
# .github/workflows/desktop-ui.yml. The Xvfb display is isolated from the host.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${1:-/tmp/bamdad-x11}"
BIN="${BAMDAD_BIN:-$ROOT/target/debug/bamdad}"
DATA="$OUT/data"

rm -rf "$OUT"
mkdir -p "$DATA"
python3 "$ROOT/scripts/seed-preview-store.py" "$DATA/bamdad/profiles.json"

export XDG_DATA_HOME="$DATA"
export BIN OUT
export SLINT_BACKEND="winit-software"
export BAMDAD_PREVIEW_TUNNEL="${BAMDAD_PREVIEW_TUNNEL:-10.0.0.2/32}"
export BAMDAD_PREVIEW_COUNTRY="${BAMDAD_PREVIEW_COUNTRY:-NL}"
export BAMDAD_PREVIEW_USER_IP="${BAMDAD_PREVIEW_USER_IP:-203.0.113.9}"
export BAMDAD_PREVIEW_USER_IP6="${BAMDAD_PREVIEW_USER_IP6:-2001:db8::9}"
export BAMDAD_PREVIEW_USER_COUNTRY="${BAMDAD_PREVIEW_USER_COUNTRY:-IR}"

xvfb-run -a --server-args="-screen 0 1920x1080x24" bash -c '
set -euo pipefail
"$BIN" >"$OUT/app.log" 2>&1 &
app=$!
trap "kill $app 2>/dev/null || true" EXIT

win=""
for _ in $(seq 1 100); do
    win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
    [ -n "$win" ] && break
    sleep 0.2
done
if [ -z "$win" ]; then
    echo "desktop-ui-window-missing" >&2
    cat "$OUT/app.log" >&2 || true
    exit 1
fi

for width in 1920 1280 900 420; do
    xdotool windowsize "$win" "$width" 1000
    sleep 1.5
    import -window "$win" "$OUT/bamdad-$width.png"
    echo "captured $OUT/bamdad-$width.png"
done

# A second launch exits through Brazil, which is far enough from the German
# endpoint to exercise the zoomed flat-map mode.
kill "$app" 2>/dev/null || true
wait "$app" 2>/dev/null || true
BAMDAD_PREVIEW_COUNTRY=BR "$BIN" >"$OUT/map.log" 2>&1 &
app=$!
win=""
for _ in $(seq 1 100); do
    win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
    [ -n "$win" ] && break
    sleep 0.2
done
if [ -z "$win" ]; then
    echo "desktop-ui-map-window-missing" >&2
    cat "$OUT/map.log" >&2 || true
    exit 1
fi
xdotool windowsize "$win" 1280 1000
sleep 1.5
import -window "$win" "$OUT/bamdad-map.png"
echo "captured $OUT/bamdad-map.png"

# A third launch stays disconnected so only the server location is drawn.
kill "$app" 2>/dev/null || true
wait "$app" 2>/dev/null || true
env -u BAMDAD_PREVIEW_TUNNEL "$BIN" >"$OUT/idle.log" 2>&1 &
app=$!
win=""
for _ in $(seq 1 100); do
    win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
    [ -n "$win" ] && break
    sleep 0.2
done
if [ -z "$win" ]; then
    echo "desktop-ui-idle-window-missing" >&2
    cat "$OUT/idle.log" >&2 || true
    exit 1
fi
xdotool windowsize "$win" 1280 1000
sleep 1.5
import -window "$win" "$OUT/bamdad-idle.png"
echo "captured $OUT/bamdad-idle.png"

# A launch where the user, server, and exit all share a country so the map
# merges them into one three-row card.
kill "$app" 2>/dev/null || true
wait "$app" 2>/dev/null || true
BAMDAD_PREVIEW_COUNTRY=DE BAMDAD_PREVIEW_USER_COUNTRY=DE "$BIN" >"$OUT/merged.log" 2>&1 &
app=$!
win=""
for _ in $(seq 1 100); do
    win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
    [ -n "$win" ] && break
    sleep 0.2
done
if [ -z "$win" ]; then
    echo "desktop-ui-merged-window-missing" >&2
    cat "$OUT/merged.log" >&2 || true
    exit 1
fi
xdotool windowsize "$win" 1280 1000
sleep 1.5
import -window "$win" "$OUT/bamdad-merged.png"
echo "captured $OUT/bamdad-merged.png"

# Capture one short-lived launch with a preview flag. The default exported
# BAMDAD_PREVIEW_TUNNEL makes the route/cards and traffic data available.
capture_window() {
    name="$1"
    width="$2"
    shift 2
    kill "$app" 2>/dev/null || true
    wait "$app" 2>/dev/null || true
    env "$@" "$BIN" >"$OUT/$name.log" 2>&1 &
    app=$!
    win=""
    for _ in $(seq 1 100); do
        win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
        [ -n "$win" ] && break
        sleep 0.2
    done
    if [ -z "$win" ]; then
        echo "desktop-ui-$name-window-missing" >&2
        cat "$OUT/$name.log" >&2 || true
        exit 1
    fi
    xdotool windowsize "$win" "$width" 1000
    sleep 1.5
    import -window "$win" "$OUT/bamdad-$name.png"
    echo "captured $OUT/bamdad-$name.png"
}

capture_window network 1280 BAMDAD_PREVIEW_PAGE=1
capture_window settings-phone 420 BAMDAD_PREVIEW_PAGE=1
capture_window settings-about 420 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-600
capture_window settings-about-2 420 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-1400
capture_window settings-logs-phone 420 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-1400 BAMDAD_PREVIEW_SEED_LOGS=1
capture_window settings-about-banner 1280 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_UPDATE_STATE=0
capture_window settings-update-progress 1280 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_UPDATE_STATE=1
capture_window settings-update-starting 1280 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_UPDATE_STATE=1 BAMDAD_PREVIEW_UPDATE_PROGRESS=0
capture_window settings-update-phone 420 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-2050 BAMDAD_PREVIEW_UPDATE_STATE=0
capture_window settings-update-starting-phone 420 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-2050 BAMDAD_PREVIEW_UPDATE_STATE=1 BAMDAD_PREVIEW_UPDATE_PROGRESS=0
capture_window settings-update-android 420 BAMDAD_PREVIEW_MOBILE=1 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-2050 BAMDAD_PREVIEW_UPDATE_STATE=0
capture_window font-scale 420 BAMDAD_PREVIEW_FONT_SCALE=1.3
capture_window font-scale-settings 420 BAMDAD_PREVIEW_PAGE=2 BAMDAD_PREVIEW_FONT_SCALE=1.3
capture_window fonts 1280 BAMDAD_PREVIEW_SELECT=preview-fonts
capture_window fonts-phone 420 BAMDAD_PREVIEW_SELECT=preview-fonts
capture_window update-header 1280 BAMDAD_PREVIEW_UPDATE_STATE=0
capture_window update-header-progress 1280 BAMDAD_PREVIEW_UPDATE_STATE=1
capture_window update-header-starting 420 BAMDAD_PREVIEW_UPDATE_STATE=1 BAMDAD_PREVIEW_UPDATE_PROGRESS=0
capture_window update-header-ready 420 BAMDAD_PREVIEW_UPDATE_STATE=4
capture_window update-download 420 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-1400 BAMDAD_PREVIEW_UPDATE_STATE=1
capture_window update-paused 420 BAMDAD_PREVIEW_PAGE=5 BAMDAD_PREVIEW_SETTINGS_SCROLL=-1400 BAMDAD_PREVIEW_UPDATE_STATE=2
capture_window locale-persian 420 BAMDAD_PREVIEW_PAGE=2 LANGUAGE= LC_ALL= LANG=fa_IR.UTF-8
capture_window locale-persian-profiles 420 LANGUAGE= LC_ALL= LANG=fa_IR.UTF-8
capture_window locale-fallback 420 BAMDAD_PREVIEW_PAGE=2 LANGUAGE= LC_ALL= LANG=de_DE.UTF-8
capture_window connecting 420 BAMDAD_PREVIEW_CONNECTING=1
capture_window connecting-wide 900 BAMDAD_PREVIEW_CONNECTING=1
capture_window subscription 1280 BAMDAD_PREVIEW_SELECT=preview-sub-premium BAMDAD_PREVIEW_EXPAND=sub-premium
capture_window updating 1280 BAMDAD_PREVIEW_SELECT=preview-sub-premium BAMDAD_PREVIEW_EXPAND=sub-premium BAMDAD_PREVIEW_UPDATING=sub-premium
capture_window close 1280 BAMDAD_PREVIEW_CLOSE=1
capture_window github 1280 BAMDAD_PREVIEW_GITHUB=1
capture_window hop 1280 BAMDAD_PREVIEW_HOP=1
capture_window editor 1280 BAMDAD_PREVIEW_EDITOR=1
capture_window sheet-rename 420 BAMDAD_PREVIEW_SHEET=1 BAMDAD_PREVIEW_RENAME=1

# A fourth launch opens the Inspector bottom sheet on the phone layout.
kill "$app" 2>/dev/null || true
wait "$app" 2>/dev/null || true
BAMDAD_PREVIEW_SHEET=1 "$BIN" >"$OUT/sheet.log" 2>&1 &
app=$!
win=""
for _ in $(seq 1 100); do
    win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
    [ -n "$win" ] && break
    sleep 0.2
done
if [ -z "$win" ]; then
    echo "desktop-ui-sheet-window-missing" >&2
    cat "$OUT/sheet.log" >&2 || true
    exit 1
fi
xdotool windowsize "$win" 420 1000
sleep 1.5
import -window "$win" "$OUT/bamdad-sheet.png"
echo "captured $OUT/bamdad-sheet.png"

# A fourth launch opens Appearance so the CSD/system-frame toggle is visible.
kill "$app" 2>/dev/null || true
wait "$app" 2>/dev/null || true
BAMDAD_PREVIEW_PAGE=2 "$BIN" >"$OUT/appearance.log" 2>&1 &
app=$!
win=""
for _ in $(seq 1 100); do
    win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
    [ -n "$win" ] && break
    sleep 0.2
done
if [ -z "$win" ]; then
    echo "desktop-ui-appearance-window-missing" >&2
    cat "$OUT/appearance.log" >&2 || true
    exit 1
fi
xdotool windowsize "$win" 1280 800
sleep 1.5
import -window "$win" "$OUT/bamdad-appearance.png"
echo "captured $OUT/bamdad-appearance.png"

# Switch language live from Settings -> Appearance (Persian pill) and capture.
xdotool mousemove --window "$win" 980 400 click 1
sleep 1.5
import -window "$win" "$OUT/bamdad-appearance-language-switched.png"
echo "captured $OUT/bamdad-appearance-language-switched.png"

# A third launch opens the QR dialog for the selected profile.
kill "$app" 2>/dev/null || true
wait "$app" 2>/dev/null || true
BAMDAD_PREVIEW_QR=preview-ss "$BIN" >"$OUT/qr.log" 2>&1 &
app=$!
win=""
for _ in $(seq 1 100); do
    win="$(xdotool search --name "^Bamdad$" 2>/dev/null | head -1 || true)"
    [ -n "$win" ] && break
    sleep 0.2
done
if [ -z "$win" ]; then
    echo "desktop-ui-qr-window-missing" >&2
    cat "$OUT/qr.log" >&2 || true
    exit 1
fi
xdotool windowsize "$win" 1280 800
sleep 1.5
import -window "$win" "$OUT/bamdad-qr.png"
echo "captured $OUT/bamdad-qr.png"
'

ls -lh "$OUT"/*.png
