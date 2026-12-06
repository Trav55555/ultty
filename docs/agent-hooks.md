# Agent Status Hooks & Fleet Console

Ultty panes track structured status (`idle`, `working`, `waiting`, `done`, `error`, plus optional progress and `--attention`) via `ulttyctl --pane "$ULTTY_PANE" status ...`. Those statuses surface directly in:

- Local and remote (`ultty --attach`) tab bar indicators,
- macOS/desktop user-attention notifications when a remote pane transitions to `waiting` or `error`,
- The live dual-mode `agent-console fleet` overview TUI, and
- Any orchestrator using `ulttyctl mcp` (`list_panes` / `subscribe_v2`).

## 1. Install the status hook helper

```sh
mkdir -p ~/.local/share/ultty/agent-hooks
install -m 755 dist/agent-hooks/ultty-agent-status.sh ~/.local/share/ultty/agent-hooks/ultty-agent-status.sh
```

The script exits `0` silently when `ULTTY_PANE` is unset or `ulttyctl` is absent, so it is safe to enable globally.

## 2. Wire into Claude Code (`~/.claude/settings.json`)

```json
{
  "hooks": {
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "~/.local/share/ultty/agent-hooks/ultty-agent-status.sh --claude-hook"
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "~/.local/share/ultty/agent-hooks/ultty-agent-status.sh --claude-hook"
          }
        ]
      }
    ],
    "Notification": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "~/.local/share/ultty/agent-hooks/ultty-agent-status.sh --claude-hook"
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "~/.local/share/ultty/agent-hooks/ultty-agent-status.sh --claude-hook"
          }
        ]
      }
    ],
    "SessionEnd": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "~/.local/share/ultty/agent-hooks/ultty-agent-status.sh --claude-hook"
          }
        ]
      }
    ]
  }
}
```

## 3. Direct CLI mode (Codex, Gemini, `agy`, or scripts)

```sh
~/.local/share/ultty/agent-hooks/ultty-agent-status.sh working "running test suite"
~/.local/share/ultty/agent-hooks/ultty-agent-status.sh waiting "approve deploy" --attention
~/.local/share/ultty/agent-hooks/ultty-agent-status.sh done "PR ready"
~/.local/share/ultty/agent-hooks/ultty-agent-status.sh error "build failed" --attention
~/.local/share/ultty/agent-hooks/ultty-agent-status.sh clear
```

## 4. Live Fleet Console (`agent-console fleet`)

Run `agent-console fleet` inside a tab of your local Ultty or persistent `ultty-session` host (or pass `--pid <host-pid>` from outside):

```sh
agent-console fleet
agent-console fleet --pid 12345
```

- Renders natively inside Ultty (including over `ultty --attach`) and falls back to ANSI in any terminal.
- Subscribes to `ulttyctl subscribe-v2` so status transitions refresh immediately without scraping tmux panes.
- Sorts panes by urgency (`error` → `waiting` → `working` → `done` → `idle`).
- Keys: `j`/`k` or arrows navigate, `Enter` focuses the selected pane, `i` opens an inline prompt to send an explicit targeted reply to that pane ID, `r` forces a refresh, `q` quits.
