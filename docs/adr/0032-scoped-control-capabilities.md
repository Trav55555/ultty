# ADR 0032: Scoped Control-Plane Capabilities

## Status

**Accepted — Slices 1–3 implemented** (2026-12-14). Closes
[Issue #241](https://git.traversannan.com/trav/ultty/issues/241).

## Context

### The problem

Every child process spawned inside Ultty inherits `ULTTY_SOCKET`, and the
control auth token file (`ultty-auth-<pid>.token`, mode `0600`) is readable by
any process running under the same user account.

PR #242 (`3e3537f`) closed the accidental-targeting half of Issue #241:
- PTY input requests (`SendText`, `SendKey`, `SendRaw`, `RunCommand`,
  `RunCommandAndWait`) must explicitly name a target pane (`TARGET_REQUIRED`,
  code 16).
- Input to a pane whose foreground program is a terminal multiplexer client
  (`tmux`, `screen`, `zellij`) is refused unless `through_multiplexer: true`
  (`MULTIPLEXER_TARGET`, code 17).
- `ultty::audit` logs every authentication, target resolution, foreground
  program, and refusal.

Even with explicit targeting, a single process-wide token means any automation
tool, MCP client, or test harness handed the control token can still read and
drive **every** tab, pane, and window in the Ultty process.

### Requirements

1. **Least privilege per client:** Mint a capability token scoped to one pane
   (`ControlScope::Pane`) or one tab (`ControlScope::Tab`), with explicit
   permission flags (`Read`, `Input`).
2. **Instant revocation:** Revoking a grant takes effect immediately, including
   for already-authenticated connections and batched requests.
3. **No privilege escalation:** Scoped tokens cannot mint, list, or revoke
   tokens, nor perform window-, workspace-, or process-wide operations.
4. **No secret persistence or leakage:** Scoped tokens live only in the owner
   process's memory (they vanish when Ultty exits), never appear in
   `ultty::audit` logs, and are never returned by `ListTokens`.
5. **Backwards compatibility:** The existing `ultty-auth-<pid>.token` master
   token retains full authority so existing scripts, `ultty --quick`, and
   `ulttyctl` keep working without changes. `CONTROL_VERSION` remains `2`; the
   new operations are advertised via `Describe`.
6. **Uniform enforcement:** Both the GUI process (`ultty`) and the persistent
   session host (`ultty-session`) enforce scoped capabilities through the same
   shared `ControlServer` + `pin_control_target` choke point.

## Decision

### 1. Two-tier credentials on the control socket

`ControlServer` tracks each connection's `ClientAuthority`:

- `Unauthenticated`: may only call `Ping`, `Version`, `Authenticate`,
  `WithToken`, and `WithOwner`.
- `Master`: presented the process token from `ultty-auth-<pid>.token`; has
  unrestricted authority and is the only tier permitted to call `IssueToken`,
  `RevokeToken`, and `ListTokens`.
- `Scoped(grant_id)`: presented an active, unrevoked, unexpired capability
  token (`ultty_cap_<64 hex chars>`, 256 bits from `/dev/urandom`). Token
  lookup uses constant-time byte comparison (`token_matches`) across active
  grants in a bounded `CapabilityStore` (`MAX_CAPABILITY_GRANTS = 256`).

### 2. Scopes and permissions

```rust
pub enum ControlScope {
    Pane { pane: u64 },
    Tab { tab: u64 },
}

pub enum ControlPermission {
    Read,
    Input,
}
```

| Request category | Required tier / permission | Scope rule |
|---|---|---|
| `Ping`, `Version`, `Describe`, `Authenticate`, `WithToken`, `WithOwner`, `Batch` | Any authenticated (or unauthenticated for liveness/auth) | Batch members checked individually |
| `GetText`, `GetSelection`, `LastCommand`, `Regions`, `Images`, `ProgramStatus`, `Search`, `WaitFor`, `Subscribe`, `SubscribeV2`, `JobStatus`, `WaitJob` | `Read` | Target pane must belong to `scope` (omitted target on `Subscribe`/`SubscribeV2` is refused) |
| `ListPanes` | `Read` | Response filtered to panes inside `scope` |
| `SendText`, `SendKey`, `SendRaw`, `RunCommand`, `RunCommandAndWait`, `InvokeAction`, `SetPaneStatus`, `PushOverride`, `ClearOverride` | `Input` | Target pane must belong to `scope`; explicit target and multiplexer guard (#242) still apply |
| `IssueToken`, `RevokeToken`, `ListTokens`, `NewWindow`, `CloseWindow`, `ListWindows`, `MoveTab`, `ToggleQuick`, `ShowQuick`, `HideQuick`, `NewTab`, `SplitPane`, `SwitchTab`, `CloseTab`, `ListTabs`, `WorkspaceList`, `WorkspaceSave`, `FocusPane`, `ZoomPane`, `SwapPanes`, `FocusWindow`, `ToggleFullscreen`, `Resize`, `SetOpacity`, `Screenshot`, `GetInfo` | `Master` only | Refused for scoped tokens with error code `18` (`SCOPE_DENIED`) |

### 3. Wire protocol and CLI

- `ControlRequest::IssueToken { scope, permissions, label, ttl_ms }` ->
  `ControlData::TokenIssued { grant, token }`
- `ControlRequest::RevokeToken { id }` -> `ControlResponse::Ok`
- `ControlRequest::ListTokens` -> `ControlData::Tokens { grants }`
- Error code `18` (`SCOPE_DENIED`) on out-of-scope or missing-permission calls,
  recorded in `ultty::audit`.
- CLI (`ulttyctl`):
  - `ulttyctl token issue (--pane N | --tab N) [--read] [--input] [--label TEXT] [--ttl SECS]`
    (defaults to `--read` only when neither `--read` nor `--input` is passed)
  - `ulttyctl token revoke <id>`
  - `ulttyctl token list`
  - Consumers pass the issued token via the existing `ULTTY_AUTH_TOKEN`
    environment variable.

### 4. Revocation and TTL semantics

- Calling `RevokeToken { id }` marks the grant inactive in `CapabilityStore`
  and immediately clears `ClientAuthority::Scoped(id)` on every connected
  client holding that grant.
- Grants with `ttl_ms` expire automatically; `is_client_authenticated` checks
  grant liveness against `Instant::now()` on every dispatch.
- Grants are held strictly in memory and are bounded to 256 live grants (with
  expired/revoked entries pruned before checking the cap).

## Slices

| Slice | Status | Contents |
|---|---|---|
| 1 | **Done** (2026-11-29) | `ControlScope`, `ControlPermission`, `TokenGrantInfo`, `IssueToken`/`RevokeToken`/`ListTokens` wire messages, in-memory `CapabilityStore`, constant-time matching, instant revocation, `SCOPE_DENIED` (18) enforcement in `ControlServer` + `pin_control_target` across `ultty` and `ultty-session`, scoped `ListPanes` filtering, `ultty::audit` logging, `ulttyctl token issue/revoke/list` CLI |
| 2 | **Done** (2026-12-14) | Opt-in per-pane scoped `ULTTY_AUTH_TOKEN` injection (`[behavior] scoped_pane_tokens = "off" \| "read" \| "read-input"` and `ultty-session host --scoped-pane-tokens`) backed by `SharedCapabilityStore`, with automatic revocation when a pane closes or fails to spawn |
| 3 | **Done** (2026-12-14) | Remote multiplexer detection hints (`remote_multiplexer_hint` inspecting remote-transport `ssh`/`slogin`/`mosh-client` command lines and live OSC titles for `tmux`/`screen`/`zellij`, enforced via `MULTIPLEXER_TARGET` / `--through-multiplexer`) |
