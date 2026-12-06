#!/usr/bin/env bash
set -euo pipefail

if [[ -z "${ULTTY_PANE:-}" ]]; then
  exit 0
fi

ULTTYCTL_BIN="${ULTTYCTL_BIN:-ulttyctl}"
if ! command -v "$ULTTYCTL_BIN" >/dev/null 2>&1; then
  exit 0
fi

send_status() {
  local state="$1"
  shift
  if [[ "$state" == "clear" ]]; then
    "$ULTTYCTL_BIN" --pane "$ULTTY_PANE" status clear >/dev/null 2>&1 || true
  else
    "$ULTTYCTL_BIN" --pane "$ULTTY_PANE" status "$state" "$@" >/dev/null 2>&1 || true
  fi
}

if [[ "${1:-}" == "--claude-hook" ]]; then
  payload="$(cat || true)"
  if [[ -z "$payload" ]]; then
    exit 0
  fi
  mapped="$(python3 - "$payload" <<'PY'
import json
import sys

try:
    data = json.loads(sys.argv[1])
except Exception:
    sys.exit(0)

event = str(data.get("hook_event_name") or "").strip()

def short(text, limit=48):
    cleaned = " ".join(str(text or "").split())
    if len(cleaned) <= limit:
        return cleaned
    return cleaned[: limit - 1] + "…"

if event == "UserPromptSubmit":
    prompt = short(data.get("prompt"))
    print(f"working\t{prompt or 'thinking'}\t0")
elif event == "PreToolUse":
    tool = short(data.get("tool_name") or "tool", 32)
    print(f"working\t{tool}\t0")
elif event == "Notification":
    ntype = str(data.get("notification_type") or "")
    msg = short(data.get("message") or data.get("title") or ntype or "needs input")
    attn = "1" if ntype in ("permission_prompt", "elicitation_dialog", "idle_prompt", "") else "0"
    print(f"waiting\t{msg}\t{attn}")
elif event == "Stop":
    print("done\tready for input\t0")
elif event == "SessionEnd":
    print("clear\t\t0")
PY
)"
  if [[ -z "$mapped" ]]; then
    exit 0
  fi
  IFS=$'\t' read -r state label attn <<<"$mapped"
  if [[ "$state" == "clear" ]]; then
    send_status clear
  elif [[ "$attn" == "1" ]]; then
    if [[ -n "$label" ]]; then
      send_status "$state" "$label" --attention
    else
      send_status "$state" --attention
    fi
  else
    if [[ -n "$label" ]]; then
      send_status "$state" "$label"
    else
      send_status "$state"
    fi
  fi
  exit 0
fi

if [[ $# -lt 1 ]]; then
  echo "usage: ultty-agent-status.sh --claude-hook" >&2
  echo "       ultty-agent-status.sh <idle|working|waiting|done|error|clear> [label...] [--progress N%] [--attention]" >&2
  exit 2
fi

state="$1"
shift
case "$state" in
  idle | working | waiting | done | error | clear)
    send_status "$state" "$@"
    ;;
  *)
    echo "unknown status state: $state" >&2
    exit 2
    ;;
esac
