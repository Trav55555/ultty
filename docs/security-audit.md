# Security Audit

Run the dependency security audit separately from the normal local build/test loop:

```bash
cargo install cargo-audit --version 0.22.1 --locked
scripts/security-audit.sh
```

The script runs `cargo audit --deny warnings` and ignores only the warning-class advisories listed below. Security vulnerabilities are not ignored, apart from the one temporary exception below.

## Accepted Warning Advisories

| Advisory | Crate | Reason |
|----------|-------|--------|
| `RUSTSEC-2026-0192` | `ttf-parser` | Unmaintained advisory. Reached through `cosmic-text` 0.19 (via `fontdb`) and `winit` 0.30 (via `sctk-adwaita` and `ab_glyph`), both `ttf-parser` 0.25.1. Remove when either dependency moves off `ttf-parser`. |
| `RUSTSEC-2026-0370` | `zvariant` | Unmaintained advisory (2026-11-05): merged into `zbus` 6 as its `wire` module, no patched release. Reached through `notify-rust` 4.18.2 (the latest release) → `zbus` 5. Remove when `notify-rust` moves to `zbus` 6; no release does yet. |
| `RUSTSEC-2026-0371` | `zbus_names` | Same as `RUSTSEC-2026-0370`: merged into `zbus` 6, reached through `notify-rust` → `zbus` 5. |
| `RUSTSEC-2026-0372` | `zvariant_derive` | Same as `RUSTSEC-2026-0370`: merged into `zbus` 6, reached through `notify-rust` → `zbus` 5. |

## Temporary vulnerability exception

| Advisory | Crate | Reason |
|----------|-------|--------|
| `RUSTSEC-2026-0724` | `zbus` 5.19 | Medium, 5.5 (2026-12-26). A D-Bus message with an unknown header field makes the connection stop reading. Fixed only in `zbus` 6.9.0, and the latest `accesskit_unix` (0.24.2) needs `zbus` 5. Accepted on 2026-12-28. |

What it means for Ultty on Linux: another program on the user's session bus,
or on the accessibility bus, can cut off desktop notifications, screen reader
support or the Wayland global hotkey until Ultty restarts. The hotkey code
uses `zbus` directly. The advisory describes no code execution or disclosure.

Remove the ignore when `accesskit_unix` releases on `zbus` 6: move Ultty's own
`zbus` dependency to 6.9 or later and `notify-rust` to 4.19.1 or later (on
`zbus` 6 already) in the same change. That also clears `RUSTSEC-2026-0370`,
`-0371` and `-0372`.

## Notes on the accepted warnings

The warning advisories are held open by upstream dependencies that have no
fixed release yet: `cosmic-text` and `winit` (`ttf-parser`) and `notify-rust`
(`zbus` 5). The renderer and TUI stack is current (wgpu 30, winit 0.30,
cosmic-text 0.19, taffy 0.15, ratatui 0.30), and the `paste`, `lru` and
`rustybuzz` advisories cleared with that upgrade.

Advisories that had semver-compatible fixes were resolved with `cargo update`
on 2026-09-22 rather than ignored: `crossbeam-epoch`, `anyhow`,
`event-listener`, `memmap2`, `rand` (both 0.8 and 0.9 lines, which retired the
former `RUSTSEC-2026-0097` ignore), and `quick-xml` (via `wayland-scanner` and
`notify-rust`, which closed `RUSTSEC-2026-0194` and `RUSTSEC-2026-0195`).
Prefer that path whenever a patched release is inside the parent's range.

On 2026-11-05 three more were resolved by targeted updates that stayed within
the MSRV of the time, 1.85 (it is now 1.90, see below):
- `tokio` 1.51.6 closes `RUSTSEC-2026-0386`, an unsound `AsyncFd::new`.
- `futures-util` 0.3.34 drops `pin-utils`, closing `RUSTSEC-2026-0441`.
- `clipboard-win` moves from a yanked release to 5.4.3.

On 2026-11-06 a full `cargo update` followed the renderer and TUI upgrade (the
MSRV was raised to 1.89 for `notify-rust` 4.18.2, and is now 1.90 because
`wgpu-hal` 30 depends on `ordered-float` 5.5, which needs it). It cleared
`RUSTSEC-2024-0436` (`paste`), `RUSTSEC-2026-0002` and `RUSTSEC-2026-0253`
(`lru`), and `RUSTSEC-2026-0206` (`rustybuzz`), so those ignores are gone.

Porygon's native client (porygon-tui), which kept its own lockfile, moved to
the porygon-ai repository on 2026-11-18; audit its `Cargo.lock` there. The
`tokio-tungstenite` path above comes from `ulttui` itself.

## Runtime hardening

The dependency audit above is one part. These are the defences in Ultty's own
code against hostile terminal output, other local processes, and oversized
input, as of the changes listed under Unreleased in
[CHANGELOG.md](../CHANGELOG.md):

| Threat | Defence |
|--------|---------|
| Pasted text closing bracketed paste early (`ESC[201~` in the clipboard) and running as typed input | Bracketed pastes drop every ESC and C1 control (U+0080 to U+009F). |
| Output setting or reading the clipboard (OSC 52) | Reads are refused. Writes can be turned off with `behavior.clipboard_write = "deny"`. OSC 52 is never written to Ultty's own stdout. |
| A link whose text and target differ (OSC 8) starting a local program | Ctrl+click opens only `http`, `https`, `mailto` and `ftp`; `file:` and other schemes are refused and logged. |
| A remote host steering where a forwarded `localhost` link connects (`behavior.remote_url_forwarding`) | Off by default. Only an explicit Ctrl+click on a loopback link with a port starts a forward; the ssh destination comes only from the pane's local `ssh` command line and must pass `valid_host`; the forward runs `ssh` without a shell, agent forwarding or prompts and listens on `127.0.0.1` only; a failed forward opens nothing. |
| A background process reading keys through an inherited `ULTTY_SOCKET` | Keys reach a socket session only while its process group (from `SO_PEERCRED`, or `LOCAL_PEERPID` on macOS) is the foreground group of the focused pane's PTY, checked on every delivery. |
| Another local user, or a second Ultty, using the control socket | Each process has its own `ultty-ctl-<pid>.sock` (mode 0600) and token in the private `ultty-<uid>` directory, removed on exit (also on SIGTERM, SIGHUP and SIGINT; a later instance sweeps files a killed one left). Authentication fails closed. |
| Terminal output making Ultty read, delete or map local files (Kitty graphics `t=f`, `t=t`, `t=s`) | Only direct transmission (`t=d`) is accepted; the other media get one fixed `EBADF` reply whatever the path, and no path is ever opened, unlinked or mapped. |
| Hostile Kitty graphics payloads (decompression bombs, huge PNG headers, endless uploads) | zlib inflates to an exact cap (the declared pixel size, or `S`, at most 32 MiB); PNG headers are checked against 16,384 px a side and 16 Mi pixels before the frame is allocated; an upload stops at 32 MiB with `EFBIG`; decoded images live under a per-screen quota (`images.storage_limit`). Replies echo only the client's ids and fixed text. Fuzzed by `kitty_graphics` and `image_decode`. |
| Oversized or split control requests and replies | Requests end at a newline or half-close, up to 1 MiB (413 beyond); malformed ones get a 400; long replies are finished on writability. |
| Unbounded native content (an in-band sender growing memory) | A region keeps at most 4 MiB of text; a session at most 64 MiB, beyond which `SetContent` and `AppendContent` are refused. |
| A `cat`ed file or remote host opening an in-band session | Sessions are not drawn, given input, or answered beyond the handshake until the app confirms them in a later read, and end after 2 s unconfirmed. See ADR 0018. |
| Shells inheriting the terminal's file descriptors (GPU buffers) | The child closes every fd above stderr before `exec`. |
| Another local user planting scripts that a spawned shell would run (shell integration files) | The scripts are built into the binary and written to a fresh 0700 directory (files 0600, `O_NOFOLLOW`), moved into place with one rename under `$XDG_RUNTIME_DIR` (or `<temp>/ultty-<uid>`, which must be a 0700 directory of ours). An existing directory is used only if it is owned by us, 0700, not a symlink, and holds exactly the expected content; otherwise injection is skipped. |
| A window larger than the GPU texture limit aborting the process | The surface is clamped to `max_texture_dimension_2d`. |

These rules are in the code, not in configuration, except `clipboard_write`
and `remote_url_forwarding`.

When any ignored advisory becomes directly reachable in Ultty code, remove the ignore and update or replace the dependency instead. `RUSTSEC-2026-0724` is the one exception, for the reason given above.
