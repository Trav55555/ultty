//! Control protocol for CLI automation (ulttyctl).
//!
//! This module defines messages for external control of ultty,
//! separate from the TUI app protocol.

use crate::{Key, Modifiers, OverrideFormat, SemanticActionKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Output format used by `ulttyctl` responses.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Human-readable plain text output.
    #[default]
    Text,
    /// Machine-readable JSON output.
    Json,
}

/// Where `SplitPane` puts the new pane relative to the focused one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitDirection {
    /// Side by side, the new pane on the right.
    Right,
    /// Stacked, the new pane below.
    Down,
}

/// Complete control socket request envelope.
///
/// `ulttyctl` sends this structure so automation can preserve argument
/// boundaries and request machine-readable responses without relying on
/// shell-like command parsing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlEnvelope {
    /// Preferred response format for this client.
    #[serde(default)]
    pub output_format: OutputFormat,
    /// Typed request to execute.
    pub request: ControlRequest,
}

/// Identity of one control owner lifetime. A reused PID has a new epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRef {
    /// Process hosting the owner.
    pub pid: u32,
    /// Random 256-bit hexadecimal lifetime identifier.
    pub epoch: String,
}

/// Position in an owner's bounded event stream, independent of pane filters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCursor {
    /// Owner whose event history this cursor addresses.
    pub owner: OwnerRef,
    /// Last event observed; zero precedes the first event.
    pub sequence: u64,
}

/// One sequenced notification. Status notifications require snapshot queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlEventRecord {
    /// Resume position after this event.
    pub cursor: EventCursor,
    /// Owner-observed notification.
    pub event: ControlEvent,
}

/// Status captured by the owner while processing a pane update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgramStatusSnapshot {
    /// Generation of the authoritative record store.
    pub generation: u64,
    /// Reason for its most recent change.
    pub reason: StatusChangeReason,
    /// Complete records at the observed generation.
    pub records: Vec<ProgramStatusRecord>,
}

/// Pane metadata and status at a control-dispatch boundary. This excludes
/// the raw PTY grid and does not claim an atomic view of all parsers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlPaneSnapshot {
    /// Current owner-observed pane metadata.
    pub pane: PaneInfo,
    /// Latest status processed by the owner.
    pub program_status: ProgramStatusSnapshot,
}

/// Why a cursor cannot be resumed; reconnect without one for a fresh snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResyncReason {
    /// The owner restarted or a different owner was selected.
    OwnerChanged,
    /// Required events have left bounded history.
    HistoryExpired,
    /// Cursor is ahead of the owner's current event position.
    FutureCursor,
}

/// Direct child lifecycle as observed by its owner; output is not retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProcessJobOutcome {
    /// Child remains attached to a live pane.
    Running,
    /// Child exited; status is the owner's observed wait status.
    Exited {
        /// Process exit status (128 plus signal for signal termination).
        status: i32,
    },
    /// Pane was explicitly closed before an exit status was observed.
    Closed,
}

/// What a scoped control capability token is allowed to act on (ADR 0032).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlScope {
    /// Access restricted to one specific pane ID.
    Pane { pane: u64 },
    /// Access restricted to panes belonging to one specific tab ID.
    Tab { tab: u64 },
}

/// Permission granted to a scoped control capability token (ADR 0032).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlPermission {
    /// Read-only inspection and event subscription within the token's scope.
    Read,
    /// Sending input, running commands, and updating status within the token's scope.
    Input,
}

/// Public metadata describing an issued scoped capability token (ADR 0032).
/// Never carries the secret token string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenGrantInfo {
    /// Monotonic grant ID within this owner lifetime (used for revocation).
    pub id: u64,
    /// Optional human-readable label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Target pane or tab covered by this grant.
    pub scope: ControlScope,
    /// Permissions granted by this token.
    pub permissions: Vec<ControlPermission>,
    /// Whether this grant is currently active (not revoked or expired).
    pub active: bool,
    /// Remaining time-to-live in milliseconds if bounded, or `None` if valid until revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<u64>,
}

/// Request message sent over the control socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    /// Describe the control schema, owner lifetime and available operations.
    Describe,
    /// Check owner identity before dispatching the enclosed request.
    WithOwner {
        /// Expected owner; mismatches never execute the request.
        owner: OwnerRef,
        /// The operation to dispatch after identity validation.
        request: Box<ControlRequest>,
    },
    /// Subscribe to sequenced notifications with snapshot or bounded replay.
    /// The initial response and all event records are newline-delimited JSON.
    SubscribeV2 {
        /// Omit for a fresh owner-observed pane/status snapshot.
        #[serde(default)]
        cursor: Option<EventCursor>,
        /// Restrict metadata and events to one open pane when supplied.
        #[serde(default)]
        target: Option<u64>,
    },

    SendText {
        text: String,
        /// Pane to type into (an id from `ListPanes`). Required: input
        /// without one is refused (#241).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
        /// Send even when the pane's foreground program is a terminal
        /// multiplexer client (tmux, screen, zellij), which forwards input
        /// to a pane of its own that Ultty cannot see. Refused without it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        through_multiplexer: bool,
    },

    SendKey {
        key: Key,
        modifiers: Modifiers,
        /// Pane to type into (an id from `ListPanes`). Required: input
        /// without one is refused (#241).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
        /// Send even when the pane's foreground program is a terminal
        /// multiplexer client (tmux, screen, zellij), which forwards input
        /// to a pane of its own that Ultty cannot see. Refused without it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        through_multiplexer: bool,
    },

    SendRaw {
        data: Vec<u8>,
        /// Pane to type into (an id from `ListPanes`). Required: input
        /// without one is refused (#241).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
        /// Send even when the pane's foreground program is a terminal
        /// multiplexer client (tmux, screen, zellij), which forwards input
        /// to a pane of its own that Ultty cannot see. Refused without it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        through_multiplexer: bool,
    },

    NewTab {
        title: Option<String>,
        command: Option<String>,
        args: Vec<String>,
        working_dir: Option<String>,
        /// Target window ID (`--window`). When omitted, falls back to the window holding `pane`, then the last focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Pane ID whose window should be targeted (`--pane` or `ULTTY_PANE`). Ignored when `window` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<u64>,
    },

    /// List all open windows in this process.
    ListWindows,

    /// Open a new window in this process, running `command` or the default shell.
    NewWindow {
        /// Optional title for the new window's initial tab.
        title: Option<String>,
        /// Optional command to run instead of the default shell.
        command: Option<String>,
        /// Arguments for `command`.
        #[serde(default)]
        args: Vec<String>,
        /// Optional working directory for `command`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
    },

    /// Close a window by ID.
    CloseWindow {
        /// Window ID (from `ListWindows`).
        window: u64,
    },

    /// Move a tab to an existing window (`window`) or detach it into a new window (`new_window`).
    MoveTab {
        /// Zero-based process-wide tab index (matching `ListTabs`, `SwitchTab`, `CloseTab`).
        tab: usize,
        /// Destination window ID, or `None` when `new_window` is `true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Open a new window and move the tab into it.
        #[serde(default)]
        new_window: bool,
    },

    /// Toggle the quick terminal (show if hidden/absent, hide if visible).
    ToggleQuick {
        /// Optional `XDG_ACTIVATION_TOKEN` (or X11 startup id) from the caller.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation_token: Option<String>,
    },

    /// Show the quick terminal, creating it if it does not yet exist.
    ShowQuick {
        /// Optional `XDG_ACTIVATION_TOKEN` (or X11 startup id) from the caller.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation_token: Option<String>,
    },

    /// Hide the quick terminal while keeping its tabs and processes running.
    HideQuick,

    /// Type shell text plus Enter into the foreground PTY. `args` are
    /// joined with spaces without escaping; this does not preserve argv.
    /// Success means queue acceptance, not execution or completion. Use
    /// `NewTab` or `SplitPane` to launch a program with structured argv.
    RunCommand {
        command: String,
        args: Vec<String>,
        /// Pane to type into (an id from `ListPanes`). Required: input
        /// without one is refused (#241).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
        /// Send even when the pane's foreground program is a terminal
        /// multiplexer client (tmux, screen, zellij), which forwards input
        /// to a pane of its own that Ultty cannot see. Refused without it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        through_multiplexer: bool,
    },

    /// Inspect a direct child launched by NewTab or SplitPane. The returned
    /// pane ID is also its job ID, scoped to the owner's lifetime.
    JobStatus {
        /// Job ID, retained for a bounded period after its pane closes.
        job: u64,
    },
    /// Wait for a direct child by identity, including retained completed jobs.
    WaitJob {
        /// Job ID returned as the spawned pane ID.
        job: u64,
        /// Timeout in milliseconds; does not terminate the process.
        timeout_ms: u64,
    },

    /// Submit one printable shell line at an observed empty OSC 133 prompt
    /// and wait for its fenced completion. Does not accept editable input,
    /// a running command, or an already pending submission.
    RunCommandAndWait {
        /// Printable shell text without a newline or other controls.
        command: String,
        /// Maximum wait duration; timing out does not cancel the command.
        timeout_ms: u64,
        /// Pane to type into (an id from `ListPanes`). Required: input
        /// without one is refused (#241).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
        /// Send even when the pane's foreground program is a terminal
        /// multiplexer client (tmux, screen, zellij), which forwards input
        /// to a pane of its own that Ultty cannot see. Refused without it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        through_multiplexer: bool,
    },

    /// Open a pane next to `target` (the focused pane when omitted), running
    /// `command` (the shell when omitted). Answered with
    /// `ControlData::PaneOpened`.
    SplitPane {
        direction: SplitDirection,
        command: Option<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
        /// Pane to split (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    CloseTab {
        index: Option<usize>,
    },

    /// The pane's text, one logical line per newline: soft-wrapped rows are
    /// joined and trailing blanks dropped, so lines do not map to rows.
    GetText {
        include_scrollback: bool,
        scrollback_lines: Option<usize>,
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    GetSelection {
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    ListTabs,

    /// Every pane in every tab, tabs in order and panes in layout order.
    ListPanes,

    /// Saved layout recipes, excluding automatic last-window restoration.
    WorkspaceList,
    /// Atomically save the current layout and directories as a named recipe.
    /// Loading it starts fresh shells; this does not persist live processes.
    WorkspaceSave {
        /// A validated workspace name, without path components.
        name: String,
    },

    /// Current authoritative OSC 7501 records. Read again after a
    /// `ProgramStatusChanged` event; events may be coalesced.
    ProgramStatus {
        /// The focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    /// The inline images (sixel and Kitty graphics) placed on a pane's
    /// active screen, scrollback included. Read-only; no pixel data.
    Images {
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    /// The native apps drawing in a pane's tab: each one's region tree
    /// with computed layout, content and focus. Read-only.
    Regions {
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    GetInfo,

    // === Overrides (ADR 0023 §9) ===
    /// Push a user override into the native app in a pane's tab, where it
    /// applies on the next frame, in memory, over the app's override files.
    /// Answered `Ok` once the app applied it, or with the app's parse
    /// error.
    PushOverride {
        format: OverrideFormat,
        /// The override file's text, at most `MAX_OVERRIDE_SOURCE_LEN` bytes.
        source: String,
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    /// Take back the override pushed into the native app in a pane's tab;
    /// its files apply as before.
    ClearOverride {
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    /// Invoke a declared action against an exact committed native target.
    /// Success is delayed until the application acknowledges handling it.
    InvokeAction {
        /// Explicit pane; focus is never inferred.
        target: u64,
        /// Native session ID returned by Regions.
        session: u64,
        /// Exact shown_generation returned by Regions.
        expected_generation: u64,
        /// Region in that committed scene.
        region: u32,
        /// Exact application widget ID advertised in region metadata.
        widget_id: String,
        /// Focus or explicitly registered activation.
        action: SemanticActionKind,
    },

    /// The last command the pane's shell ran (or is running) and what it
    /// printed, from OSC 133 shell integration marks.
    LastCommand {
        /// Keep only the last this many lines of output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tail_lines: Option<u64>,
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    Search {
        pattern: String,
        regex: bool,
        case_sensitive: bool,
        include_scrollback: bool,
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    /// Wait until something happens in a pane: `pattern` appears (the
    /// default), or the event `until` names. The pane is fixed when the
    /// request arrives: `target`, or the pane focused at that moment.
    WaitFor {
        /// Text to wait for; ignored unless `until` is `Text`.
        #[serde(default)]
        pattern: String,
        #[serde(default)]
        regex: bool,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "WaitCondition::is_text")]
        until: WaitCondition,
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    /// Turn this connection into an event stream: after the `Subscribed`
    /// reply, one [`ControlEvent`] per line until the client disconnects.
    Subscribe {
        /// Only events about this pane; every pane's events when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    FocusWindow {
        /// Target window ID (`--window`). When omitted, falls back to the window holding `pane`, then the last focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Pane ID whose window should be targeted (`--pane` or `ULTTY_PANE`). Ignored when `window` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<u64>,
    },

    SwitchTab {
        index: usize,
    },

    /// Focus a pane and select its tab.
    FocusPane {
        /// Explicit pane ID in the selected owner.
        target: u64,
    },
    /// Set a pane's zoom without rewriting the stored split tree.
    ZoomPane {
        /// Explicit pane ID in the selected owner.
        target: u64,
        /// True to zoom, false to restore the split presentation.
        zoomed: bool,
    },
    /// Exchange two panes' positions within one tab, preserving their IDs.
    SwapPanes {
        /// First pane ID.
        first: u64,
        /// Second pane ID, in the same tab.
        second: u64,
    },

    ToggleFullscreen {
        /// Target window ID (`--window`). When omitted, falls back to the window holding `pane`, then the last focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Pane ID whose window should be targeted (`--pane` or `ULTTY_PANE`). Ignored when `window` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<u64>,
    },

    Resize {
        width: u32,
        height: u32,
        /// Target window ID (`--window`). When omitted, falls back to the window holding `pane`, then the last focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Pane ID whose window should be targeted (`--pane` or `ULTTY_PANE`). Ignored when `window` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<u64>,
    },

    SetOpacity {
        opacity: f32,
        /// Target window ID (`--window`). When omitted, falls back to the window holding `pane`, then the last focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Pane ID whose window should be targeted (`--pane` or `ULTTY_PANE`). Ignored when `window` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<u64>,
    },

    /// Show what a pane is doing in the tab bar; `None` clears it.
    SetPaneStatus {
        #[serde(default)]
        status: Option<PaneStatus>,
        /// Pane to act on (an id from `ListPanes`); the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<u64>,
    },

    Screenshot {
        path: Option<String>,
        /// Target window ID (`--window`). When omitted, falls back to the window holding `pane`, then the last focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Pane ID whose window should be targeted (`--pane` or `ULTTY_PANE`). Ignored when `window` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<u64>,
    },

    Batch {
        commands: Vec<ControlRequest>,
    },

    Authenticate {
        token: String,
    },

    /// Issue a revocable, pane- or tab-scoped capability token (ADR 0032).
    /// Master-token callers only.
    IssueToken {
        /// Pane or tab boundary the token is restricted to.
        scope: ControlScope,
        /// Granted permission set (must be non-empty).
        permissions: Vec<ControlPermission>,
        /// Optional human-readable label (printable ASCII, at most 64 bytes).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Optional time-to-live in milliseconds; omitted means until revoked or exit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    },

    /// Immediately revoke a scoped capability grant by ID (ADR 0032).
    /// Master-token callers only.
    RevokeToken {
        /// Grant ID returned by `IssueToken` or `ListTokens`.
        id: u64,
    },

    /// List active scoped capability grants without exposing their secret tokens (ADR 0032).
    /// Master-token callers only.
    ListTokens,

    /// Authenticate and execute `request` in one round trip.
    ///
    /// The control server handles one request per connection, so clients
    /// (ulttyctl) wrap their request with the token the
    /// instance wrote at start. The response is the inner request's response.
    WithToken {
        token: String,
        request: Box<ControlRequest>,
    },

    Ping,

    Version,
}

/// Where a request that writes to a pane's PTY sends its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyInput {
    /// The pane it names, if any.
    pub target: Option<u64>,
    /// Whether it may pass through a terminal multiplexer client.
    pub through_multiplexer: bool,
}

impl ControlRequest {
    /// The addressing of a request that writes to a pane's PTY
    /// (`send_text`, `send_key`, `send_raw`, `run_command`,
    /// `run_command_and_wait`). `None` for every other request, including
    /// the `with_token` and `with_owner` wrappers themselves.
    pub fn pty_input(&self) -> Option<PtyInput> {
        match self {
            Self::SendText {
                target,
                through_multiplexer,
                ..
            }
            | Self::SendKey {
                target,
                through_multiplexer,
                ..
            }
            | Self::SendRaw {
                target,
                through_multiplexer,
                ..
            }
            | Self::RunCommand {
                target,
                through_multiplexer,
                ..
            }
            | Self::RunCommandAndWait {
                target,
                through_multiplexer,
                ..
            } => Some(PtyInput {
                target: *target,
                through_multiplexer: *through_multiplexer,
            }),
            _ => None,
        }
    }

    /// Set whether this input request may pass through a terminal
    /// multiplexer client. Returns false, changing nothing, for a request
    /// that is not input ([`Self::pty_input`] is `None`).
    pub fn set_through_multiplexer(&mut self, allowed: bool) -> bool {
        match self {
            Self::SendText {
                through_multiplexer,
                ..
            }
            | Self::SendKey {
                through_multiplexer,
                ..
            }
            | Self::SendRaw {
                through_multiplexer,
                ..
            }
            | Self::RunCommand {
                through_multiplexer,
                ..
            }
            | Self::RunCommandAndWait {
                through_multiplexer,
                ..
            } => {
                *through_multiplexer = allowed;
                true
            }
            _ => false,
        }
    }
}

/// What a `WaitFor` request waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitCondition {
    /// The pattern appears on screen or in scrollback.
    #[default]
    Text,
    /// The next command finishes (OSC 133;D; needs shell integration).
    CommandFinished,
    /// The bell rings.
    Bell,
    /// No output for `ms` milliseconds.
    Quiet { ms: u64 },
}

impl WaitCondition {
    pub fn is_text(&self) -> bool {
        *self == WaitCondition::Text
    }
}

/// What a program says it is doing in its pane, shown in the tab bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneStatus {
    pub state: PaneState,
    /// A few words, such as "running tests". Shown in the title band.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// How far along, from 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f32>,
    /// Ask for the user: marks the window urgent while it is unfocused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub attention: bool,
}

/// The kind of thing a pane is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneState {
    Idle,
    Working,
    /// Waiting on the user.
    Waiting,
    Done,
    Error,
}

/// A program-reported state, independent of terminal presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgramState {
    /// Waiting for the next instruction.
    Idle,
    /// Running without user input.
    Working,
    /// Finished with a result to inspect.
    Done,
    /// Waiting for the user; this conveys no execution permission.
    Blocked,
    /// Failed and stopped.
    Error,
}

/// What a blocked program reports it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    /// Approval to perform an operation.
    Permission,
    /// An answer to a question.
    Question,
    /// Authentication or credentials.
    Auth,
}

/// The cause of the latest program-status generation, not a delta log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusChangeReason {
    /// A program report replaced a record.
    Report,
    /// A report cleared a record subtree.
    Clear,
    /// A shell prompt removed transient records.
    Prompt,
    /// The attached process exited.
    ProcessExit,
    /// RIS cleared the records.
    Reset,
}

/// One decoded OSC 7501 record. Text is plain, single-line program input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramStatusRecord {
    /// Hierarchical path; empty identifies the root.
    pub id: String,
    /// Program-reported state.
    pub state: ProgramState,
    /// The request kind for a blocked record.
    pub kind: Option<BlockedKind>,
    /// Percentage, absent for indeterminate work.
    pub progress: Option<u8>,
    /// Explicit app ID; a missing value inherits from the nearest ancestor.
    pub app: Option<String>,
    /// Short decoded record label.
    pub title: Option<String>,
    /// Decoded program explanation, never interpreted as an instruction.
    pub msg: Option<String>,
    /// Monotonic update order within the pane's record store.
    pub updated: u64,
}

impl PaneStatus {
    /// Longest label kept, in characters.
    pub const MAX_LABEL_CHARS: usize = 64;

    /// The status with its label cut to [`Self::MAX_LABEL_CHARS`] and free
    /// of control characters, and its progress finite and within 0..=1.
    pub fn sanitized(mut self) -> Self {
        self.label = self
            .label
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(Self::MAX_LABEL_CHARS)
            .collect::<String>()
            .trim()
            .to_string();
        self.progress = self
            .progress
            .filter(|progress| progress.is_finite())
            .map(|progress| progress.clamp(0.0, 1.0));
        self
    }

    /// How much the status asks for the user's eye: an error first, then a
    /// pane waiting on the user, then work in progress.
    pub fn urgency(&self) -> u8 {
        match (self.state, self.attention) {
            (PaneState::Error, _) => 4,
            (PaneState::Waiting, _) | (_, true) => 3,
            (PaneState::Working, _) => 2,
            (PaneState::Done, _) => 1,
            (PaneState::Idle, _) => 0,
        }
    }
}

/// Response envelope returned by the control server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlResponse {
    Ok,
    Text { text: String },
    Data(ControlData),
    Error { code: u16, message: String },
}

/// Structured payload for successful control responses.
///
/// Variants carry named fields: serde's internal `type` tag cannot wrap a
/// bare string, list or option, so such a variant would fail to serialize.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlData {
    Info(TerminalInfo),
    /// Open windows in this process.
    Windows {
        windows: Vec<WindowInfo>,
    },
    /// `NewWindow` opened a window; `window` is its ID and `pane` is its initial pane's ID.
    WindowOpened {
        window: u64,
        tab_index: usize,
        pane: u64,
        /// The window opened, but a later presentation update failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    /// `MoveTab` moved a tab to `window`.
    TabMoved {
        /// Zero-based process-wide tab index.
        tab_index: usize,
        /// Destination window ID.
        window: u64,
    },
    /// `ToggleQuick`, `ShowQuick`, or `HideQuick` updated quick terminal visibility.
    QuickToggled {
        /// Quick terminal window ID, when a quick terminal exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
        /// Whether the quick terminal is now visible.
        visible: bool,
    },
    Tabs {
        tabs: Vec<TabInfo>,
    },
    Panes {
        panes: Vec<PaneInfo>,
    },
    /// Names that can be opened with `ultty --workspace NAME`.
    Workspaces {
        /// Saved workspace names in sorted order.
        names: Vec<String>,
    },
    Selection {
        text: Option<String>,
    },
    Version(VersionInfo),
    Pong,
    ScreenshotSaved {
        path: String,
    },
    ScreenshotData {
        data: Vec<u8>,
    },
    SearchResults {
        matches: Vec<SearchMatch>,
    },
    BatchResults {
        results: Vec<ControlResponse>,
    },
    Authenticated,
    WaitMatched {
        line: usize,
        col: usize,
    },
    /// A `WaitFor` for an event saw it.
    WaitEvent {
        event: ControlEvent,
    },
    /// A `WaitFor` for quiet saw no output for the whole period.
    WaitQuiet,
    WaitTimeout,
    /// Correlated application acknowledgement, not asynchronous task completion.
    ActionApplied {
        /// Native session that acknowledged the action.
        session: u64,
        /// Request ID allocated within that live native session.
        request_id: u32,
    },
    /// Current or retained direct child lifecycle.
    ProcessJob {
        /// Job ID, also the original pane ID.
        job: u64,
        /// Launched child PID, without process-group readiness guarantees.
        pid: u32,
        /// Owner-observed lifecycle.
        outcome: ProcessJobOutcome,
    },
    /// The fenced command's observed OSC 133 C-to-D completion.
    ShellCommandFinished {
        /// Pane in which the text was submitted.
        pane: u64,
        /// Monotonic submission sequence within the live pane.
        sequence: u64,
        /// Exit code reported by the shell, if available.
        exit_code: Option<i32>,
    },
    /// Complete current records, in least-to-most recently updated order.
    ProgramStatus {
        /// Authoritative record-store generation.
        generation: u64,
        /// Cause of the most recent change.
        reason: StatusChangeReason,
        /// Current decoded records; intermediate events can be coalesced.
        records: Vec<ProgramStatusRecord>,
    },
    /// Versioned control discovery, separate from the native protocol version.
    Description {
        /// Control schema version (currently 2).
        schema_version: u16,
        /// Owner lifetime to pin on subsequent requests.
        owner: OwnerRef,
        /// Supported request names, using their serialized spellings.
        supported_operations: Vec<String>,
    },
    /// Initial V2 acknowledgement. Replayed records follow this line before
    /// new live events. Snapshot is present only for a fresh subscription.
    SubscribedV2 {
        /// Current owner event boundary, including events outside the filter.
        cursor: EventCursor,
        /// Owner-observed metadata/status; never a raw grid snapshot.
        snapshot: Option<Vec<ControlPaneSnapshot>>,
        /// Number of matching historical records that follow the reply.
        replayed: usize,
    },
    /// Cursor cannot be replayed. The connection closes after this response.
    ResyncRequired {
        /// Current owner/event position.
        cursor: EventCursor,
        /// Why replay was refused.
        reason: ResyncReason,
    },
    /// The connection is now an event stream.
    Subscribed,
    /// `NewTab` opened a tab; `pane` is its pane's id.
    TabOpened {
        tab_index: usize,
        pane: u64,
        /// The child started, but a later presentation update failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    /// `SplitPane` opened a pane in the tab at `tab_index`.
    PaneOpened {
        tab_index: usize,
        pane: u64,
        /// The child started, but a later presentation update failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    /// The native apps in a pane's tab; see `ControlRequest::Regions`.
    Regions {
        scenes: Vec<NativeScene>,
    },
    /// A pane's image placements; see `ControlRequest::Images`.
    Images {
        placements: Vec<ImagePlacement>,
    },
    /// A pane's last command; see `ControlRequest::LastCommand`.
    LastCommand {
        command: String,
        /// What it printed; empty when `output_available` is false.
        output: String,
        /// Its exit status once finished, if the shell reported one.
        exit_code: Option<i32>,
        /// Still running: `output` is what it printed so far.
        running: bool,
        /// False when the output's rows are gone (cleared, reset, or out
        /// of the scrollback).
        output_available: bool,
    },
    /// A newly issued scoped capability token and its metadata (ADR 0032).
    TokenIssued {
        /// Grant metadata (id, scope, permissions, expiry).
        grant: TokenGrantInfo,
        /// Opaque capability token to pass via `ULTTY_AUTH_TOKEN` / `Authenticate`.
        token: String,
    },
    /// Active scoped capability grants; never includes secret tokens (ADR 0032).
    Tokens {
        /// Currently active grants.
        grants: Vec<TokenGrantInfo>,
    },
}

/// Something that happened in a pane or window, sent to subscribers one per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ControlEvent {
    /// A new window opened in this process.
    WindowOpened { window: u64 },
    /// A window closed in this process.
    WindowClosed { window: u64 },
    /// A pane was opened (a new tab or a split).
    PaneOpened {
        pane: u64,
        tab_index: usize,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// A pane was closed.
    PaneClosed {
        pane: u64,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// The shell started running a command (OSC 133;C).
    CommandStarted {
        pane: u64,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// The command finished (OSC 133;D), with its exit code when the shell
    /// reported one.
    CommandFinished {
        pane: u64,
        exit_code: Option<i32>,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// The bell rang.
    Bell {
        pane: u64,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// A program asked for a desktop notification (OSC 9/777).
    Notification {
        pane: u64,
        title: String,
        body: String,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// A program set the pane title (OSC 0/2).
    TitleChanged {
        pane: u64,
        title: String,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// The pane's shell process exited.
    ProcessExited {
        pane: u64,
        status: i32,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// Records changed; query `ProgramStatus` for the current snapshot.
    ProgramStatusChanged {
        /// Source pane, independent of current focus.
        pane: u64,
        /// Latest authoritative generation.
        generation: u64,
        /// Cause of the most recent change, not a complete history.
        reason: StatusChangeReason,
        /// Owning window ID when emitted by a GUI instance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
}

impl ControlEvent {
    /// The pane the event is about, or `None` for window-lifecycle events.
    pub fn pane(&self) -> Option<u64> {
        match self {
            ControlEvent::WindowOpened { .. } | ControlEvent::WindowClosed { .. } => None,
            ControlEvent::PaneOpened { pane, .. }
            | ControlEvent::PaneClosed { pane, .. }
            | ControlEvent::CommandStarted { pane, .. }
            | ControlEvent::CommandFinished { pane, .. }
            | ControlEvent::Bell { pane, .. }
            | ControlEvent::Notification { pane, .. }
            | ControlEvent::TitleChanged { pane, .. }
            | ControlEvent::ProgramStatusChanged { pane, .. }
            | ControlEvent::ProcessExited { pane, .. } => Some(*pane),
        }
    }

    /// The window the event is about, if known.
    pub fn window(&self) -> Option<u64> {
        match self {
            ControlEvent::WindowOpened { window } | ControlEvent::WindowClosed { window } => {
                Some(*window)
            }
            ControlEvent::PaneOpened { window, .. }
            | ControlEvent::PaneClosed { window, .. }
            | ControlEvent::CommandStarted { window, .. }
            | ControlEvent::CommandFinished { window, .. }
            | ControlEvent::Bell { window, .. }
            | ControlEvent::Notification { window, .. }
            | ControlEvent::TitleChanged { window, .. }
            | ControlEvent::ProgramStatusChanged { window, .. }
            | ControlEvent::ProcessExited { window, .. } => *window,
        }
    }
}

/// A single text search match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchMatch {
    /// Zero-based line number of the match.
    pub line: usize,
    /// Zero-based column of the match.
    pub col: usize,
    /// Matched text.
    pub text: String,
    /// Context preceding the match.
    pub context_before: String,
    /// Context following the match.
    pub context_after: String,
}

/// Snapshot of terminal state returned by `get_info`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalInfo {
    /// Terminal width in cells.
    pub cols: u16,
    /// Terminal height in cells.
    pub rows: u16,
    /// Cursor column in cells.
    pub cursor_col: u16,
    /// Cursor row in cells.
    pub cursor_row: u16,
    /// Currently selected tab index.
    pub current_tab: usize,
    /// Total number of tabs.
    pub tab_count: usize,
    /// Whether this window has focus.
    pub focused: bool,
    /// Working directory for the active tab, if known.
    pub cwd: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Metadata describing a single window inside an Ultty process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// Window ID (stable for the lifetime of the window within this process).
    pub id: u64,
    /// Current window title.
    pub title: String,
    /// Inner width in physical pixels.
    pub width: u32,
    /// Inner height in physical pixels.
    pub height: u32,
    /// Zero-based process-wide tab indices displayed in this window.
    pub tabs: Vec<usize>,
    /// Whether this window is currently focused.
    pub focused: bool,
    /// Whether this window has the quick-terminal role (ADR 0028).
    #[serde(default)]
    pub quick: bool,
    /// Whether this window is currently shown/mapped.
    #[serde(default = "default_true")]
    pub visible: bool,
}

/// Metadata describing a single tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabInfo {
    /// Tab index.
    pub index: usize,
    /// ID of the window displaying this tab.
    #[serde(default)]
    pub window: u64,
    /// User-visible tab title.
    pub title: String,
    /// Whether this tab is currently active.
    pub active: bool,
    /// Foreground process ID when available.
    pub pid: Option<u32>,
    /// Working directory for the tab, if known.
    pub cwd: Option<String>,
}

/// One image placement, as `ControlRequest::Images` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImagePlacement {
    /// `"kitty"` or `"sixel"`.
    pub protocol: String,
    /// The Kitty client's image id (`i=`); 0 for sixel and anonymous images.
    pub image: u32,
    /// The Kitty placement id (`p=`); 0 for none.
    pub placement: u32,
    /// The line of its top row, numbered for good: it does not change as
    /// the screen scrolls.
    pub line: u64,
    /// The screen row of its top row; negative in scrollback.
    pub row: i64,
    /// The column of its left edge.
    pub col: u16,
    /// Its size in cells.
    pub cols: u16,
    pub rows: u16,
    /// Stacking order relative to text; sixel images are at -1.
    pub z: i32,
    /// The pixel size of the image it shows.
    pub width: u32,
    pub height: u32,
}

/// One native app's scene, as `ControlRequest::Regions` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeScene {
    /// The app's session, unique for the terminal's lifetime.
    pub session: u64,
    /// Terminal display generation to pin on InvokeAction. Absent from older
    /// servers; zero is omitted to preserve their JSON representation.
    #[serde(default, skip_serializing_if = "is_zero_generation")]
    pub shown_generation: u64,
    /// Connected in-band over the PTY rather than over the tab's socket.
    pub in_band: bool,
    /// The region with keyboard focus, if any.
    pub focused: Option<u32>,
    /// Every region of the full-scene tree, root first, in depth-first
    /// (drawing) order. Surface regions are listed under `surfaces`.
    pub regions: Vec<RegionInfo>,
    /// The app's inline surfaces (ADR 0020), in creation order. Left out
    /// of JSON when there are none, and empty from a terminal that
    /// predates them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub surfaces: Vec<SurfaceInfo>,
}

fn is_zero_generation(value: &u64) -> bool {
    *value == 0
}

/// One inline surface of a native scene.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceInfo {
    /// The surface root's region id.
    pub id: u32,
    /// Height in rows, fixed for the surface's life.
    pub rows: u16,
    /// `unplaced` until its anchor and `CreateSurface` have both arrived,
    /// then `placed`.
    pub state: String,
    /// Line of the surface's first row, counted from the oldest line the
    /// terminal still holds, once placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_line: Option<u64>,
    /// The surface's regions, its root first, in depth-first order.
    /// Positions are from the surface's top left; depth from its root.
    pub regions: Vec<RegionInfo>,
}

/// One region of a native scene. Positions and sizes are in cells, from
/// the top left of the app's area, before any scrolled ancestor moves it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegionInfo {
    pub id: u32,
    /// None for the root.
    pub parent: Option<u32>,
    /// The root is 0.
    pub depth: usize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// How far the region's content is scrolled, in cells.
    pub scroll_x: f32,
    pub scroll_y: f32,
    /// `none`, `text`, `rich_text`, or a widget: `input`, `markdown`,
    /// `code`, `progress`, `spinner`, `image`, `button`.
    pub content: String,
    /// The text the region shows, for content that has text (an input's
    /// value, a button's label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Key-value pairs the app set with `SetRegionMetadata` (a later
    /// duplicate key wins).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Effective accessibility role (spec §10.5), snake_case: `group`,
    /// `text`, `log`, `input`, `button`, `list_item` and so on. Derived
    /// from the content unless the app set one with `SetSemantics`.
    /// Empty from a terminal that predates semantics.
    #[serde(default)]
    pub role: String,
    /// Effective accessible name, if the region has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `off`, `polite` or `assertive`; left out of JSON when `off`.
    #[serde(default = "live_off", skip_serializing_if = "is_live_off")]
    pub live: String,
}

fn live_off() -> String {
    "off".to_string()
}

fn is_live_off(live: &str) -> bool {
    live == "off"
}

/// Metadata describing a single pane (one terminal in a tab's layout).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneInfo {
    /// Pane id. Unique within one Ultty process and never reused, so it
    /// stays valid across splits, focus changes and tab switches until the
    /// pane closes. Treat it as opaque.
    pub id: u64,
    /// Index of the tab holding the pane.
    pub tab_index: usize,
    /// ID of the window displaying this pane's tab.
    #[serde(default)]
    pub window: u64,
    /// Whether this is the focused pane of its tab.
    pub active: bool,
    /// Whether this pane has keyboard focus: the active pane of the active tab.
    pub focused: bool,
    /// Title the program set (OSC 0/2); empty when none was set.
    pub title: String,
    /// Name of the foreground process, when it can be read.
    pub foreground: Option<String>,
    /// Shell process ID.
    pub pid: Option<u32>,
    /// Working directory, if known.
    pub cwd: Option<String>,
    /// Pane width in cells.
    pub cols: u16,
    /// Pane height in cells.
    pub rows: u16,
    /// What the pane's program said it is doing, if it set a status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<PaneStatus>,
}

/// Build and protocol version information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionInfo {
    /// Semantic version string.
    pub version: String,
    /// Historical Version response field: the native protocol version.
    /// Use Describe for the control schema version.
    pub protocol_version: u16,
    /// Optional VCS revision hash.
    pub git_hash: Option<String>,
}

/// Control protocol frame magic (`"UC"`).
pub const CONTROL_MAGIC: [u8; 2] = [0x55, 0x43]; // "UC"

/// Current control protocol version.
pub const CONTROL_VERSION: u16 = 2;

#[cfg(test)]
mod tests {
    use super::*;

    fn every_response() -> Vec<ControlResponse> {
        let data = vec![
            ControlData::Info(TerminalInfo {
                cols: 80,
                rows: 24,
                cursor_col: 1,
                cursor_row: 2,
                current_tab: 0,
                tab_count: 1,
                focused: true,
                cwd: Some("/home".to_string()),
            }),
            ControlData::Windows {
                windows: vec![WindowInfo {
                    id: 0,
                    title: "Ultty".to_string(),
                    width: 800,
                    height: 600,
                    tabs: vec![0],
                    focused: true,
                    quick: false,
                    visible: true,
                }],
            },
            ControlData::WindowOpened {
                window: 1,
                tab_index: 1,
                pane: 8,
                warning: None,
            },
            ControlData::TabMoved {
                tab_index: 1,
                window: 2,
            },
            ControlData::QuickToggled {
                window: Some(1),
                visible: true,
            },
            ControlData::Tabs {
                tabs: vec![TabInfo {
                    index: 0,
                    window: 0,
                    title: "zsh".to_string(),
                    active: true,
                    pid: Some(42),
                    cwd: None,
                }],
            },
            ControlData::Panes {
                panes: vec![PaneInfo {
                    id: 7,
                    tab_index: 0,
                    window: 0,
                    active: true,
                    focused: false,
                    title: "vim".to_string(),
                    foreground: Some("vim".to_string()),
                    pid: Some(42),
                    cwd: None,
                    cols: 40,
                    rows: 24,
                    status: Some(PaneStatus {
                        state: PaneState::Working,
                        label: "tests".to_string(),
                        progress: Some(0.5),
                        attention: false,
                    }),
                }],
            },
            ControlData::Selection {
                text: Some("picked".to_string()),
            },
            ControlData::Selection { text: None },
            ControlData::Version(VersionInfo {
                version: "0.1.0".to_string(),
                protocol_version: 1,
                git_hash: None,
            }),
            ControlData::Pong,
            ControlData::ScreenshotSaved {
                path: "/tmp/shot.png".to_string(),
            },
            ControlData::ScreenshotData {
                data: vec![1, 2, 3],
            },
            ControlData::SearchResults {
                matches: vec![SearchMatch {
                    line: 3,
                    col: 4,
                    text: "needle".to_string(),
                    context_before: "a ".to_string(),
                    context_after: " b".to_string(),
                }],
            },
            ControlData::BatchResults {
                results: vec![ControlResponse::Ok],
            },
            ControlData::Authenticated,
            ControlData::WaitMatched { line: 1, col: 2 },
            ControlData::WaitTimeout,
            ControlData::Subscribed,
            ControlData::WaitEvent {
                event: ControlEvent::CommandFinished {
                    pane: 1,
                    exit_code: Some(2),
                    window: Some(0),
                },
            },
            ControlData::WaitQuiet,
            ControlData::TabOpened {
                tab_index: 2,
                pane: 9,
                warning: None,
            },
            ControlData::PaneOpened {
                tab_index: 2,
                pane: 10,
                warning: None,
            },
            ControlData::LastCommand {
                command: "make".to_string(),
                output: "ok".to_string(),
                exit_code: Some(0),
                running: false,
                output_available: true,
            },
            ControlData::Regions {
                scenes: vec![NativeScene {
                    session: 3,
                    shown_generation: 0,
                    in_band: false,
                    focused: Some(2),
                    regions: vec![RegionInfo {
                        id: 2,
                        parent: Some(0),
                        depth: 1,
                        x: 0.0,
                        y: 1.0,
                        width: 80.0,
                        height: 22.0,
                        scroll_x: 0.0,
                        scroll_y: 4.0,
                        content: "text".to_string(),
                        text: Some("log line".to_string()),
                        metadata: BTreeMap::from([("id".to_string(), "log".to_string())]),
                        role: "log".to_string(),
                        label: Some("Build log".to_string()),
                        live: "polite".to_string(),
                    }],
                    surfaces: vec![SurfaceInfo {
                        id: 7,
                        rows: 3,
                        state: "unplaced".to_string(),
                        anchor_line: None,
                        regions: Vec::new(),
                    }],
                }],
            },
        ];
        let mut responses = vec![
            ControlResponse::Ok,
            ControlResponse::Text {
                text: "screen".to_string(),
            },
            ControlResponse::Error {
                code: 4,
                message: "nope".to_string(),
            },
        ];
        responses.extend(data.into_iter().map(ControlResponse::Data));
        responses
    }

    #[test]
    fn pane_status_is_cleaned_before_it_is_shown() {
        let status = PaneStatus {
            state: PaneState::Working,
            label: format!("  run\x1b[31m{}", "x".repeat(100)),
            progress: Some(7.0),
            attention: false,
        }
        .sanitized();
        assert!(!status.label.contains('\x1b'));
        assert!(status.label.starts_with("run ["));
        assert_eq!(
            status.label.chars().count(),
            PaneStatus::MAX_LABEL_CHARS - 2
        );
        assert_eq!(status.progress, Some(1.0));
        let nan = PaneStatus {
            progress: Some(f32::NAN),
            ..status
        };
        assert_eq!(nan.sanitized().progress, None);
    }

    #[test]
    fn errors_outrank_waiting_outranks_work() {
        let status = |state, attention| PaneStatus {
            state,
            label: String::new(),
            progress: None,
            attention,
        };
        let error = status(PaneState::Error, false).urgency();
        let waiting = status(PaneState::Waiting, false).urgency();
        let attention = status(PaneState::Working, true).urgency();
        let working = status(PaneState::Working, false).urgency();
        let done = status(PaneState::Done, false).urgency();
        assert!(error > waiting && waiting == attention && attention > working && working > done);
    }

    #[test]
    fn pane_status_json_is_small() {
        let json = serde_json::to_string(&PaneStatus {
            state: PaneState::Done,
            label: String::new(),
            progress: None,
            attention: false,
        })
        .unwrap();
        assert_eq!(json, r#"{"state":"done"}"#);
    }

    #[test]
    fn events_are_flat_json_objects_named_by_event() {
        let event = ControlEvent::CommandFinished {
            pane: 3,
            exit_code: Some(1),
            window: None,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(
            json,
            r#"{"event":"command_finished","pane":3,"exit_code":1}"#
        );
        assert_eq!(serde_json::from_str::<ControlEvent>(&json).unwrap(), event);
        assert_eq!(event.pane(), Some(3));
        assert_eq!(event.window(), None);

        let with_window = ControlEvent::CommandFinished {
            pane: 3,
            exit_code: Some(1),
            window: Some(2),
        };
        let with_window_json = serde_json::to_string(&with_window).unwrap();
        assert_eq!(
            with_window_json,
            r#"{"event":"command_finished","pane":3,"exit_code":1,"window":2}"#
        );
        assert_eq!(with_window.window(), Some(2));

        let opened = ControlEvent::WindowOpened { window: 4 };
        assert_eq!(opened.pane(), None);
        assert_eq!(opened.window(), Some(4));
        assert_eq!(
            serde_json::to_string(&opened).unwrap(),
            r#"{"event":"window_opened","window":4}"#
        );
        let closed = ControlEvent::WindowClosed { window: 4 };
        assert_eq!(closed.pane(), None);
        assert_eq!(closed.window(), Some(4));
        assert_eq!(
            serde_json::to_string(&closed).unwrap(),
            r#"{"event":"window_closed","window":4}"#
        );
    }

    #[test]
    fn wait_condition_defaults_to_text_and_round_trips() {
        let old: ControlRequest = serde_json::from_str(
            r#"{"type":"wait_for","pattern":"ok","regex":false,"timeout_ms":5}"#,
        )
        .unwrap();
        assert!(matches!(
            old,
            ControlRequest::WaitFor {
                until: WaitCondition::Text,
                ..
            }
        ));
        for until in [
            WaitCondition::CommandFinished,
            WaitCondition::Bell,
            WaitCondition::Quiet { ms: 500 },
        ] {
            let request = ControlRequest::WaitFor {
                pattern: String::new(),
                regex: false,
                timeout_ms: 1000,
                until,
                target: None,
            };
            let json = serde_json::to_string(&request).unwrap();
            assert_eq!(
                serde_json::from_str::<ControlRequest>(&json).unwrap(),
                request
            );
        }
    }

    /// Clients written before pane targets keep working: an omitted `target`
    /// means the focused pane, and an unset one is not sent.
    #[test]
    fn target_is_optional_on_the_wire() {
        let old: ControlRequest =
            serde_json::from_str(r#"{"type":"send_text","text":"hi"}"#).unwrap();
        assert_eq!(
            old,
            ControlRequest::SendText {
                text: "hi".to_string(),
                target: None,
                through_multiplexer: false,
            }
        );
        let old: ControlRequest = serde_json::from_str(r#"{"type":"get_selection"}"#).unwrap();
        assert_eq!(old, ControlRequest::GetSelection { target: None });

        let untargeted = serde_json::to_string(&ControlRequest::GetSelection { target: None });
        assert_eq!(untargeted.unwrap(), r#"{"type":"get_selection"}"#);
        let targeted: ControlRequest =
            serde_json::from_str(r#"{"type":"get_selection","target":4}"#).unwrap();
        assert_eq!(targeted, ControlRequest::GetSelection { target: Some(4) });
    }

    /// `through_multiplexer` is additive: absent means false, and false is
    /// not sent, so requests from older clients parse unchanged.
    #[test]
    fn through_multiplexer_is_optional_on_the_wire() {
        let requests = [
            ControlRequest::SendText {
                text: "hi".to_string(),
                target: Some(3),
                through_multiplexer: true,
            },
            ControlRequest::SendKey {
                key: Key::Enter,
                modifiers: Modifiers::default(),
                target: Some(3),
                through_multiplexer: true,
            },
            ControlRequest::SendRaw {
                data: vec![1],
                target: Some(3),
                through_multiplexer: true,
            },
            ControlRequest::RunCommand {
                command: "ls".to_string(),
                args: Vec::new(),
                target: Some(3),
                through_multiplexer: true,
            },
            ControlRequest::RunCommandAndWait {
                command: "ls".to_string(),
                timeout_ms: 5,
                target: Some(3),
                through_multiplexer: true,
            },
        ];
        for request in requests {
            let json = serde_json::to_string(&request).unwrap();
            assert!(json.contains(r#""through_multiplexer":true"#), "{json}");
            assert_eq!(
                serde_json::from_str::<ControlRequest>(&json).unwrap(),
                request
            );
            let mut plain = request.clone();
            assert_eq!(
                plain.pty_input(),
                Some(PtyInput {
                    target: Some(3),
                    through_multiplexer: true
                })
            );
            assert!(plain.set_through_multiplexer(false));
            let json = serde_json::to_string(&plain).unwrap();
            assert!(!json.contains("through_multiplexer"), "{json}");
            assert_eq!(
                serde_json::from_str::<ControlRequest>(&json).unwrap(),
                plain
            );
        }
        let old: ControlRequest =
            serde_json::from_str(r#"{"type":"run_command","command":"ls","args":[],"target":2}"#)
                .unwrap();
        assert_eq!(
            old.pty_input(),
            Some(PtyInput {
                target: Some(2),
                through_multiplexer: false
            })
        );
        let mut read = ControlRequest::GetSelection { target: Some(2) };
        assert_eq!(read.pty_input(), None);
        assert!(!read.set_through_multiplexer(true));
    }

    #[test]
    fn split_pane_names_its_direction_and_defaults_its_arguments() {
        let request = ControlRequest::SplitPane {
            direction: SplitDirection::Right,
            command: Some("htop".to_string()),
            args: vec!["-d".to_string()],
            working_dir: Some("/tmp".to_string()),
            target: Some(4),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json,
            r#"{"type":"split_pane","direction":"right","command":"htop","args":["-d"],"working_dir":"/tmp","target":4}"#
        );
        assert_eq!(
            serde_json::from_str::<ControlRequest>(&json).unwrap(),
            request
        );

        let bare: ControlRequest =
            serde_json::from_str(r#"{"type":"split_pane","direction":"down","command":null}"#)
                .unwrap();
        assert_eq!(
            bare,
            ControlRequest::SplitPane {
                direction: SplitDirection::Down,
                command: None,
                args: Vec::new(),
                working_dir: None,
                target: None,
            }
        );
    }

    #[test]
    fn override_requests_spell_their_format_lowercase_and_default_the_target() {
        let push = ControlRequest::PushOverride {
            format: OverrideFormat::Luau,
            source: "return {}".to_string(),
            target: Some(2),
        };
        let json = serde_json::to_string(&push).unwrap();
        assert_eq!(
            json,
            r#"{"type":"push_override","format":"luau","source":"return {}","target":2}"#
        );
        assert_eq!(serde_json::from_str::<ControlRequest>(&json).unwrap(), push);

        let clear: ControlRequest = serde_json::from_str(r#"{"type":"clear_override"}"#).unwrap();
        assert_eq!(clear, ControlRequest::ClearOverride { target: None });
        assert_eq!(
            serde_json::to_string(&clear).unwrap(),
            r#"{"type":"clear_override"}"#
        );
    }

    /// ulttyctl reads every reply as JSON, so each one must survive the trip.
    #[test]
    fn test_semantic_action_control_round_trip_and_scene_generation_defaults() {
        let request = ControlRequest::InvokeAction {
            target: 1,
            session: 2,
            expected_generation: 3,
            region: 4,
            widget_id: "inc".into(),
            action: SemanticActionKind::Activate,
        };
        assert_eq!(
            serde_json::from_slice::<ControlRequest>(&serde_json::to_vec(&request).unwrap())
                .unwrap(),
            request
        );
        let response = ControlResponse::Data(ControlData::ActionApplied {
            session: 2,
            request_id: 5,
        });
        assert_eq!(
            serde_json::from_slice::<ControlResponse>(&serde_json::to_vec(&response).unwrap())
                .unwrap(),
            response
        );
        let mut scene: NativeScene =
            serde_json::from_str(r#"{"session":2,"in_band":false,"focused":null,"regions":[]}"#)
                .unwrap();
        assert_eq!(scene.shown_generation, 0);
        scene.shown_generation = 7;
        assert_eq!(serde_json::to_value(&scene).unwrap()["shown_generation"], 7);
    }

    #[test]
    fn test_versioned_control_and_job_types_round_trip() {
        let owner = OwnerRef {
            pid: 42,
            epoch: "a".repeat(64),
        };
        let cursor = EventCursor {
            owner: owner.clone(),
            sequence: 7,
        };
        for request in [
            ControlRequest::Describe,
            ControlRequest::WithOwner {
                owner: owner.clone(),
                request: Box::new(ControlRequest::JobStatus { job: 4 }),
            },
            ControlRequest::SubscribeV2 {
                cursor: Some(cursor.clone()),
                target: Some(4),
            },
            ControlRequest::WaitJob {
                job: 4,
                timeout_ms: 1000,
            },
            ControlRequest::RunCommandAndWait {
                command: "false".into(),
                timeout_ms: 1000,
                target: Some(4),
                through_multiplexer: false,
            },
            ControlRequest::ProgramStatus { target: Some(4) },
            ControlRequest::WorkspaceSave { name: "dev".into() },
        ] {
            let json = serde_json::to_vec(&request).unwrap();
            assert_eq!(
                serde_json::from_slice::<ControlRequest>(&json).unwrap(),
                request
            );
        }
        for data in [
            ControlData::Description {
                schema_version: CONTROL_VERSION,
                owner,
                supported_operations: vec!["with_owner".into()],
            },
            ControlData::SubscribedV2 {
                cursor: cursor.clone(),
                snapshot: Some(Vec::new()),
                replayed: 0,
            },
            ControlData::ResyncRequired {
                cursor: cursor.clone(),
                reason: ResyncReason::HistoryExpired,
            },
            ControlData::ProcessJob {
                job: 4,
                pid: 42,
                outcome: ProcessJobOutcome::Exited { status: 7 },
            },
            ControlData::ShellCommandFinished {
                pane: 4,
                sequence: 8,
                exit_code: Some(1),
            },
            ControlData::ProgramStatus {
                generation: 3,
                reason: StatusChangeReason::Report,
                records: vec![ProgramStatusRecord {
                    id: "task".into(),
                    state: ProgramState::Blocked,
                    kind: Some(BlockedKind::Permission),
                    progress: Some(25),
                    app: Some("build".into()),
                    title: None,
                    msg: Some("Approve?".into()),
                    updated: 3,
                }],
            },
        ] {
            let response = ControlResponse::Data(data);
            let json = serde_json::to_vec(&response).unwrap();
            assert_eq!(
                serde_json::from_slice::<ControlResponse>(&json).unwrap(),
                response
            );
        }
        let event = ControlEventRecord {
            cursor,
            event: ControlEvent::ProgramStatusChanged {
                pane: 4,
                generation: 3,
                reason: StatusChangeReason::Report,
                window: None,
            },
        };
        assert_eq!(
            serde_json::from_slice::<ControlEventRecord>(&serde_json::to_vec(&event).unwrap())
                .unwrap(),
            event
        );
    }

    #[test]
    fn window_control_requests_are_additive_and_backward_compatible() {
        let legacy_focus: ControlRequest =
            serde_json::from_str(r#"{"type":"focus_window"}"#).unwrap();
        assert_eq!(
            legacy_focus,
            ControlRequest::FocusWindow {
                window: None,
                pane: None,
            }
        );
        assert_eq!(
            serde_json::to_string(&legacy_focus).unwrap(),
            r#"{"type":"focus_window"}"#
        );

        let legacy_fullscreen: ControlRequest =
            serde_json::from_str(r#"{"type":"toggle_fullscreen"}"#).unwrap();
        assert_eq!(
            legacy_fullscreen,
            ControlRequest::ToggleFullscreen {
                window: None,
                pane: None,
            }
        );
        assert_eq!(
            serde_json::to_string(&legacy_fullscreen).unwrap(),
            r#"{"type":"toggle_fullscreen"}"#
        );

        let legacy_tab: ControlRequest = serde_json::from_str(
            r#"{"type":"new_tab","title":null,"command":null,"args":[],"working_dir":null}"#,
        )
        .unwrap();
        assert_eq!(
            legacy_tab,
            ControlRequest::NewTab {
                title: None,
                command: None,
                args: Vec::new(),
                working_dir: None,
                window: None,
                pane: None,
            }
        );

        let legacy_tab_info: TabInfo =
            serde_json::from_str(r#"{"index":0,"title":"sh","active":true,"pid":null,"cwd":null}"#)
                .unwrap();
        assert_eq!(legacy_tab_info.window, 0);

        for req in [
            ControlRequest::ListWindows,
            ControlRequest::NewWindow {
                title: Some("logs".into()),
                command: Some("tail".into()),
                args: vec!["-f".into(), "log".into()],
                working_dir: Some("/tmp".into()),
            },
            ControlRequest::CloseWindow { window: 2 },
            ControlRequest::MoveTab {
                tab: 1,
                window: Some(2),
                new_window: false,
            },
            ControlRequest::MoveTab {
                tab: 1,
                window: None,
                new_window: true,
            },
            ControlRequest::ToggleQuick {
                activation_token: Some("tok-1".into()),
            },
            ControlRequest::ShowQuick {
                activation_token: None,
            },
            ControlRequest::HideQuick,
            ControlRequest::Resize {
                width: 900,
                height: 600,
                window: Some(1),
                pane: None,
            },
            ControlRequest::Screenshot {
                path: None,
                window: None,
                pane: Some(5),
            },
        ] {
            let json = serde_json::to_string(&req).unwrap();
            let back: ControlRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(back, req);
        }
    }

    #[test]
    fn every_response_round_trips_through_json() {
        for response in every_response() {
            let json = serde_json::to_string(&response)
                .unwrap_or_else(|e| panic!("{response:?} does not serialize: {e}"));
            let back: ControlResponse = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("{json} does not parse back: {e}"));
            assert_eq!(back, response);
        }
    }

    /// A scene from a terminal that predates surfaces still parses, and a
    /// scene without surfaces is written as it was before them.
    #[test]
    fn scenes_without_surfaces_keep_their_old_json() {
        let old = r#"{"session":1,"in_band":false,"focused":null,"regions":[]}"#;
        let scene: NativeScene = serde_json::from_str(old).unwrap();
        assert!(scene.surfaces.is_empty());
        assert_eq!(serde_json::to_string(&scene).unwrap(), old);

        let surface: SurfaceInfo =
            serde_json::from_str(r#"{"id":7,"rows":3,"state":"unplaced","regions":[]}"#).unwrap();
        assert_eq!(surface.anchor_line, None);
    }
}
