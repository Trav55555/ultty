#!/usr/bin/env bash
# macOS: open Ultty.app, close its only window and see it leave the screen
# with the app still running, then open the app again (as a click on its Dock
# icon does) and get a window back.
#
#   scripts/e2e/macos-app.sh ULTTY_APP ULTTYCTL [screenshot.png]
set -euo pipefail
app=$(cd "$1" && pwd)
ctl=$2
shot=${3:-}
exe="$app/Contents/MacOS/ultty"
unset ULTTY_SOCKET ULTTY_AUTH_TOKEN ULTTY_PANE ULTTY_PID

pid=""
cleanup() { [ -z "$pid" ] || kill "$pid" 2>/dev/null || true; }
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
print(list.filter { $0["kCGWindowOwnerPID"] as? Int == pid && $0["kCGWindowLayer"] as? Int == 0 }.count)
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

open --stdout "$helper/ultty.log" --stderr "$helper/ultty.log" --env RUST_BACKTRACE=1 "$app"
for _ in $(seq 60); do
    pid=$(pgrep -f "$exe" | head -1 || true)
    [ -n "$pid" ] && break
    sleep 0.5
done
[ -n "$pid" ] || fail "Ultty.app did not start"
expect_windows 1 "after opening the app"
[ -z "$shot" ] || { sleep 2; capture; }
first=$("$ctl" --pid "$pid" --json windows |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["windows"][0]["id"])')
"$ctl" --pid "$pid" close-window "$first"
expect_windows 0 "after closing the only window"
open "$app"
expect_windows 1 "after opening the running app again"
echo "macos-app: ok"
