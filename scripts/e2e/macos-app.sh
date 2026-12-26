#!/usr/bin/env bash
# macOS: open Ultty.app, close its only window and see it leave the screen
# with the app still running, then open the app again (as a click on its Dock
# icon does) and get a window back.
#
# Then the same Close button in `ultty --attach`, which has to end it.
# Both are clicked with the mouse, which the terminal running this needs
# macOS's accessibility permission for.
#
#   scripts/e2e/macos-app.sh ULTTY_APP ULTTYCTL ULTTY_SESSION [screenshot.png]
set -euo pipefail
app=$(cd "$1" && pwd)
ctl=$2
session_host=$3
shot=${4:-}
exe="$app/Contents/MacOS/ultty"
unset ULTTY_SOCKET ULTTY_AUTH_TOKEN ULTTY_PANE ULTTY_PID

pid=""
host_pid=""
cleanup() {
    [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
    [ -z "$host_pid" ] || kill "$host_pid" 2>/dev/null || true
}
trap cleanup EXIT
fail() {
    echo "FAIL: $*" >&2
    if [ -n "$pid" ]; then
        "$ctl" --pid "$pid" -v --read-timeout 2 --json windows >&2 || true
        sample "$pid" 1 -mayDie 2>/dev/null | sed -n '/Call graph/,/Total number/p' | head -80 >&2 || true
    fi
    echo "-- Ultty's output" >&2
    tail -40 "$helper/ultty.log" >&2 || true
    sleep 3
    find ~/Library/Logs/DiagnosticReports -name 'ultty*' -newer "$helper/onscreen" \
        -exec head -c 6000 {} \; >&2 2>/dev/null || true
    [ -z "$shot" ] || capture
    exit 1
}
# Screen capture waits for ever if macOS asks for permission.
capture() {
    screencapture -x "$shot" &
    local capture_pid=$!
    for _ in $(seq 20); do
        kill -0 "$capture_pid" 2>/dev/null || return 0
        sleep 0.5
    done
    kill "$capture_pid" 2>/dev/null || true
    echo "no screenshot: screencapture did not finish" >&2
}
if pgrep -f "$exe" >/dev/null; then
    echo "$app is already running; quit it first" >&2
    exit 2
fi

helper=$(mktemp -d)
cat >"$helper/onscreen.swift" <<'SWIFT'
import CoreGraphics
let pid = Int(CommandLine.arguments[1])!
let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
let windows = list.filter { $0["kCGWindowOwnerPID"] as? Int == pid && $0["kCGWindowLayer"] as? Int == 0 }
if CommandLine.arguments.count < 3 {
    print(windows.count)
} else {
    // Click the Close button at the right end of the window's title bar.
    let bounds = CGRect(dictionaryRepresentation: windows[0]["kCGWindowBounds"] as! CFDictionary)!
    let close = CGPoint(x: bounds.maxX - 24, y: bounds.minY + 22)
    print("clicking \(close) of \(bounds)")
    for type in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] {
        CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: close, mouseButton: .left)!
            .post(tap: .cghidEventTap)
        usleep(150_000)
    }
}
SWIFT
swiftc -o "$helper/onscreen" "$helper/onscreen.swift"

# Wait until Ultty lists $1 windows and the screen shows as many.
expect_windows() {
    local listed="" shown="" deadline=$((SECONDS + 40))
    while [ "$SECONDS" -lt "$deadline" ]; do
        listed=$("$ctl" --pid "$pid" --read-timeout 2 --json windows 2>/dev/null |
            python3 -c 'import json,sys; print(len(json.load(sys.stdin)["windows"]))' 2>/dev/null || true)
        shown=$("$helper/onscreen" "$pid")
        [ "$listed" = "$1" ] && [ "$shown" = "$1" ] && { echo "ok: $2"; return; }
        kill -0 "$pid" 2>/dev/null || fail "Ultty exited: $2"
        sleep 0.5
    done
    fail "$2: Ultty lists ${listed:-no answer}, the screen shows $shown, expected $1"
}

open --stdout "$helper/ultty.log" --stderr "$helper/ultty.log" "$app"
for _ in $(seq 60); do
    pid=$(pgrep -f "$exe" | head -1 || true)
    [ -n "$pid" ] && break
    sleep 0.5
done
[ -n "$pid" ] || fail "Ultty.app did not start"
expect_windows 1 "after opening the app"
[ -z "$shot" ] || { sleep 2; capture; }
"$helper/onscreen" "$pid" close
expect_windows 0 "after closing the only window"
open "$app"
expect_windows 1 "after opening the running app again"
kill "$pid"
pid=""

# Wait for up to $1 seconds until the rest of the arguments succeed.
within() {
    local deadline=$((SECONDS + $1))
    shift
    until "$@"; do
        [ "$SECONDS" -lt "$deadline" ] || return 1
        sleep 0.3
    done
}
name="macos-app-$$"
"$session_host" host "$name" >"$helper/host.log" 2>&1 &
host_pid=$!
sleep 2
"$exe" --attach "$name" >"$helper/ultty.log" 2>&1 &
pid=$!
shows_a_window() { [ "$("$helper/onscreen" "$pid")" = 1 ]; }
has_ended() { ! kill -0 "$pid" 2>/dev/null; }
within 30 shows_a_window || { cat "$helper/host.log" >&2; fail "ultty --attach shows no window"; }
sleep 2
"$helper/onscreen" "$pid" close
within 5 has_ended || fail "the Close button did not end ultty --attach"
pid=""
echo "ok: the Close button ends ultty --attach"
echo "macos-app: ok"
