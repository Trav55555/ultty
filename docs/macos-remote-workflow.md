# Remote macOS workflow

Run a persistent `ultty-session` host on a Linux machine and attach to it from an Apple Silicon Mac with `ultty --attach`. Shells, coding agents, and native `ulttui` apps stay alive on the Linux host when you close the Mac window, switch networks, or put the laptop to sleep.

- **Linux host** runs `ultty-session host work`, `ulttyctl`, `agent-console fleet`, and `ultty-agent-status.sh`.
- **macOS client** runs `ultty --attach work --ssh <host> --grant-via-ssh` over SSH or Tailscale.

## Set up the Linux host

### Build and install host binaries

From a checkout of this repository on the Linux host, build `ultty-session`, `ulttyctl`, and `agent-console`, then install them into `~/.local/bin` along with the agent status hook helper.

```sh
# Headless build works without X11 or Wayland headers:
cargo build --locked --release -p ultty --no-default-features --bin ultty-session --bin ulttyctl
cargo build --locked --release -p agent-console --bin agent-console

mkdir -p ~/.local/bin ~/.local/share/ultty/agent-hooks
install -m 755 target/release/ultty-session target/release/ulttyctl target/release/agent-console ~/.local/bin/
install -m 755 dist/agent-hooks/ultty-agent-status.sh ~/.local/share/ultty/agent-hooks/ultty-agent-status.sh
```

For versioned release bundles and rollback procedures, see [Deploying a persistent session host](deployment/session-host.md).

### Run `ultty-session` under systemd

Create `~/.config/systemd/user/ultty-session@.service`:

```ini
[Unit]
Description=Ultty persistent session %i

[Service]
Type=simple
Environment=XDG_RUNTIME_DIR=%t
# Adjust SSH_AUTH_SOCK if your host uses ssh-agent or gpg-agent instead of gcr.
Environment=SSH_AUTH_SOCK=%t/gcr/ssh
Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=%h/.local/bin/ultty-session host %i
ExecStop=%h/.local/bin/ultty-session stop %i
Restart=no
KillMode=control-group
TimeoutStopSec=15s
```

Reload systemd and start a named session (for example `work`):

```sh
systemctl --user daemon-reload
systemctl --user start ultty-session@work.service
systemctl --user status ultty-session@work.service
```

Verify the host responds locally:

```sh
ultty-session snapshot work
```

`Restart=no` is intentional. A host crash or reboot ends the child processes, so a new host starts a fresh owner epoch instead of pretending old processes survived. If you want the user manager to stay running after SSH logout, enable lingering once with `loginctl enable-linger "$USER"`.

### Check noninteractive SSH discovery

From your Mac, check that noninteractive SSH finds `ultty-session` and sees the same `XDG_RUNTIME_DIR` that systemd uses:

```sh
ssh <host> 'command -v ultty-session; printf "SSH runtime: %s\n" "${XDG_RUNTIME_DIR:-<unset>}"; printf "user runtime: "; loginctl show-user "$(id -un)" -p RuntimePath --value'
```

If `ultty-session` is missing from the noninteractive `PATH` or `XDG_RUNTIME_DIR` is unset over SSH, add the small wrapper script described in [session host deployment](deployment/session-host.md#install-and-start).

## Install Ultty on Apple Silicon macOS

### Option A: download the verified CI tarball

GitHub Actions (`macOS CI`, `.github/workflows/macos.yml`) builds, tests, smoke-checks, and uploads an `ultty-aarch64-apple-darwin` tarball on every push to `main` (artifacts are kept for 14 days). Download the latest green run with `gh`:

```sh
RUN_ID="$(gh run list --repo Trav55555/ultty --workflow macos.yml --branch main --status success --limit 1 --json databaseId --jq '.[0].databaseId')"
mkdir -p ~/Downloads/ultty-macos-arm64
gh run download "$RUN_ID" --repo Trav55555/ultty --name ultty-aarch64-apple-darwin --dir ~/Downloads/ultty-macos-arm64
```

You can also copy a tarball downloaded elsewhere onto the Mac with `scp`.

### Option B: build from source on macOS

```sh
cargo build --locked --release -p ultty --bin ultty --bin ulttyctl --bin ultty-session
```

### Verify and install

From the directory containing the downloaded tarball and `.sha256` file:

```sh
cd ~/Downloads/ultty-macos-arm64
shasum -a 256 -c ultty-*-aarch64-apple-darwin.tar.gz.sha256

mkdir -p unpacked
tar xzf ultty-*-aarch64-apple-darwin.tar.gz -C unpacked

mkdir -p ~/.local/bin ~/.local/share/ultty
install -m 755 unpacked/ultty unpacked/ulttyctl unpacked/ultty-session ~/.local/bin/
cp -R unpacked/dist/shell-integration ~/.local/share/ultty/
tic -x unpacked/dist/terminfo/ultty.terminfo

# Unsigned CI binaries carry macOS quarantine metadata after download.
xattr -dr com.apple.quarantine ~/.local/bin/ultty ~/.local/bin/ulttyctl ~/.local/bin/ultty-session
```

The tarball also holds `Ultty.app`, the same terminal as an app with its icon for Finder, Spotlight and the Dock:

```sh
mkdir -p ~/Applications
rm -rf ~/Applications/Ultty.app
cp -R unpacked/Ultty.app ~/Applications/
xattr -dr com.apple.quarantine ~/Applications/Ultty.app
open ~/Applications/Ultty.app
```

Built from source, make it with `scripts/macos-app-bundle.sh target/release/ultty ~/Applications`. Shells opened by the app are login shells and start in your home directory. `ultty` started from a shell shows the same icon in the Dock while it runs.

Make sure `~/.local/bin` is on your `PATH` (for example `export PATH="$HOME/.local/bin:$PATH"` in `~/.zshrc`), then check:

```sh
ultty --version
```

### Optional drop-down quick terminal

Ultty reads `~/Library/Application Support/ultty/config.toml` on macOS. To bind a system-wide drop-down terminal hotkey, add:

```toml
[quick_terminal]
position = "top"
size = "40%"
autohide = true
hotkey = "cmd+grave"
```

See [Quick Terminal](quick-terminal.md) for window behavior across Spaces and full-screen apps.

## Attach from macOS

Open the remote `work` session in one command:

```sh
ultty --attach work --ssh <host> --grant-via-ssh
```

What the command does:

1. `ultty` invokes `ultty-session grant-stdio` over SSH to mint an ephemeral scoped grant in memory (default `--ttl 3600` seconds, max `86400`). No token file is written to disk and the host's local admin credential never leaves the host.
2. `ultty` attaches through `ultty-session attach-stdio` over SSH with `ServerAliveInterval=15` and `ServerAliveCountMax=3`.
3. The viewer draws a tab bar with per-tab status indicators (`idle`, `working`, `waiting`, `done`, `error`), clickable tabs, close buttons, `+` for a new remote shell tab, and split buttons.
4. When the Mac window is unfocused and a remote pane enters `waiting` or `error`, macOS bounces the Dock icon.
5. On a clean transport drop (lid sleep, Wi-Fi switch, Tailscale roam), the viewer keeps the last screen visible and reconnects automatically with bounded backoff. Unconfirmed input is never replayed. Pass `--no-auto-reconnect` to disable automatic retries.

Common variations:

```sh
# Longer 8-hour grant for a full workday
ultty --attach work --ssh <host> --grant-via-ssh --ttl 28800

# Read-only observer (can scroll, select, and copy locally without taking input)
ultty --attach work --ssh <host> --grant-via-ssh --observe

# Pre-minted token file instead of SSH grant bootstrap
ultty --attach work --ssh <host> --token-file ./work-viewer.token

# Check SSH and Tailscale reachability without opening a window
ultty-session diagnostics --ssh <host> --tailscale
```

### Viewer shortcuts

| Action | macOS | Linux / cross-platform |
|---|---|---|
| Copy / paste (local clipboard) | `Cmd+C` / `Cmd+V` | `Ctrl+Shift+C` / `Ctrl+Shift+V` |
| Switch tab 1 through 9 | `Cmd+1` .. `Cmd+9` | `Alt+1` .. `Alt+9` |
| New remote shell tab | `Cmd+T` | `Ctrl+Shift+N` |
| Split pane right / down | `Cmd+D` / `Cmd+Shift+D` | Tab bar split buttons |
| Close focused pane | `Cmd+W` | Tab close button |
| Reconnect now | `Cmd+Shift+R` | `Ctrl+Shift+R` |
| Claim vacant controller lease | `Cmd+Shift+T` | `Ctrl+Shift+T` |
| Select text in mouse-tracking apps | `Shift`-drag | `Shift`-drag |

## Agent status hooks and fleet console

Each pane inside `ultty-session` tracks structured status via `ulttyctl --pane "$ULTTY_PANE" status ...`. Those updates appear in the remote tab bar, trigger Dock bounce notifications on `waiting` and `error`, and feed the `agent-console fleet` overview.

1. Wire Claude Code hooks in `~/.claude/settings.json` on the Linux host to call `~/.local/share/ultty/agent-hooks/ultty-agent-status.sh --claude-hook`. For Codex, Gemini, `agy`, or custom scripts, call the same script directly with `working`, `waiting ... --attention`, `done`, `error ... --attention`, or `clear`. See [Agent status hooks & fleet console](agent-hooks.md) for the full JSON snippet and commands.
2. In tab 1 of your attached `work` session, run:

```sh
agent-console fleet
```

`agent-console fleet` subscribes to `ulttyctl subscribe-v2` and renders natively inside Ultty (including through `ultty --attach`). It sorts panes by urgency (`error`, `waiting`, `working`, `done`, `idle`). Press `j`/`k` or arrow keys to move, `Enter` to focus a pane, `i` to send a targeted reply to that pane ID, `r` to refresh, and `q` to quit.

3. Open coding agents in additional tabs (`Cmd+T`) or splits (`Cmd+D`). You can stay in any tab or another macOS app and wait for the tab badge or Dock bounce when an agent stops for input.

## Upgrades and troubleshooting

- **Keep host and viewer compatible.** Host and viewer must support the same VT snapshot version. When upgrading `ultty-session` on the Linux host, save work, stop the host (`systemctl --user stop ultty-session@work.service`), replace the binaries, start the service, and install the matching macOS build from the same commit.
- **Window reconnected as read-only.** If another viewer holds the controller lease, or if a disconnect happened with an unconfirmed mutation, the viewer stays in observer mode instead of guessing. Press `Cmd+Shift+T` to claim a vacant lease, or close and reopen `ultty --attach ...` to start a clean controller session.
- **No host found over SSH.** Run the `ssh <host> 'command -v ultty-session; ...'` check above and confirm `XDG_RUNTIME_DIR` matches `systemctl --user show-environment`.

## Related documentation

- [Persistent terminal sessions](SESSION_ATTACHMENT.md) for protocol authority, grants, revocation, and rendering contracts
- [Deploying a persistent session host](deployment/session-host.md) for versioned Linux bundles and rollback
- [Agent status hooks & fleet console](agent-hooks.md) for Claude Code JSON hooks and `ultty-agent-status.sh` CLI flags
- [Quick terminal](quick-terminal.md) for macOS and Linux drop-down window configuration
- [Configuration](configuration.md) for `config.toml` paths and options
