#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
HOOK="$ROOT/dist/agent-hooks/ultty-agent-status.sh"

TMPDIR_TEST="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_TEST"' EXIT

LOG="$TMPDIR_TEST/calls.log"
STUB="$TMPDIR_TEST/ulttyctl"
cat >"$STUB" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$LOG"
EOF
chmod +x "$STUB"

# 1. No-op outside Ultty (ULTTY_PANE unset)
env -u ULTTY_PANE ULTTYCTL_BIN="$STUB" bash "$HOOK" working "ignored"
if [[ -s "$LOG" ]]; then
  echo "expected no calls when ULTTY_PANE is unset" >&2
  exit 1
fi

# 2. Direct CLI mode
ULTTY_PANE=7 ULTTYCTL_BIN="$STUB" bash "$HOOK" working "building" --progress 50%
ULTTY_PANE=7 ULTTYCTL_BIN="$STUB" bash "$HOOK" waiting "approve deploy" --attention
ULTTY_PANE=7 ULTTYCTL_BIN="$STUB" bash "$HOOK" clear

# 3. Claude Code hook JSON mode
printf '%s' '{"hook_event_name":"UserPromptSubmit","prompt":"fix macos build"}' \
  | ULTTY_PANE=12 ULTTYCTL_BIN="$STUB" bash "$HOOK" --claude-hook
printf '%s' '{"hook_event_name":"PreToolUse","tool_name":"Bash"}' \
  | ULTTY_PANE=12 ULTTYCTL_BIN="$STUB" bash "$HOOK" --claude-hook
printf '%s' '{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Allow git push?"}' \
  | ULTTY_PANE=12 ULTTYCTL_BIN="$STUB" bash "$HOOK" --claude-hook
printf '%s' '{"hook_event_name":"Stop"}' \
  | ULTTY_PANE=12 ULTTYCTL_BIN="$STUB" bash "$HOOK" --claude-hook
printf '%s' '{"hook_event_name":"SessionEnd"}' \
  | ULTTY_PANE=12 ULTTYCTL_BIN="$STUB" bash "$HOOK" --claude-hook

expected="$(cat <<'EOF'
--pane 7 status working building --progress 50%
--pane 7 status waiting approve deploy --attention
--pane 7 status clear
--pane 12 status working fix macos build
--pane 12 status working Bash
--pane 12 status waiting Allow git push? --attention
--pane 12 status done ready for input
--pane 12 status clear
EOF
)"

actual="$(cat "$LOG")"
if [[ "$actual" != "$expected" ]]; then
  echo "unexpected ulttyctl calls:" >&2
  diff -u <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
  exit 1
fi

echo "agent hook tests passed"
