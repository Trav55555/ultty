//! Shared, window-independent control request helpers.

use std::io;
use std::time::Duration;

use super::auth::{CapabilityGrant, ClientAuthority, SCOPE_DENIED};
use crate::terminal_manager::TerminalId;

const PANE_NOT_FOUND: u16 = 6;
/// Input to a PTY that names no pane (#241).
pub const TARGET_REQUIRED: u16 = 16;
/// Input to a pane whose foreground program is a terminal multiplexer
/// client, without `through_multiplexer` (#241).
pub const MULTIPLEXER_TARGET: u16 = 17;
const INPUT_UNAVAILABLE: u16 = 11;
const INPUT_QUEUE_FULL: u16 = 12;
const INPUT_FAILED: u16 = 13;

/// What `ulttyctl info` reports for `terminal`.
///
/// The terminal lock is released before the working directory is looked up,
/// because that lookup takes the lock again; holding it deadlocked the UI
/// thread on every `info` request.
pub fn terminal_info(
    terminal: &crate::terminal_manager::ManagedTerminal,
    current_tab: usize,
    tab_count: usize,
) -> ultty_protocol::control::TerminalInfo {
    let (dims, cursor) = {
        let term = terminal.event_loop.terminal();
        (term.grid().dimensions(), term.grid().cursor().position)
    };
    ultty_protocol::control::TerminalInfo {
        cols: dims.cols,
        rows: dims.rows,
        cursor_col: cursor.col,
        cursor_row: cursor.row,
        current_tab,
        tab_count,
        focused: true,
        cwd: terminal_working_directory(terminal),
    }
}

/// The pane a request acts on: `target` (an id from `ListPanes`), or the
/// focused pane when it is omitted.
pub fn resolve_control_target(
    manager: &crate::terminal_manager::TerminalManager,
    target: Option<u64>,
) -> Result<TerminalId, ultty_protocol::control::ControlResponse> {
    use ultty_protocol::control::ControlResponse;

    let Some(id) = target else {
        return manager
            .focused_terminal_id()
            .ok_or_else(|| ControlResponse::Error {
                code: 1,
                message: "No active terminal".to_string(),
            });
    };
    usize::try_from(id)
        .ok()
        .map(TerminalId::new)
        .filter(|pane| manager.terminal(*pane).is_some())
        .ok_or_else(|| ControlResponse::Error {
            code: PANE_NOT_FOUND,
            message: format!("No pane {id}; `ulttyctl panes` lists them"),
        })
}

/// The terminal multiplexers whose client, running in a pane, forwards that
/// pane's input to a pane of its own that Ultty cannot see.
const MULTIPLEXERS: [&str; 3] = ["tmux", "screen", "zellij"];

/// Remote login transports that can host a remote terminal multiplexer
/// session invisible to local process-group inspection (ADR 0032 Slice 3).
const REMOTE_TRANSPORTS: [&str; 3] = ["ssh", "slogin", "mosh-client"];

/// The multiplexer `program` (a process name, as `ps -o comm` shows it) is
/// a client of, if any. The name must match exactly, case and all, or be
/// that name followed by `: ` and a role: tmux names its processes
/// `tmux: client` and `tmux: server`.
pub fn multiplexer_client(program: &str) -> Option<&'static str> {
    MULTIPLEXERS.into_iter().find(|name| {
        program
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
    })
}

/// Best-effort detection of a remote terminal multiplexer (`tmux`, `screen`, or
/// `zellij`) running behind a remote login client such as `ssh` or `mosh-client`
/// (ADR 0032 Slice 3).
///
/// Inspects only when `program` is a known remote transport client:
/// 1. The remote command portion of `cmdline` (after transport flags and host).
/// 2. Structured multiplexer markers in the pane's live OSC `title`.
pub fn remote_multiplexer_hint(
    program: &str,
    cmdline: Option<&[String]>,
    title: Option<&str>,
) -> Option<&'static str> {
    if !REMOTE_TRANSPORTS.contains(&program) {
        return None;
    }
    if let Some(args) = cmdline {
        if let Some(mux) = remote_multiplexer_from_cmdline(program, args) {
            return Some(mux);
        }
    }
    title.and_then(remote_multiplexer_from_title)
}

fn remote_multiplexer_from_cmdline(program: &str, args: &[String]) -> Option<&'static str> {
    let command = transport_destination_index(program, args)? + 1;
    if command >= args.len() {
        return None;
    }
    let joined = args[command..].join(" ");
    multiplexer_in_remote_command(&joined)
}

/// Index in `args` (a whole argv, program name first) of the destination a
/// remote login `program` connects to: the first argument that is neither an
/// option nor an option's value, or the one after `--`. Whatever follows it
/// is the remote command.
///
/// Options are parsed as `ssh` parses them (the letters that take a value,
/// alone or clustered last, consume the next argument); `mosh-client` takes
/// none. `None` when there is no destination.
pub fn transport_destination_index(program: &str, args: &[String]) -> Option<usize> {
    const SSH_VALUE_OPTS: &str = "BbcDEeFIiJLlmOopQRSWw";
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            index += 1;
            break;
        }
        if program != "mosh-client" && arg.starts_with('-') && arg.len() > 1 {
            let flags = &arg[1..];
            let mut needs_value = false;
            for (pos, ch) in flags.char_indices() {
                if SSH_VALUE_OPTS.contains(ch) {
                    needs_value = pos + ch.len_utf8() == flags.len();
                    break;
                }
            }
            index += if needs_value { 2 } else { 1 };
            continue;
        }
        break;
    }
    (index < args.len()).then_some(index)
}

fn multiplexer_in_remote_command(raw: &str) -> Option<&'static str> {
    let mut expect_command = true;
    for segment in raw.split([';', '|', '&', '\n']) {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        expect_command = true;
        for token in trimmed.split_whitespace() {
            let clean = token.trim_matches(['\'', '"', '(', ')']);
            if clean.is_empty() {
                continue;
            }
            if expect_command {
                if clean.contains('=') && !clean.starts_with('/') {
                    continue;
                }
                if matches!(clean, "exec" | "env" | "command" | "sudo") {
                    continue;
                }
                let base = std::path::Path::new(clean)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(clean);
                if let Some(mux) = multiplexer_client(base) {
                    return Some(mux);
                }
                expect_command = false;
            }
        }
    }
    let _ = expect_command;
    None
}

fn remote_multiplexer_from_title(title: &str) -> Option<&'static str> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for mux in MULTIPLEXERS {
        if lower == mux {
            return Some(mux);
        }
        if let Some(rest) = lower.strip_prefix(mux) {
            if rest.starts_with(':') || rest.starts_with(' ') || rest.starts_with('(') {
                return Some(mux);
            }
        }
        if lower.ends_with(&format!(" - {mux}"))
            || lower.ends_with(&format!(" | {mux}"))
            || lower.starts_with(&format!("[{mux}]"))
            || lower.starts_with(&format!("[{mux} "))
            || lower.contains(&format!(" [{mux}]"))
        {
            return Some(mux);
        }
    }
    None
}

/// The refusal for input that names no pane.
fn target_required(kind: &str) -> ultty_protocol::control::ControlResponse {
    ultty_protocol::control::ControlResponse::Error {
        code: TARGET_REQUIRED,
        message: format!(
            "{kind} needs an explicit target pane: name a pane with --pane N \
             (ulttyctl panes lists them) or pass --focused (JSON: set \"target\")"
        ),
    }
}

/// The refusal for input to a pane whose foreground program is `multiplexer`,
/// or a remote transport running `multiplexer`.
fn multiplexer_target(
    pane: TerminalId,
    multiplexer: &str,
    via_transport: Option<&str>,
) -> ultty_protocol::control::ControlResponse {
    let subject = match via_transport {
        Some(transport) => format!("a remote {multiplexer} session (via {transport})"),
        None => format!("a {multiplexer} client"),
    };
    ultty_protocol::control::ControlResponse::Error {
        code: MULTIPLEXER_TARGET,
        message: format!(
            "Pane {} runs {subject}: the input would be forwarded by \
             {multiplexer} to its own active pane; pass --through-multiplexer to send \
             anyway (JSON: \"through_multiplexer\": true)",
            pane.raw()
        ),
    }
}

fn scope_denied(message: impl Into<String>) -> ultty_protocol::control::ControlResponse {
    ultty_protocol::control::ControlResponse::Error {
        code: SCOPE_DENIED,
        message: message.into(),
    }
}

/// Whether `pane` falls inside `grant`'s pane or tab scope.
pub fn grant_allows_pane(
    grant: &CapabilityGrant,
    manager: &crate::terminal_manager::TerminalManager,
    pane: u64,
) -> bool {
    match grant.scope {
        ultty_protocol::control::ControlScope::Pane { pane: allowed } => pane == allowed,
        ultty_protocol::control::ControlScope::Tab { tab } => {
            let Ok(raw_pane) = usize::try_from(pane) else {
                return false;
            };
            let pane_id = TerminalId::new(raw_pane);
            if let Some(tab_id) = grant.resolved_tab_id() {
                manager
                    .terminal(pane_id)
                    .is_some_and(|terminal| terminal.tab_id.raw() == tab_id)
            } else {
                usize::try_from(tab)
                    .ok()
                    .and_then(|idx| manager.tabs().get(idx))
                    .is_some_and(|t| t.terminals.contains(&pane_id))
            }
        }
    }
}

/// Enforce scoped capability permissions and scope boundaries for `request` (ADR 0032).
///
/// Unauthenticated and master-authenticated clients pass through (`Ok(())`);
/// unauthenticated requests are rejected separately by the authentication check.
pub fn authorize_control_request(
    server: &super::ControlServer,
    client_key: usize,
    manager: &crate::terminal_manager::TerminalManager,
    request: &ultty_protocol::control::ControlRequest,
) -> Result<(), ultty_protocol::control::ControlResponse> {
    use ultty_protocol::control::{ControlPermission, ControlRequest, ControlResponse};

    let ClientAuthority::Scoped(grant_id) = server.client_authority(client_key) else {
        return Ok(());
    };
    let Some(grant) = server.active_client_grant(client_key) else {
        return Err(ControlResponse::Error {
            code: 403,
            message: "Control token was revoked or expired".to_string(),
        });
    };

    let (inner, _) = super::audit::unwrap_envelopes(request);
    let kind = super::audit::RequestSummary::of(inner).kind;

    let deny = |pane: Option<u64>, reason: &'static str, message: String| {
        server.audit_scope_denied(client_key, grant_id, kind, pane, reason);
        Err(scope_denied(message))
    };

    let require_permission = |perm: ControlPermission| {
        if grant.has_permission(perm) {
            Ok(())
        } else {
            let name = match perm {
                ControlPermission::Read => "read",
                ControlPermission::Input => "input",
            };
            deny(
                None,
                "missing_permission",
                format!("{kind} requires the `{name}` capability permission"),
            )
        }
    };

    let check_optional_pane = |perm: ControlPermission, target: Option<u64>| {
        require_permission(perm)?;
        let resolved = match target {
            Some(id) => Some(id),
            None => manager.focused_terminal_id().map(|id| id.raw() as u64),
        };
        match resolved {
            Some(pane) if grant_allows_pane(&grant, manager, pane) => Ok(()),
            pane => deny(
                pane,
                "out_of_scope",
                match pane {
                    Some(id) => format!("{kind} on pane {id} is outside this token's scope"),
                    None => format!("{kind} target is outside this token's scope"),
                },
            ),
        }
    };

    let check_required_pane = |perm: ControlPermission, pane: u64| {
        require_permission(perm)?;
        if grant_allows_pane(&grant, manager, pane) {
            Ok(())
        } else {
            deny(
                Some(pane),
                "out_of_scope",
                format!("{kind} on pane {pane} is outside this token's scope"),
            )
        }
    };

    let check_pty_input = |target: Option<u64>| {
        require_permission(ControlPermission::Input)?;
        if let Some(pane) = target {
            if !grant_allows_pane(&grant, manager, pane) {
                return deny(
                    Some(pane),
                    "out_of_scope",
                    format!("{kind} on pane {pane} is outside this token's scope"),
                );
            }
        }
        Ok(())
    };

    match inner {
        ControlRequest::Ping
        | ControlRequest::Version
        | ControlRequest::Describe
        | ControlRequest::Authenticate { .. }
        | ControlRequest::WithToken { .. }
        | ControlRequest::WithOwner { .. }
        | ControlRequest::Batch { .. } => Ok(()),

        ControlRequest::ListPanes => require_permission(ControlPermission::Read),

        ControlRequest::GetText { target, .. }
        | ControlRequest::GetSelection { target }
        | ControlRequest::LastCommand { target, .. }
        | ControlRequest::Regions { target }
        | ControlRequest::Images { target }
        | ControlRequest::ProgramStatus { target }
        | ControlRequest::Search { target, .. }
        | ControlRequest::WaitFor { target, .. } => {
            check_optional_pane(ControlPermission::Read, *target)
        }

        ControlRequest::Subscribe { target } | ControlRequest::SubscribeV2 { target, .. } => {
            require_permission(ControlPermission::Read)?;
            match target {
                Some(pane) => check_required_pane(ControlPermission::Read, *pane),
                None => deny(
                    None,
                    "target_required",
                    format!("{kind} requires an explicit in-scope target pane for scoped tokens"),
                ),
            }
        }

        ControlRequest::JobStatus { job } | ControlRequest::WaitJob { job, .. } => {
            check_required_pane(ControlPermission::Read, *job)
        }

        ControlRequest::SendText { target, .. }
        | ControlRequest::SendKey { target, .. }
        | ControlRequest::SendRaw { target, .. }
        | ControlRequest::RunCommand { target, .. }
        | ControlRequest::RunCommandAndWait { target, .. } => check_pty_input(*target),

        ControlRequest::SetPaneStatus { target, .. }
        | ControlRequest::PushOverride { target, .. }
        | ControlRequest::ClearOverride { target } => {
            check_optional_pane(ControlPermission::Input, *target)
        }

        ControlRequest::InvokeAction { target, .. } => {
            check_required_pane(ControlPermission::Input, *target)
        }

        ControlRequest::IssueToken { .. }
        | ControlRequest::RevokeToken { .. }
        | ControlRequest::ListTokens
        | ControlRequest::NewWindow { .. }
        | ControlRequest::CloseWindow { .. }
        | ControlRequest::ListWindows
        | ControlRequest::MoveTab { .. }
        | ControlRequest::ToggleQuick { .. }
        | ControlRequest::ShowQuick { .. }
        | ControlRequest::HideQuick
        | ControlRequest::NewTab { .. }
        | ControlRequest::SplitPane { .. }
        | ControlRequest::SwitchTab { .. }
        | ControlRequest::CloseTab { .. }
        | ControlRequest::ListTabs
        | ControlRequest::WorkspaceList
        | ControlRequest::WorkspaceSave { .. }
        | ControlRequest::FocusPane { .. }
        | ControlRequest::ZoomPane { .. }
        | ControlRequest::SwapPanes { .. }
        | ControlRequest::FocusWindow { .. }
        | ControlRequest::ToggleFullscreen { .. }
        | ControlRequest::Resize { .. }
        | ControlRequest::SetOpacity { .. }
        | ControlRequest::Screenshot { .. }
        | ControlRequest::GetInfo => deny(
            None,
            "master_required",
            format!("{kind} requires the master control token"),
        ),
    }
}

/// Resolve the pane `request` acts on, once, the way its handler would;
/// record it in the audit trail with the pane's foreground program; and pin
/// it into the request, so the handler acts on exactly that pane even when
/// the request named none. Requests without a pane target, or whose target
/// does not resolve, are left alone for the handler to answer.
///
/// Scoped capability permissions and boundaries (ADR 0032) are enforced here,
/// and input to a PTY ([`ControlRequest::pty_input`]) is refused before it
/// reaches one when it names no pane or when the pane's foreground program is
/// a terminal multiplexer client and the request did not ask to go through it
/// (#241). Refusals are recorded in the audit trail.
///
/// [`ControlRequest::pty_input`]: ultty_protocol::control::ControlRequest::pty_input
pub fn pin_control_target(
    server: &super::ControlServer,
    client_key: usize,
    manager: &crate::terminal_manager::TerminalManager,
    request: &mut ultty_protocol::control::ControlRequest,
) -> Result<(), ultty_protocol::control::ControlResponse> {
    use super::audit::{
        pane_slot, unwrap_envelopes, InputRefusal, PaneSlot, RequestSummary, ResolvedTarget,
        TargetChoice,
    };

    authorize_control_request(server, client_key, manager, request)?;

    let summary = RequestSummary::of(request);
    let input = unwrap_envelopes(request).0.pty_input();
    if input.is_some_and(|input| input.target.is_none()) {
        server.audit_input_refused(client_key, summary.kind, InputRefusal::TargetRequired);
        return Err(target_required(summary.kind));
    }
    let (choice, pane) = match pane_slot(request) {
        None => return Ok(()),
        Some(PaneSlot::Optional(slot)) => {
            let choice = if slot.is_some() {
                TargetChoice::Explicit
            } else {
                TargetChoice::Focused
            };
            let Ok(pane) = resolve_control_target(manager, *slot) else {
                return Ok(());
            };
            *slot = Some(pane.raw() as u64);
            (choice, pane)
        }
        Some(PaneSlot::Required(id)) => match resolve_control_target(manager, Some(id)) {
            Ok(pane) => (TargetChoice::Explicit, pane),
            Err(_) => return Ok(()),
        },
    };
    let foreground = manager
        .terminal(pane)
        .and_then(|terminal| terminal.event_loop.input_recipient_name());
    if let (Some(input), Some(program)) = (input, foreground.as_deref()) {
        if !input.through_multiplexer {
            if let Some(multiplexer) = multiplexer_client(program) {
                server.audit_input_refused(
                    client_key,
                    summary.kind,
                    InputRefusal::Multiplexer {
                        pane: pane.raw() as u64,
                        program,
                    },
                );
                return Err(multiplexer_target(pane, multiplexer, None));
            }
            if REMOTE_TRANSPORTS.contains(&program) {
                let (cmdline, title) = manager
                    .terminal(pane)
                    .map(|terminal| {
                        let cmdline = terminal.event_loop.input_recipient_cmdline();
                        let title = terminal.event_loop.terminal().title().to_string();
                        (cmdline, title)
                    })
                    .unwrap_or((None, String::new()));
                if let Some(multiplexer) =
                    remote_multiplexer_hint(program, cmdline.as_deref(), Some(&title))
                {
                    let label = format!("{program}:{multiplexer}");
                    server.audit_input_refused(
                        client_key,
                        summary.kind,
                        InputRefusal::Multiplexer {
                            pane: pane.raw() as u64,
                            program: &label,
                        },
                    );
                    return Err(multiplexer_target(pane, multiplexer, Some(program)));
                }
            }
        }
    }
    server.audit_target(
        client_key,
        &ResolvedTarget {
            kind: summary.kind,
            routine: summary.routine,
            choice,
            window: None,
            pane: Some(pane.raw() as u64),
            foreground: foreground.as_deref(),
        },
    );
    Ok(())
}

/// Every pane in every tab: tabs in order, each tab's panes in layout order.
pub fn pane_infos(
    manager: &crate::terminal_manager::TerminalManager,
) -> Vec<ultty_protocol::control::PaneInfo> {
    let active_tab_id = manager.active_tab().map(|tab| tab.id);
    let mut panes = Vec::new();
    for (tab_index, tab) in manager.tabs().iter().enumerate() {
        for &pane_id in &tab.terminals {
            let Some(terminal) = manager.terminal(pane_id) else {
                continue;
            };
            let active = pane_id == tab.focused_terminal;
            // Hold the terminal lock only for these reads: the working
            // directory lookup below takes it again.
            let (title, dims) = {
                let term = terminal.event_loop.terminal();
                (term.title().to_string(), term.grid().dimensions())
            };
            panes.push(ultty_protocol::control::PaneInfo {
                id: pane_id.raw() as u64,
                tab_index,
                window: tab.window_id.raw() as u64,
                active,
                focused: active && Some(tab.id) == active_tab_id,
                title,
                foreground: terminal.event_loop.foreground_process_name(),
                pid: Some(terminal.event_loop.child_pid()),
                cwd: terminal_working_directory(terminal),
                cols: dims.cols,
                rows: dims.rows,
                status: terminal.shown_status().cloned(),
            });
        }
    }
    panes
}

/// Panes visible to `client_key`: all panes for master clients, or only panes
/// within the active grant's scope for scoped capability clients (ADR 0032).
pub fn pane_infos_for_client(
    server: &super::ControlServer,
    client_key: usize,
    manager: &crate::terminal_manager::TerminalManager,
) -> Vec<ultty_protocol::control::PaneInfo> {
    let mut panes = pane_infos(manager);
    if let Some(grant) = server.active_client_grant(client_key) {
        panes.retain(|pane| grant_allows_pane(&grant, manager, pane.id));
    }
    panes
}

/// Handle `ControlRequest::IssueToken` against `manager` and `server` (ADR 0032).
pub fn issue_token_response(
    server: &mut super::ControlServer,
    manager: &crate::terminal_manager::TerminalManager,
    scope: ultty_protocol::control::ControlScope,
    permissions: Vec<ultty_protocol::control::ControlPermission>,
    label: Option<String>,
    ttl_ms: Option<u64>,
) -> ultty_protocol::control::ControlResponse {
    use ultty_protocol::control::{ControlData, ControlResponse, ControlScope};

    let resolved_tab_id = match scope {
        ControlScope::Pane { pane } => {
            if let Err(response) = resolve_control_target(manager, Some(pane)) {
                return response;
            }
            None
        }
        ControlScope::Tab { tab } => {
            let Some(resolved) = usize::try_from(tab)
                .ok()
                .and_then(|idx| manager.tabs().get(idx))
                .map(|t| t.id.raw())
            else {
                return ControlResponse::Error {
                    code: PANE_NOT_FOUND,
                    message: format!("No tab at index {tab}; `ulttyctl tabs` lists them"),
                };
            };
            Some(resolved)
        }
    };
    let ttl = ttl_ms.map(Duration::from_millis);
    match server.issue_capability(scope, resolved_tab_id, permissions, label, ttl) {
        Ok((grant, token)) => ControlResponse::Data(ControlData::TokenIssued { grant, token }),
        Err(message) => ControlResponse::Error { code: 4, message },
    }
}

/// Handle `ControlRequest::RevokeToken` against `server` (ADR 0032).
pub fn revoke_token_response(
    server: &mut super::ControlServer,
    id: u64,
) -> ultty_protocol::control::ControlResponse {
    use ultty_protocol::control::ControlResponse;

    if server.revoke_capability(id) {
        ControlResponse::Ok
    } else {
        ControlResponse::Error {
            code: 404,
            message: format!("No active capability token {id}"),
        }
    }
}

/// Handle `ControlRequest::ListTokens` against `server` (ADR 0032).
pub fn list_tokens_response(
    server: &super::ControlServer,
) -> ultty_protocol::control::ControlResponse {
    use ultty_protocol::control::{ControlData, ControlResponse};

    ControlResponse::Data(ControlData::Tokens {
        grants: server.list_capabilities(),
    })
}

/// Shared control-plane helper.
pub fn terminal_working_directory(
    terminal: &crate::terminal_manager::ManagedTerminal,
) -> Option<String> {
    terminal
        .event_loop
        .terminal()
        .working_directory()
        .map(str::to_string)
        .or_else(|| terminal.event_loop.child_working_directory())
}

/// The text of `buffer`: up to `history_lines` of the most recent scrollback
/// rows, then the screen, as the user wrote it (see
/// [`crate::grid::Buffer::copy_text`]). Soft-wrapped rows join into one
/// logical line, so a line may span several rows; wide characters appear
/// once; each line ends in a newline with its trailing blanks dropped.
/// Blank screen rows come out as empty lines. This ignores the viewport's
/// scroll position.
pub fn buffer_text(buffer: &crate::grid::Buffer, history_lines: usize) -> String {
    let history = buffer.history_len();
    let first = history - history.min(history_lines);
    let Some(last) = buffer.total_lines().checked_sub(1) else {
        return String::new();
    };
    let mut text = buffer.copy_text(first..=last, 0, u16::MAX);
    text.push('\n');
    text
}

/// Convert a protocol key (with modifier flags) to the byte sequence expected by a PTY.
///
/// `app_cursor` controls whether application cursor key mode (DECCKM) sequences
/// are emitted for arrow/Home/End keys.
pub fn key_to_bytes(key: &ultty_protocol::Key, ctrl: bool, alt: bool, app_cursor: bool) -> Vec<u8> {
    match key {
        ultty_protocol::Key::Char(c) => {
            if ctrl && c.is_ascii_alphabetic() {
                vec![(c.to_ascii_lowercase() as u8) - b'a' + 1]
            } else if alt {
                let mut v = vec![0x1b];
                let mut buf = [0u8; 4];
                v.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                v
            } else {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            }
        }
        ultty_protocol::Key::Enter => vec![b'\r'],
        ultty_protocol::Key::Tab => vec![b'\t'],
        ultty_protocol::Key::Escape => vec![0x1b],
        ultty_protocol::Key::Backspace => vec![0x7f],
        ultty_protocol::Key::Delete => b"\x1b[3~".to_vec(),
        ultty_protocol::Key::Insert => b"\x1b[2~".to_vec(),
        ultty_protocol::Key::Home => {
            if app_cursor {
                b"\x1bOH".to_vec()
            } else {
                b"\x1b[H".to_vec()
            }
        }
        ultty_protocol::Key::End => {
            if app_cursor {
                b"\x1bOF".to_vec()
            } else {
                b"\x1b[F".to_vec()
            }
        }
        ultty_protocol::Key::PageUp => b"\x1b[5~".to_vec(),
        ultty_protocol::Key::PageDown => b"\x1b[6~".to_vec(),
        ultty_protocol::Key::Up => {
            if app_cursor {
                b"\x1bOA".to_vec()
            } else {
                b"\x1b[A".to_vec()
            }
        }
        ultty_protocol::Key::Down => {
            if app_cursor {
                b"\x1bOB".to_vec()
            } else {
                b"\x1b[B".to_vec()
            }
        }
        ultty_protocol::Key::Right => {
            if app_cursor {
                b"\x1bOC".to_vec()
            } else {
                b"\x1b[C".to_vec()
            }
        }
        ultty_protocol::Key::Left => {
            if app_cursor {
                b"\x1bOD".to_vec()
            } else {
                b"\x1b[D".to_vec()
            }
        }
        ultty_protocol::Key::Function(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => b"\x1b[15~".to_vec(),
            6 => b"\x1b[17~".to_vec(),
            7 => b"\x1b[18~".to_vec(),
            8 => b"\x1b[19~".to_vec(),
            9 => b"\x1b[20~".to_vec(),
            10 => b"\x1b[21~".to_vec(),
            11 => b"\x1b[23~".to_vec(),
            12 => b"\x1b[24~".to_vec(),
            _ => vec![],
        },
    }
}

/// Legacy shell text for `RunCommand`: arguments are joined with spaces,
/// without shell escaping. Use new-tab or split to preserve process argv.
pub fn build_command_line(command: &str, args: &[String]) -> String {
    if args.is_empty() {
        format!("{}\n", command)
    } else {
        format!("{} {}\n", command, args.join(" "))
    }
}

/// Queue bytes through the same PTY path used by control text, raw input,
/// and shell typing. Success means accepted into the input queue only.
pub fn send_pty_input(
    manager: &mut crate::terminal_manager::TerminalManager,
    pane: TerminalId,
    bytes: &[u8],
) -> ultty_protocol::control::ControlResponse {
    let result = manager
        .terminal_mut(pane)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the target pane is gone"))
        .and_then(|terminal| terminal.event_loop.send_input(bytes));
    input_acceptance(result)
}

/// Shared control-plane helper.
pub fn submit_control_shell_command(
    manager: &mut crate::terminal_manager::TerminalManager,
    pane: TerminalId,
    command: &str,
) -> Result<u64, ultty_protocol::control::ControlResponse> {
    let result = manager
        .terminal_mut(pane)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the target pane is gone"))
        .and_then(|terminal| terminal.event_loop.submit_shell_command(command));
    result.map_err(|error| input_acceptance(Err(error)))
}

/// Shared control-plane helper.
pub fn shell_command_response(
    pane: TerminalId,
    sequence: u64,
    outcome: crate::event_loop::ShellCommandOutcome,
) -> ultty_protocol::control::ControlResponse {
    use crate::event_loop::ShellCommandOutcome;
    use ultty_protocol::control::{ControlData, ControlResponse};

    match outcome {
        ShellCommandOutcome::Finished { exit_code } => ControlResponse::Data(
            ControlData::ShellCommandFinished { pane: pane.raw() as u64, sequence, exit_code },
        ),
        ShellCommandOutcome::Cancelled => ControlResponse::Error {
            code: 14,
            message: format!("Shell submission {sequence} in pane {} was cancelled by prompt, reset or process exit", pane.raw()),
        },
    }
}

/// Shared control-plane helper.
pub fn job_id(job: u64) -> Result<TerminalId, ultty_protocol::control::ControlResponse> {
    usize::try_from(job).map(TerminalId::new).map_err(|_| {
        ultty_protocol::control::ControlResponse::Error {
            code: 404,
            message: format!("Unknown or expired job {job}"),
        }
    })
}

/// Shared control-plane helper.
pub fn job_is_running(response: &ultty_protocol::control::ControlResponse) -> bool {
    matches!(
        response,
        ultty_protocol::control::ControlResponse::Data(
            ultty_protocol::control::ControlData::ProcessJob {
                outcome: ultty_protocol::control::ProcessJobOutcome::Running,
                ..
            }
        )
    )
}

/// Shared control-plane helper.
pub fn process_job_response(
    manager: &crate::terminal_manager::TerminalManager,
    id: TerminalId,
) -> ultty_protocol::control::ControlResponse {
    use crate::terminal_manager::ProcessJobOutcome as Source;
    use ultty_protocol::control::{ControlData, ControlResponse, ProcessJobOutcome};
    let Some(job) = manager.job(id) else {
        return ControlResponse::Error {
            code: 404,
            message: format!("Unknown or expired job {}", id.raw()),
        };
    };
    ControlResponse::Data(ControlData::ProcessJob {
        job: id.raw() as u64,
        pid: job.pid,
        outcome: match job.outcome {
            Source::Running => ProcessJobOutcome::Running,
            Source::Exited { status } => ProcessJobOutcome::Exited { status },
            Source::Closed => ProcessJobOutcome::Closed,
        },
    })
}

/// Shared control-plane helper.
pub fn program_status_response(
    manager: &crate::terminal_manager::TerminalManager,
    pane: TerminalId,
) -> ultty_protocol::control::ControlResponse {
    use ultty_protocol::control::{ControlData, ControlResponse};
    let Some(terminal) = manager.terminal(pane) else {
        return input_acceptance(Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the target pane is gone",
        )));
    };
    let snapshot = map_program_status(terminal.event_loop.terminal().program_status_snapshot());
    ControlResponse::Data(ControlData::ProgramStatus {
        generation: snapshot.generation,
        reason: snapshot.reason,
        records: snapshot.records,
    })
}

/// Shared control-plane helper.
pub fn map_program_status(
    snapshot: ultty_vt::program_status::ProgramStatusSnapshot,
) -> ultty_protocol::control::ProgramStatusSnapshot {
    use ultty_protocol::control::{
        BlockedKind, ProgramState, ProgramStatusRecord, ProgramStatusSnapshot,
    };
    use ultty_vt::program_status::{BlockedKind as SourceKind, ProgramState as SourceState};
    ProgramStatusSnapshot {
        generation: snapshot.generation,
        reason: super::events::status_reason(snapshot.reason),
        records: snapshot
            .records
            .into_iter()
            .map(|record| ProgramStatusRecord {
                id: record.id,
                state: match record.state {
                    SourceState::Idle => ProgramState::Idle,
                    SourceState::Working => ProgramState::Working,
                    SourceState::Done => ProgramState::Done,
                    SourceState::Blocked => ProgramState::Blocked,
                    SourceState::Error => ProgramState::Error,
                },
                kind: record.kind.map(|kind| match kind {
                    SourceKind::Permission => BlockedKind::Permission,
                    SourceKind::Question => BlockedKind::Question,
                    SourceKind::Auth => BlockedKind::Auth,
                }),
                progress: record.progress,
                app: record.app,
                title: record.title,
                msg: record.msg,
                updated: record.updated,
            })
            .collect(),
    }
}

/// Shared control-plane helper.
pub fn control_pane_snapshot(
    manager: &crate::terminal_manager::TerminalManager,
    target: Option<u64>,
) -> Vec<ultty_protocol::control::ControlPaneSnapshot> {
    pane_infos(manager)
        .into_iter()
        .filter(|pane| target.is_none_or(|id| id == pane.id))
        .filter_map(|pane| {
            let terminal = manager.terminal(TerminalId::new(usize::try_from(pane.id).ok()?))?;
            Some(ultty_protocol::control::ControlPaneSnapshot {
                pane,
                program_status: map_program_status(terminal.observed_program_status().clone()),
            })
        })
        .collect()
}

/// Shared control-plane helper.
pub fn input_acceptance(result: io::Result<()>) -> ultty_protocol::control::ControlResponse {
    use ultty_protocol::control::ControlResponse;

    match result {
        Ok(()) => ControlResponse::Ok,
        Err(error) => {
            let code = match error.kind() {
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported => 4,
                io::ErrorKind::WouldBlock => INPUT_QUEUE_FULL,
                io::ErrorKind::NotFound
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::NotConnected => INPUT_UNAVAILABLE,
                _ => INPUT_FAILED,
            };
            ControlResponse::Error {
                code,
                message: format!("Input was not fully accepted: {error}"),
            }
        }
    }
}

/// Search a pane with the same row indexing and bounded context as the GUI.
pub fn search_response(
    manager: &crate::terminal_manager::TerminalManager,
    pattern: String,
    use_regex: bool,
    case_sensitive: bool,
    include_scrollback: bool,
    target: Option<u64>,
) -> ultty_protocol::control::ControlResponse {
    use super::wait::find_ignore_case;
    use ultty_protocol::control::{ControlData, ControlResponse, SearchMatch};
    let pane = match resolve_control_target(manager, target) {
        Ok(pane) => pane,
        Err(response) => return response,
    };
    if let Some(terminal) = manager.terminal(pane) {
        let compiled_regex = if use_regex {
            let regex_pattern = if case_sensitive {
                pattern.clone()
            } else {
                format!("(?i){}", pattern)
            };
            match regex::Regex::new(&regex_pattern) {
                Ok(re) => Some(re),
                Err(e) => {
                    return ControlResponse::Error {
                        code: 4,
                        message: format!("Invalid regex: {}", e),
                    };
                }
            }
        } else {
            None
        };

        let term = terminal.event_loop.terminal();
        let buffer = term.buffer();
        let mut matches = Vec::new();

        let line_count = if include_scrollback {
            buffer.total_lines()
        } else {
            term.dimensions().rows as usize
        };

        for row in 0..line_count {
            let row_opt = if include_scrollback {
                buffer.row_at(row)
            } else {
                buffer.visible_row(row as u16)
            };

            if let Some(grid_row) = row_opt {
                let text = grid_row.text_trimmed();

                if let Some(ref re) = compiled_regex {
                    for m in re.find_iter(&text) {
                        let byte_start = m.start();
                        let byte_end = m.end();
                        let match_text = m.as_str().to_string();
                        // Find char-safe context boundaries
                        let ctx_start = text[..byte_start]
                            .char_indices()
                            .rev()
                            .nth(19)
                            .map(|(i, _)| i)
                            .unwrap_or(0);
                        let ctx_end = text[byte_end..]
                            .char_indices()
                            .nth(20)
                            .map(|(i, _)| byte_end + i)
                            .unwrap_or(text.len());
                        let col = text[..byte_start].chars().count();
                        matches.push(SearchMatch {
                            line: row,
                            col,
                            text: match_text,
                            context_before: text[ctx_start..byte_start].to_string(),
                            context_after: text[byte_end..ctx_end].to_string(),
                        });
                    }
                } else {
                    let spans: Vec<(usize, usize, usize)> = if case_sensitive {
                        text.match_indices(pattern.as_str())
                            .map(|(start, matched)| {
                                (text[..start].chars().count(), start, start + matched.len())
                            })
                            .collect()
                    } else {
                        let pattern_lower = pattern.to_lowercase();
                        find_ignore_case(&text, &pattern_lower)
                            .map(|m| (m.char_col, m.byte_start, m.byte_end))
                            .collect()
                    };

                    for (col, byte_start, byte_end) in spans {
                        matches.push(plain_search_match(&text, row, col, byte_start, byte_end));
                    }
                }
            }
        }

        ControlResponse::Data(ControlData::SearchResults { matches })
    } else {
        ControlResponse::Error {
            code: 1,
            message: "No active terminal".to_string(),
        }
    }
}

/// Build a search match for `text[byte_start..byte_end]` with up to 20 chars
/// of context on each side. Offsets must be char boundaries of `text`.
pub fn plain_search_match(
    text: &str,
    line: usize,
    col: usize,
    byte_start: usize,
    byte_end: usize,
) -> ultty_protocol::control::SearchMatch {
    let ctx_start = text[..byte_start]
        .char_indices()
        .rev()
        .nth(19)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let ctx_end = text[byte_end..]
        .char_indices()
        .nth(20)
        .map(|(i, _)| byte_end + i)
        .unwrap_or(text.len());
    ultty_protocol::control::SearchMatch {
        line,
        col,
        text: text[byte_start..byte_end].to_string(),
        context_before: text[ctx_start..byte_start].to_string(),
        context_after: text[byte_end..ctx_end].to_string(),
    }
}

/// The image placements on `terminal`'s active screen, oldest first, for
/// `ControlRequest::Images`.
pub fn image_placements(
    terminal: &crate::grid::Terminal,
) -> Vec<ultty_protocol::control::ImagePlacement> {
    let buffer = terminal.buffer();
    terminal
        .images()
        .oldest_first()
        .map(|image| {
            let (protocol, client, placement) = match &image.kitty {
                Some(kitty) => ("kitty", kitty.client_id, kitty.placement_id),
                None => ("sixel", 0, 0),
            };
            ultty_protocol::control::ImagePlacement {
                protocol: protocol.to_string(),
                image: client,
                placement,
                line: image.line as u64,
                row: buffer.screen_row_of_line(image.line) as i64,
                col: image.start_col,
                cols: image.cell_width,
                rows: image.cell_height,
                z: image.z,
                width: image.width,
                height: image.height,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{multiplexer_client, remote_multiplexer_hint};

    #[test]
    fn test_multiplexer_clients_match_by_exact_name_or_tmux_role() {
        for (program, multiplexer) in [
            ("tmux", Some("tmux")),
            ("tmux: client", Some("tmux")),
            ("tmux: server", Some("tmux")),
            ("screen", Some("screen")),
            ("zellij", Some("zellij")),
            ("Tmux", None),
            ("SCREEN", None),
            ("tmuxinator", None),
            ("screenfetch", None),
            ("tmux:client", None),
            ("sh", None),
            ("", None),
        ] {
            assert_eq!(multiplexer_client(program), multiplexer, "{program:?}");
        }
    }

    #[test]
    fn test_remote_multiplexer_hint_detects_cmdline_and_title_without_false_positives() {
        let argv = |parts: &[&str]| parts.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        assert_eq!(
            remote_multiplexer_hint(
                "ssh",
                Some(&argv(&["ssh", "aurora", "tmux", "attach"])),
                None
            ),
            Some("tmux")
        );
        assert_eq!(
            remote_multiplexer_hint(
                "ssh",
                Some(&argv(&[
                    "ssh",
                    "-t",
                    "-p",
                    "2222",
                    "-o",
                    "ServerAliveInterval=15",
                    "aurora",
                    "cd /work && TERM=xterm-256color exec /usr/bin/tmux new -As work",
                ])),
                None,
            ),
            Some("tmux")
        );
        assert_eq!(
            remote_multiplexer_hint("ssh", Some(&argv(&["ssh", "aurora", "zellij", "a"])), None),
            Some("zellij")
        );
        assert_eq!(
            remote_multiplexer_hint("ssh", Some(&argv(&["ssh", "aurora", "screen -r"])), None),
            Some("screen")
        );
        assert_eq!(
            remote_multiplexer_hint("ssh", Some(&argv(&["ssh", "aurora"])), Some("work - tmux")),
            Some("tmux")
        );
        assert_eq!(
            remote_multiplexer_hint(
                "mosh-client",
                Some(&argv(&["mosh-client", "10.0.0.1", "60001"])),
                Some("Zellij (dev) | bash"),
            ),
            Some("zellij")
        );
        assert_eq!(
            remote_multiplexer_hint("slogin", None, Some("[screen 0: bash]")),
            Some("screen")
        );

        assert_eq!(
            remote_multiplexer_hint("bash", None, Some("work - tmux")),
            None
        );
        assert_eq!(
            remote_multiplexer_hint("ssh", Some(&argv(&["ssh", "aurora", "ls", "tmux"])), None),
            None
        );
        assert_eq!(
            remote_multiplexer_hint(
                "ssh",
                Some(&argv(&["ssh", "-i", "/home/u/.ssh/tmux", "aurora"])),
                Some("user@aurora: ~/tmux-notes"),
            ),
            None
        );
        assert_eq!(
            remote_multiplexer_hint(
                "ssh",
                Some(&argv(&["ssh", "aurora", "cat", "/etc/tmux.conf"])),
                Some("vim tmux.conf"),
            ),
            None
        );
    }
}
